//! The terminal around the dashboard: waits for keys, messages from other threads and timers,
//! all on the main thread and without polling.

use std::fs::File;
use std::io::{self, Read, Write, stdout};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event as TermEvent,
};
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{event, execute};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGWINCH};
use signal_hook::iterator::{Handle as SignalHandle, Signals};

use super::Message;
use super::app::App;
use super::system::{LiveSystem, System};
use super::ui::{Canvas, Input};
use crate::config::Config;
use crate::credentials::Credentials;
use crate::engine::Settings;
use crate::recorder::Recorder;
use crate::util;
use crate::world::Live;

fn can_select(fd: RawFd) -> bool {
    fd >= 0 && (fd as usize) < libc::FD_SETSIZE
}

/// A pipe that wakes the main thread; a full pipe is fine, one byte is enough.
struct Waker {
    read: File,
    write: File,
}

impl Waker {
    fn new() -> io::Result<Self> {
        let mut fds = [0; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let [read, write] = fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        for fd in [&read, &write] {
            unsafe {
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        Ok(Waker { read: read.into(), write: write.into() })
    }

    /// Wait until there is something to read from the terminal or someone called, at most `timeout`.
    fn wait(&mut self, terminal: RawFd, timeout: Option<Duration>) {
        // select, since poll doesn't support terminals on every macOS version.
        let pipe = self.read.as_raw_fd();
        let mut tv = timeout.map(|t| libc::timeval {
            tv_sec: t.as_secs().min(86_400) as libc::time_t,
            // Rounded up: waking just before the deadline would mean another turn for nothing.
            tv_usec: (t.subsec_nanos().div_ceil(1000)).min(999_999) as libc::suseconds_t,
        });
        let mut max_fd = -1;
        unsafe {
            let mut fds: libc::fd_set = std::mem::zeroed();
            for fd in [pipe, terminal] {
                if can_select(fd) {
                    libc::FD_SET(fd, &mut fds);
                    max_fd = max_fd.max(fd);
                }
            }
            if max_fd >= 0 {
                let tv = tv.as_mut().map_or(std::ptr::null_mut(), |tv| tv as *mut _);
                libc::select(max_fd + 1, &mut fds, std::ptr::null_mut(), std::ptr::null_mut(), tv);
            }
        }
        let mut buf = [0; 256];
        while matches!(self.read.read(&mut buf), Ok(n) if n > 0) {} // non-blocking
    }
}

/// The terminal was closed: it stays readable but has nothing to read. Crossterm must not read it
/// then, since its loop doesn't end at end of file.
fn hung_up(terminal: RawFd) -> bool {
    if !can_select(terminal) {
        return false;
    }
    unsafe {
        let mut pfd = libc::pollfd { fd: terminal, events: libc::POLLIN, revents: 0 };
        if libc::poll(&mut pfd, 1, 0) == 1 && pfd.revents & libc::POLLHUP != 0 {
            return true;
        }
        let mut fds: libc::fd_set = std::mem::zeroed();
        libc::FD_SET(terminal, &mut fds);
        let mut now = libc::timeval { tv_sec: 0, tv_usec: 0 };
        let none = std::ptr::null_mut();
        let mut waiting: libc::c_int = 0;
        libc::select(terminal + 1, &mut fds, none, none, &mut now) == 1
            && (libc::ioctl(terminal, libc::FIONREAD, &mut waiting) != 0 || waiting == 0)
    }
}

/// Watch for termination signals. `SIGINT` is ignored while an external editor owns the terminal;
/// any other signal asks the main loop to quit and ends the process after 10 s if shutdown stalls.
fn watch_signals(ended: Arc<AtomicBool>, in_editor: Arc<AtomicBool>, mut wake: File) -> io::Result<SignalHandle> {
    let mut signals = Signals::new([SIGTERM, SIGHUP, SIGINT])?;
    let handle = signals.handle();
    std::thread::Builder::new().name("whisperer-signals".into()).spawn(move || {
        for signal in signals.forever() {
            if signal == SIGINT && in_editor.load(Ordering::Acquire) {
                continue;
            }
            ended.store(true, Ordering::Release);
            let _ = wake.write(&[0]);
            std::thread::sleep(Duration::from_secs(10));
            // On another thread: the main one may be stuck writing to the terminal, with stdout locked.
            // Skip writing escape sequences while an external editor owns the screen.
            if !in_editor.load(Ordering::Acquire) {
                let (done, left) = mpsc::channel();
                let _ = std::thread::Builder::new().spawn(move || {
                    leave();
                    let _ = done.send(());
                });
                let _ = left.recv_timeout(Duration::from_secs(1));
            }
            restore_stderr();
            std::process::exit(1);
        }
    })?;
    Ok(handle)
}

/// Saved stderr fd while `Muted` redirects fd 2 to `/dev/null` (-1 when not muted).
static SAVED_STDERR: AtomicI32 = AtomicI32::new(-1);

/// Restore fd 2 from `SAVED_STDERR` if currently muted, so panic output and forced exits reach
/// the user's real stderr even before `Muted` drops.
fn restore_stderr() {
    let saved = SAVED_STDERR.load(Ordering::Acquire);
    if saved >= 0 {
        unsafe { libc::dup2(saved, 2) };
    }
}

/// Sends what macOS frameworks print to stderr away from the screen while it lives.
struct Muted(Option<OwnedFd>);

impl Muted {
    fn stderr() -> Self {
        let Ok(null) = File::options().write(true).open("/dev/null") else { return Muted(None) };
        unsafe {
            let saved = libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3);
            if saved < 0 {
                return Muted(None);
            }
            SAVED_STDERR.store(saved, Ordering::Release);
            libc::dup2(null.as_raw_fd(), 2);
            Muted(Some(OwnedFd::from_raw_fd(saved)))
        }
    }
}

impl Drop for Muted {
    fn drop(&mut self) {
        if let Some(saved) = self.0.take() {
            let fd = saved.as_raw_fd();
            let _ = SAVED_STDERR.compare_exchange(fd, -1, Ordering::AcqRel, Ordering::Acquire);
            unsafe { libc::dup2(fd, 2) };
        }
    }
}

/// Marks the process as running an external editor so `SIGINT` isn't mistaken for quitting.
struct EditorGuard<'a>(&'a AtomicBool);

impl<'a> EditorGuard<'a> {
    fn enter(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        EditorGuard(flag)
    }
}

impl Drop for EditorGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn enter() -> io::Result<()> {
    enable_raw_mode()?;
    if let Err(e) = execute!(stdout(), EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste) {
        leave();
        return Err(e);
    }
    Ok(())
}

/// Undo `enter`; harmless when done twice. Raw mode is disabled first so even if stdout is
/// blocked, the terminal is not left in raw mode.
fn leave() {
    let _ = disable_raw_mode();
    let _ =
        execute!(stdout(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen, crossterm::cursor::Show);
}

/// Run the user's editor in the terminal (vi by default).
fn edit(config: &Config, path: &Path) -> io::Result<()> {
    let words = util::editor(&config.env).unwrap_or_else(|| vec!["vi".into()]);
    Command::new(&words[0]).args(&words[1..]).arg(path).status().map(|_| ())
}

/// Show the dashboard until the user quits. `onboarding`: start with the setup screen.
pub fn run_dashboard(config: &Config, settings: Settings, onboarding: bool) -> i32 {
    let world = Live::new(config);
    let credentials = Credentials::live(config.env.clone());
    let system = LiveSystem { config: config.clone(), world: world.clone(), credentials };
    let result = run(config, settings, onboarding, world.clone(), system);
    world.typer.finish(); // the clipboard is given back before we go
    match result {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(io::stderr(), "whisperer: the dashboard stopped: {e}");
            1
        }
    }
}

fn run(config: &Config, settings: Settings, onboarding: bool, world: Arc<Live>, system: LiveSystem) -> io::Result<()> {
    let mut waker = Waker::new()?;
    let ended = Arc::new(AtomicBool::new(false));
    let in_editor = Arc::new(AtomicBool::new(false));
    signal_hook::low_level::pipe::register(SIGWINCH, waker.write.try_clone()?)?;
    let signals = watch_signals(ended.clone(), in_editor.clone(), waker.write.try_clone()?)?;

    // Warm the host-app `OnceLock` (spawns `ps`) and Keychain cache before entering raw mode.
    let _ = system.host_app();
    let _ = system.api_key();

    let bell = waker.write.try_clone()?;
    let wake = move || drop((&bell).write(&[0]));
    let mut app = App::new(config.clone(), settings, world, Arc::new(system), Arc::new(Recorder::default()), wake);

    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Only the main thread's panic ends the dashboard; the others are caught where they run.
        if std::thread::current().name() == Some("main") {
            leave();
            restore_stderr();
        }
        hook(info);
    }));
    let mut muted = Some(Muted::stderr());
    let keyboard = io::stdin().as_raw_fd();
    let result = if ended.load(Ordering::Acquire) || hung_up(keyboard) {
        drop(muted);
        Ok(())
    } else if let Err(e) = enter() {
        drop(muted);
        Err(e)
    } else {
        app.start(onboarding);
        let result = main_loop(&mut app, config, &mut waker, &ended, &in_editor, &mut muted);
        leave();
        drop(muted);
        app.shutdown();
        result
    };
    signals.close();
    if result.is_err() && (ended.load(Ordering::Acquire) || hung_up(keyboard)) { Ok(()) } else { result }
}

