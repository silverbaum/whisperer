//! Small helpers shared by several modules.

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

/// Follow symlinks as far as the path exists (like Python's non-strict `Path.resolve`), so that
/// replacing a symlinked dotfile replaces its target and leaves the link alone.
pub fn resolve_links(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    for _ in 0..40 {
        match fs::read_link(&p) {
            Ok(target) if target.is_absolute() => p = target,
            Ok(target) => p = p.parent().unwrap_or(Path::new("")).join(target),
            Err(_) => break,
        }
    }
    p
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
    let target = resolve_links(path);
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
    OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?.write_all(data)
}

/// An exclusively locked file; the lock goes when this is dropped or the process ends.
#[derive(Debug)]
pub struct FileLock(pub File);

/// Try to take an exclusive `flock` on an open file without waiting. Ok(None): someone else holds it.
pub fn try_flock(file: File) -> io::Result<Option<FileLock>> {
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(FileLock(file)));
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(None) } else { Err(e) }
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

/// Run `step`; Err is a panic's message. A bug in one step must not take the rest down.
pub fn guarded<T>(step: impl FnOnce() -> T) -> Result<T, String> {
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
