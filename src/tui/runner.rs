//! The terminal around the dashboard: waits for keys, messages from other threads and timers,
//! all on the main thread and without polling.

use std::fs::File;
use std::io::{self, Read, Write, stdout};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event as TermEvent,
};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use crossterm::{event, execute};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGWINCH};
use signal_hook::iterator::Signals;

use super::Message;
use super::app::App;
use super::system::LiveSystem;
use super::ui::{Canvas, Input};
use crate::config::Config;
use crate::credentials::Credentials;
use crate::engine::Settings;
use crate::recorder::Recorder;
use crate::util;
use crate::world::Live;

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
        unsafe {
            let mut fds: libc::fd_set = std::mem::zeroed();
            libc::FD_SET(pipe, &mut fds);
            libc::FD_SET(terminal, &mut fds);
            let tv = tv.as_mut().map_or(std::ptr::null_mut(), |tv| tv as *mut _);
            libc::select(pipe.max(terminal) + 1, &mut fds, std::ptr::null_mut(), std::ptr::null_mut(), tv);
        }
        let _ = self.read.read(&mut [0; 256]); // non-blocking
    }
}

/// The terminal was closed: it stays readable but has nothing to read. Crossterm must not read it
/// then, since its loop doesn't end at end of file.
fn hung_up(terminal: RawFd) -> bool {
    unsafe {
        let mut fds: libc::fd_set = std::mem::zeroed();
        libc::FD_SET(terminal, &mut fds);
        let mut now = libc::timeval { tv_sec: 0, tv_usec: 0 };
        let none = std::ptr::null_mut();
        let mut waiting: libc::c_int = 0;
        libc::select(terminal + 1, &mut fds, none, none, &mut now) == 1
            && (libc::ioctl(terminal, libc::FIONREAD, &mut waiting) != 0 || waiting == 0)
    }
}

/// After a signal, end the process if it doesn't end by itself, whatever holds it up.
fn end_anyway() -> io::Result<()> {
    let mut signals = Signals::new([SIGTERM, SIGHUP, SIGINT])?;
    std::thread::Builder::new().name("whisperer-signals".into()).spawn(move || {
        if signals.forever().next().is_some() {
            std::thread::sleep(Duration::from_secs(10));
            std::process::exit(1);
        }
    })?;
    Ok(())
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
            libc::dup2(null.as_raw_fd(), 2);
            Muted(Some(OwnedFd::from_raw_fd(saved)))
        }
    }
}

impl Drop for Muted {
    fn drop(&mut self) {
        if let Some(saved) = &self.0 {
            unsafe { libc::dup2(saved.as_raw_fd(), 2) };
        }
    }
}

fn enter() -> io::Result<()> {
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)
}

/// Undo `enter`; harmless when done twice.
fn leave() {
    let _ =
        execute!(stdout(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen, crossterm::cursor::Show);
    let _ = disable_raw_mode();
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
            eprintln!("whisperer: the dashboard stopped: {e}");
            1
        }
    }
}

fn run(config: &Config, settings: Settings, onboarding: bool, world: Arc<Live>, system: LiveSystem) -> io::Result<()> {
    let mut waker = Waker::new()?;
    let ended = Arc::new(AtomicBool::new(false));
    for signal in [SIGTERM, SIGHUP, SIGINT] {
        signal_hook::flag::register(signal, ended.clone())?;
        signal_hook::low_level::pipe::register(signal, waker.write.try_clone()?)?;
    }
    signal_hook::low_level::pipe::register(SIGWINCH, waker.write.try_clone()?)?;
    end_anyway()?;

    let bell = waker.write.try_clone()?;
    let wake = move || drop((&bell).write(&[0]));
    let mut app = App::new(config.clone(), settings, world, Arc::new(system), Arc::new(Recorder::default()), wake);

    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Only the main thread's panic ends the dashboard; the others are caught where they run.
        if std::thread::current().name() == Some("main") {
            leave();
        }
        hook(info);
    }));
    let muted = Muted::stderr();
    enter()?;
    app.start(onboarding);
    let result = main_loop(&mut app, config, &mut waker, &ended);
    leave();
    drop(muted);
    app.shutdown();
    result
}

fn main_loop(app: &mut App, config: &Config, waker: &mut Waker, ended: &AtomicBool) -> io::Result<()> {
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    terminal.clear()?;
    let keyboard = io::stdin().as_raw_fd();
    let mut drawn: Option<Instant> = None;
    while !app.quit && !ended.load(Ordering::Relaxed) {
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
            leave();
            let result = edit(config, &path);
            enter()?;
            terminal.clear()?;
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

    #[test]
    fn a_closed_terminal_is_noticed_and_keys_are_not_mistaken_for_it() {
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
    }
}
