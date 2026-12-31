//! Small helpers shared by several modules.

use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

/// Lock a mutex even if a thread panicked while holding it: one bad callback must not
/// take the whole program down with it.
pub fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// "s" unless n is 1.
pub fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

const MAX_SYMLINK_HOPS: usize = 40;

/// Follow symlinks as far as the path exists (like Python's non-strict `Path.resolve`), so that
/// replacing a symlinked dotfile replaces its target and leaves the link alone.
pub fn resolve_links(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        match fs::read_link(&p) {
            Ok(target) if target.is_absolute() => p = target,
            Ok(target) => p = p.parent().unwrap_or(Path::new("")).join(target),
            Err(_) => break,
        }
    }
    p
}

fn resolve_links_checked(path: &Path) -> io::Result<PathBuf> {
    let mut p = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        match fs::read_link(&p) {
            Ok(target) if target.is_absolute() => p = target,
            Ok(target) => p = p.parent().unwrap_or(Path::new("")).join(target),
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::EINVAL) => {
                return Ok(p);
            }
            Err(e) => return Err(e),
        }
    }
    if fs::read_link(&p).is_ok() {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    Ok(p)
}

/// Create a directory with `mode`, and its parents with the usual one, if they don't exist.
pub fn make_dirs(path: &Path, mode: u32) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::DirBuilder::new().recursive(true).mode(mode).create(path)
}

/// Write through a sibling temp file and rename, so a crash never leaves a truncated file.
/// The file is only readable by this user. Symlinks are followed first, so symlinked dotfiles
/// stay symlinks.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    write_atomic_mode(path, data, 0o600)
}

pub fn write_atomic_mode(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    static N: AtomicU64 = AtomicU64::new(0);
    let target = resolve_links_checked(path)?;
    if let Some(dir) = target.parent() {
        make_dirs(dir, 0o755)?;
    }
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let tmp =
        target.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_file(&tmp); // left over from a crashed process with the same pid
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(data))
        .and_then(|()| {
            use std::os::unix::fs::PermissionsExt;
            if mode != 0o600 {
                fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
            }
            fs::rename(&tmp, &target)
        });
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Write a file only this user can read (dictated audio and text are private).
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    f.write_all(data)
}

/// An exclusively locked file; the lock goes when this is dropped or the process ends.
#[derive(Debug)]
pub struct FileLock(pub File);

impl Drop for FileLock {
    fn drop(&mut self) {
        // A concurrent fork can keep the file open until exec. Release the lock
        // with the guard even if the child still holds a duplicate descriptor.
        // SAFETY: self owns the open file for the duration of this call.
        while unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) } != 0 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
}

/// Try to take an exclusive `flock` on an open file without waiting. Ok(None): someone else holds it.
pub fn try_flock(file: File) -> io::Result<Option<FileLock>> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(FileLock(file)));
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => return Ok(None),
            _ => return Err(e),
        }
    }
}

/// `$VISUAL`, else `$EDITOR`, split into words; None if neither is set.
pub fn editor(env: &crate::config::Env) -> Option<Vec<String>> {
    let cmd = env.get("VISUAL").or_else(|| env.get("EDITOR"))?;
    shlex::split(cmd).filter(|w| !w.is_empty())
}

/// Runs a function once after a delay, on its own thread, unless cancelled first.
/// Dropping the timer does not cancel it.
pub struct Timer(std::sync::Arc<(Mutex<bool>, std::sync::Condvar)>);

impl Timer {
    pub fn after(delay: std::time::Duration, name: &str, f: impl FnOnce() + Send + 'static) -> Timer {
        let state = std::sync::Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let theirs = state.clone();
        let _ = std::thread::Builder::new().name(name.into()).spawn(move || {
            let (cancelled, wake) = &*theirs;
            let guard = lock(cancelled);
            let (guard, _) = wake.wait_timeout_while(guard, delay, |c| !*c).unwrap_or_else(|e| e.into_inner());
            if !*guard {
                drop(guard);
                f();
            }
        });
        Timer(state)
    }