/// A fullscreen terminal with a blank screen and fresh back buffer. Unlike `Terminal::clear`, this
/// does not query the cursor position from stdin, which would spin in crossterm if the terminal
/// closed meanwhile.
fn fresh_terminal() -> io::Result<Terminal<CrosstermBackend<io::Stdout>>> {
    execute!(stdout(), Clear(ClearType::All))?;
    Terminal::new(CrosstermBackend::new(stdout()))
}

fn main_loop(
    app: &mut App,
    config: &Config,
    waker: &mut Waker,
    ended: &AtomicBool,
    in_editor: &AtomicBool,
    muted: &mut Option<Muted>,
) -> io::Result<()> {
    let keyboard = io::stdin().as_raw_fd();
    if ended.load(Ordering::Acquire) || hung_up(keyboard) {
        return Ok(());
    }
    let mut terminal = fresh_terminal()?;
    let mut drawn: Option<Instant> = None;
    while !app.quit && !ended.load(Ordering::Acquire) {
        if hung_up(keyboard) {
            break;
        }
        terminal.draw(|frame| {
            let mut canvas = Canvas::new(frame.area());
            app.draw(&mut canvas);
            *frame.buffer_mut() = canvas.buf;
            if let Some(at) = canvas.cursor {
                frame.set_cursor_position(at);
            }
        })?;
        // A burst of events (fast typing, the wheel) shares a frame.
        let pause = drawn.map_or(Duration::ZERO, |d| Duration::from_millis(8).saturating_sub(d.elapsed()));
        std::thread::sleep(pause);
        drawn = Some(Instant::now());

        // Keys crossterm has already read from the terminal wouldn't wake `select`.
        if hung_up(keyboard) {
            break;
        } else if !event::poll(Duration::ZERO)? {
            waker.wait(keyboard, app.next_wake());
            if hung_up(keyboard) {
                break;
            }
        }
        while !app.quit && !hung_up(keyboard) && event::poll(Duration::ZERO)? {
            match event::read()? {
                TermEvent::Key(key) => app.input(&Input::Key(key)),
                TermEvent::Mouse(mouse) => app.input(&Input::Mouse(mouse)),
                TermEvent::Paste(text) => app.input(&Input::Paste(text)),
                _ => {} // a resize: the next frame has the new size
            }
            if app.edit.is_some() {
                break; // the rest of the keys are for the editor
            }
        }
        if let Some(path) = app.edit.take() {
            let _editing = EditorGuard::enter(in_editor);
            leave();
            *muted = None;
            let result = edit(config, &path);
            if ended.load(Ordering::Acquire) || hung_up(keyboard) {
                break;
            }
            *muted = Some(Muted::stderr());
            enter()?;
            terminal = fresh_terminal()?;
            app.edited(result);
        }
        app.pump();
        app.tick();
    }
    Ok(())
}

impl App {
    /// The user's editor was closed, or didn't start.
    pub(super) fn edited(&mut self, result: io::Result<()>) {
        if let Err(e) = result {
            let toast =
                super::ui::Toast::new(super::ui::Severity::Error, format!("could not open the editor: {e}"), 8.0);
            self.send(Message::Notify(toast));
        }
        self.send(Message::Edited);
        self.pump();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test needs the process to itself: run it again in this binary, alone, so that
    /// no sibling test's child process can interfere. True in that child process.
    fn in_child(name: &str) -> bool {
        const CHILD: &str = "WHISPERER_TUI_TEST";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{}\n{said}{}", output.status, String::from_utf8_lossy(&output.stderr));
        assert!(said.contains("1 passed"), "no such test: {name}");
        false
    }

    #[test]
    fn a_closed_terminal_is_noticed_and_keys_are_not_mistaken_for_it() {
        // openpty leaves FD_CLOEXEC unset, so a child that a sibling test spawns between
        // openpty and the drops below would inherit the master and keep the hang-up away.
        // Alone in this process, there are no siblings to spawn one.
        if !in_child("tui::runner::tests::a_closed_terminal_is_noticed_and_keys_are_not_mistaken_for_it") {
            return;
        }
        let (mut app, mut keyboard) = (0, 0);
        let none = std::ptr::null_mut();
        assert_eq!(unsafe { libc::openpty(&mut app, &mut keyboard, none, none.cast(), none.cast()) }, 0);
        let (app, keyboard) = unsafe { (File::from_raw_fd(app), File::from_raw_fd(keyboard)) };
        assert!(!hung_up(keyboard.as_raw_fd()));
        (&app).write_all(b"keys\n").unwrap();
        assert!(!hung_up(keyboard.as_raw_fd()));
        assert_eq!((&keyboard).read(&mut [0; 16]).unwrap(), 5);
        drop(app);
        assert!(hung_up(keyboard.as_raw_fd()));
        assert!(!hung_up(-1));
        assert!(!hung_up(libc::FD_SETSIZE as RawFd));

        // Raw mode with trailing unread bytes right before the terminal closes.
        let (mut app, mut keyboard) = (0, 0);
        assert_eq!(unsafe { libc::openpty(&mut app, &mut keyboard, none, none.cast(), none.cast()) }, 0);
        let (app, keyboard) = unsafe { (File::from_raw_fd(app), File::from_raw_fd(keyboard)) };
        unsafe {
            let mut raw: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(keyboard.as_raw_fd(), &mut raw), 0);
            libc::cfmakeraw(&mut raw);
            assert_eq!(libc::tcsetattr(keyboard.as_raw_fd(), libc::TCSANOW, &raw), 0);
        }
        assert!(!hung_up(keyboard.as_raw_fd()));
        (&app).write_all(b"\x1b[").unwrap();
        assert!(!hung_up(keyboard.as_raw_fd()));
        drop(app);
        assert!(hung_up(keyboard.as_raw_fd()));
    }