    pub fn cancel(&self) {
        *lock(&self.0.0) = true;
        self.0.1.notify_all();
    }
}

thread_local! {
    /// How many `guarded` calls this thread is in.
    static GUARDED: Cell<usize> = const { Cell::new(0) };
}

/// Whether a panic on this thread now would be caught by `guarded`. For panic hooks, which run before
/// anything is unwound.
pub fn in_guarded() -> bool {
    GUARDED.get() > 0
}

/// Run `step`; Err is a panic's message. A bug in one step must not take the rest down.
pub fn guarded<T>(step: impl FnOnce() -> T) -> Result<T, String> {
    struct Depth;
    impl Drop for Depth {
        fn drop(&mut self) {
            GUARDED.set(GUARDED.get() - 1);
        }
    }
    GUARDED.set(GUARDED.get() + 1);
    let _depth = Depth;
    catch_unwind(AssertUnwindSafe(step)).map_err(|panic| {
        let text = panic.downcast_ref::<&str>().map(|s| s.to_string());
        text.or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_else(|| "internal error".into())
    })
}

/// The text of a Python `repr(str)`, close enough for messages.
pub fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() || (c.is_whitespace() && c != ' ') => match c as u32 {
                n if n < 0x100 => out.push_str(&format!("\\x{n:02x}")),
                n if n < 0x10000 => out.push_str(&format!("\\u{n:04x}")),
                n => out.push_str(&format!("\\U{n:08x}")),
            },
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use super::*;
    use crate::config::Env;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn resolve_links_follows_chains_and_detects_loops() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        let rel = dir.path().join("rel");
        let abs = dir.path().join("abs");
        symlink("target.txt", &rel).unwrap();
        symlink(&rel, &abs).unwrap();

        assert_eq!(resolve_links(&target), target);
        assert_eq!(resolve_links(&rel), target);
        assert_eq!(resolve_links(&abs), target);
        assert_eq!(resolve_links_checked(&abs).unwrap(), target);

        // Self-loop and two-node loop fail with ELOOP in write_atomic.
        let self_loop = dir.path().join("self");
        symlink(&self_loop, &self_loop).unwrap();
        let err = write_atomic(&self_loop, b"x").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));

        let a = dir.path().join("a");
        let b = dir.path().join("b");
        symlink(&b, &a).unwrap();
        symlink(&a, &b).unwrap();
        let err = write_atomic(&a, b"x").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
    }

    #[test]
    fn make_dirs_creates_leaf_with_requested_mode() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b").join("secret");
        make_dirs(&nested, 0o700).unwrap();
        assert_eq!(mode(&nested), 0o700);
        // Existing directory is fine.
        make_dirs(&nested, 0o700).unwrap();
    }

    #[test]
    fn write_atomic_sets_mode_and_preserves_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub").join("config.toml");
        write_atomic(&file, b"hello").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"hello");
        assert_eq!(mode(&file), 0o600);

        let public = dir.path().join("public.txt");
        write_atomic_mode(&public, b"world", 0o644).unwrap();
        assert_eq!(fs::read(&public).unwrap(), b"world");
        assert_eq!(mode(&public), 0o644);

        // Writing through a symlink updates the target and keeps the link intact.
        let link = dir.path().join("link.toml");
        symlink(&file, &link).unwrap();
        write_atomic(&link, b"updated").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&file).unwrap(), b"updated");
        assert_eq!(mode(&file), 0o600);
    }

    #[test]
    fn write_private_tightens_existing_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        fs::write(&file, b"old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(mode(&file), 0o644);

        write_private(&file, b"secret").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"secret");
        assert_eq!(mode(&file), 0o600);

        let fresh = dir.path().join("fresh.txt");
        write_private(&fresh, b"new").unwrap();
        assert_eq!(fs::read(&fresh).unwrap(), b"new");
        assert_eq!(mode(&fresh), 0o600);
    }

    #[test]
    fn try_flock_is_exclusive_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let open = || OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).unwrap();

        let guard = try_flock(open()).unwrap().expect("first lock should succeed");
        // Model a child between fork and exec without relying on another test to spawn one.
        let inherited = guard.0.try_clone().unwrap();
        assert!(try_flock(open()).unwrap().is_none(), "second lock must see contention");
        drop(guard);
        let next = try_flock(open()).unwrap().expect("lock should be free after drop");
        drop(inherited);
        assert!(try_flock(open()).unwrap().is_none(), "closing the old descriptor must not release the new lock");
        drop(next);
        assert!(try_flock(open()).unwrap().is_some());
    }

    #[test]
    fn editor_prefers_visual_and_splits_arguments() {
        assert_eq!(editor(&Env::of(&[])), None);
        assert_eq!(editor(&Env::of(&[("EDITOR", "   ")])), None);
        assert_eq!(
            editor(&Env::of(&[("EDITOR", "nvim -u NONE")])),
            Some(vec!["nvim".into(), "-u".into(), "NONE".into()])
        );
        assert_eq!(
            editor(&Env::of(&[("VISUAL", "code --wait 'my file'"), ("EDITOR", "vi")])),
            Some(vec!["code".into(), "--wait".into(), "my file".into()])
        );
        assert_eq!(editor(&Env::of(&[("VISUAL", "\"unterminated")])), None);
    }

    #[test]
    fn timer_fires_and_can_be_cancelled() {
        let (tx, rx) = mpsc::channel();
        let _timer = Timer::after(Duration::from_millis(10), "test-fire", move || {
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(1)).expect("timer should fire");

        let (tx, rx) = mpsc::channel();
        let timer = Timer::after(Duration::from_millis(40), "test-cancel", move || {
            let _ = tx.send(());
        });
        timer.cancel();
        assert!(rx.recv_timeout(Duration::from_millis(80)).is_err(), "cancelled timer must not fire");
    }

    #[test]
    fn guarded_and_lock_recover_from_panics() {
        assert_eq!(guarded(|| 42), Ok(42));
        assert_eq!(guarded(|| panic!("boom")), Err("boom".into()));
        assert_eq!(guarded(|| panic!("owned {}", 7)), Err("owned 7".into()));
        assert_eq!(guarded(|| std::panic::panic_any(123u32)), Err("internal error".into()));

        let m = Arc::new(Mutex::new(10));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let mut g = m2.lock().unwrap();
            *g = 20;
            panic!("poison");
        })
        .join();
        assert!(m.is_poisoned());
        assert_eq!(*lock(&m), 20);
    }

    #[test]
    fn in_guarded_follows_nesting_panics_and_threads() {
        assert!(!in_guarded());
        let outer = guarded(|| {
            assert!(in_guarded());
            assert_eq!(guarded(in_guarded), Ok(true));
            assert_eq!(guarded(|| panic!("inner")), Err::<(), _>("inner".into()));
            assert!(in_guarded(), "still in the outer one");
            assert!(!std::thread::spawn(in_guarded).join().unwrap(), "another thread's panics aren't caught here");
            panic!("outer")
        });
        assert_eq!(outer, Err::<(), _>("outer".into()));
        assert!(!in_guarded());
    }

    #[test]
    fn plural_and_py_repr_format_strings() {
        assert_eq!(plural(0), "s");
        assert_eq!(plural(1), "");
        assert_eq!(plural(2), "s");

        assert_eq!(py_repr("hello"), "'hello'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr("a\\b\nc\rd\te"), "'a\\\\b\\nc\\rd\\te'");
        assert_eq!(py_repr("\x00\u{00a0}\u{2003}"), "'\\x00\\xa0\\u2003'");
    }
}