    #[test]
    fn waker_wakes_and_drains_more_than_one_buffer() {
        let mut waker = Waker::new().unwrap();
        // A quiet pipe stands in for an idle terminal.
        let idle = Waker::new().unwrap();
        let terminal = idle.read.as_raw_fd();

        // Write more than one 256-byte read chunk and verify one wait() drains it all.
        waker.write.write_all(&[b'x'; 400]).unwrap();
        waker.wait(terminal, Some(Duration::from_secs(5)));
        let err = waker.read.read(&mut [0; 1]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);

        // Waking from another thread ends wait() promptly.
        let mut bell = waker.write.try_clone().unwrap();
        let started = Instant::now();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            let _ = bell.write(&[1]);
        });
        waker.wait(terminal, Some(Duration::from_secs(5)));
        t.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(waker.read.read(&mut [0; 1]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn muted_stderr_can_be_restored_before_drop() {
        // Redirecting fd 2 affects the whole process, so run in an isolated child process.
        if !in_child("tui::runner::tests::muted_stderr_can_be_restored_before_drop") {
            return;
        }
        struct Restore(OwnedFd);
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe { libc::dup2(self.0.as_raw_fd(), 2) };
            }
        }
        let orig = unsafe { libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3) };
        assert!(orig >= 0);
        let _restore = Restore(unsafe { OwnedFd::from_raw_fd(orig) });

        // Point fd 2 at a non-blocking pipe so we can observe what reaches stderr.
        let mut pipe = Waker::new().unwrap();
        assert_eq!(unsafe { libc::dup2(pipe.write.as_raw_fd(), 2) }, 2);
        let write_fd2 = |bytes: &[u8]| unsafe {
            assert_eq!(libc::write(2, bytes.as_ptr().cast(), bytes.len()), bytes.len() as isize);
        };

        let muted = Muted::stderr();
        assert!(SAVED_STDERR.load(Ordering::Acquire) >= 0);
        write_fd2(b"hidden");
        assert_eq!(pipe.read.read(&mut [0; 16]).unwrap_err().kind(), io::ErrorKind::WouldBlock);

        restore_stderr();
        write_fd2(b"visible");
        let mut buf = [0; 16];
        let n = pipe.read.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"visible");

        drop(muted);
        assert_eq!(SAVED_STDERR.load(Ordering::Acquire), -1);
        write_fd2(b"after");
        let n = pipe.read.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"after");
    }
}
