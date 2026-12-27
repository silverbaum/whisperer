//! The terminal: modes that are put back, and signals that wake a waiting thread.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the rest of an escape sequence may take: a terminal sends it in one go, so an Esc with
/// nothing after it is the key itself.
const ESC_DELAY: Duration = Duration::from_millis(25);

/// A changed terminal mode; dropping it restores the one before.
pub struct Mode {
    fd: RawFd,
    saved: libc::termios,
}

impl Mode {
    /// Keys arrive one at a time, without Enter and without being shown. Ctrl+C still works.
    pub fn single_keys(fd: RawFd) -> io::Result<Mode> {
        Self::change(fd, |t| {
            t.c_lflag &= !(libc::ECHO | libc::ICANON);
            // Only read once something is there, so a read that finds nothing after all (Ctrl+C throws
            // away what was typed) must return rather than wait: `KeyWatcher` is joined.
            t.c_cc[libc::VMIN] = 0;
            t.c_cc[libc::VTIME] = 0;
        })
    }

    /// Lines as usual, but not shown.
    pub fn hidden(fd: RawFd) -> io::Result<Mode> {
        Self::change(fd, |t| t.c_lflag &= !libc::ECHO)
    }

    fn change(fd: RawFd, edit: impl FnOnce(&mut libc::termios)) -> io::Result<Mode> {
        // SAFETY: termios is plain data that tcgetattr fills in.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        check(unsafe { libc::tcgetattr(fd, &mut saved) })?;
        let mut new = saved;
        edit(&mut new);
        check(unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &new) })?;
        Ok(Mode { fd, saved })
    }
}

impl Drop for Mode {
    fn drop(&mut self) {
        // Nothing to do about a failure: the terminal is gone.
        unsafe { libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.saved) };
    }
}

fn check(status: i32) -> io::Result<()> {
    if status == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// A pipe that child processes don't inherit: (read end, write end).
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0; 2];
    check(unsafe { libc::pipe(ends.as_mut_ptr()) })?;
    // SAFETY: fresh descriptors that nothing else owns.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
    for fd in ends {
        check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    Ok((read, write))
}

/// The write end of the pipe the signal handler reports to; -1 when there is none.
static WAKE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    // Only async-signal-safe calls here, and the interrupted code must find its errno again.
    unsafe {
        let errno = libc::__error();
        let saved = *errno;
        let fd = WAKE.load(Ordering::Acquire);
        if fd >= 0 {
            libc::write(fd, [1u8].as_ptr().cast(), 1);
        }
        *errno = saved;
    }
}

/// Ctrl+C, SIGTERM and SIGHUP, turned into a readable file descriptor, so that the program can
/// restore the terminal and finish its work before it leaves. Dropping it puts the handlers back
/// that were there before.
pub struct Signals {
    saved: Vec<(libc::c_int, libc::sigaction)>,
    /// Closed before `pipe`: a write to a pipe that nobody can read raises SIGPIPE.
    _write: OwnedFd,
    pipe: OwnedFd,
}

impl Signals {
    /// One at a time per process.
    pub fn catch() -> io::Result<Signals> {
        let (pipe, write) = pipe()?;
        check(unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) })?;
        WAKE.store(write.as_raw_fd(), Ordering::Release);
        // From here on, returning early undoes what was done so far.
        let mut signals = Signals { saved: Vec::new(), _write: write, pipe };
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only writes to a pipe.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                check(libc::sigaction(signal, std::ptr::null(), &mut old))?;
                if old.sa_sigaction == libc::SIG_IGN {
                    continue; // nohup and the like: leave it ignored
                }
                // No SA_RESTART: a signal should end a wait for the terminal.
                let mut new: libc::sigaction = std::mem::zeroed();
                new.sa_sigaction = on_signal as *const () as libc::sighandler_t;
                // A second Ctrl+C quits at once, should shutting down hang.
                if signal == libc::SIGINT {
                    new.sa_flags = libc::SA_RESETHAND;
                }
                check(libc::sigaction(signal, &new, std::ptr::null_mut()))?;
                signals.saved.push((signal, old));
            }
        }
        Ok(signals)
    }

    /// True once a signal has arrived, waiting at most `timeout` for it.
    pub fn wait(&self, timeout: Duration) -> bool {
        matches!(readable([self.fd()], Some(timeout)), Ok([true]))
    }

    pub fn fd(&self) -> RawFd {
        self.pipe.as_raw_fd()
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for (signal, old) in &self.saved {
            // SAFETY: what sigaction itself returned.
            unsafe { libc::sigaction(*signal, old, std::ptr::null_mut()) };
        }
        WAKE.store(-1, Ordering::Release);
        // Only now are the ends of the pipe closed.
    }
}

/// Wait until something can be read from one of `fds` (or it has ended), at most `timeout`: which ones.
/// With select, since poll doesn't support /dev/tty on macOS.
fn readable<const N: usize>(fds: [RawFd; N], timeout: Option<Duration>) -> io::Result<[bool; N]> {
    if fds.iter().any(|&fd| fd < 0 || fd as usize >= libc::FD_SETSIZE) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let deadline = timeout.map(|t| Instant::now() + t);
    loop {
        let mut left = deadline.map(|d| {
            let left = d.saturating_duration_since(Instant::now());
            libc::timeval { tv_sec: left.as_secs() as libc::time_t, tv_usec: left.subsec_micros() as libc::suseconds_t }
        });
        let left = left.as_mut().map_or(std::ptr::null_mut(), |t| t as *mut _);
        let none = std::ptr::null_mut();
        // SAFETY: every descriptor fits in the set (checked above).
        unsafe {
            let mut set: libc::fd_set = std::mem::zeroed();
            fds.iter().for_each(|&fd| libc::FD_SET(fd, &mut set));
            let end = fds.iter().max().map_or(0, |fd| fd + 1);
            match check(libc::select(end, &mut set, none, none, left)) {
                Ok(()) => return Ok(fds.map(|fd| libc::FD_ISSET(fd, &set))),
                // After a signal: `Signals`' pipe is readable now.
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

/// A thread that hands on the keys typed; it is stopped and waited for when this is dropped.
pub struct KeyWatcher {
    stop: OwnedFd,
    /// The other end, kept open for as long as anyone may write to `stop`.
    _stopped: Arc<OwnedFd>,
    alive: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl KeyWatcher {
    /// False once the watched input has ended or been stopped.
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

/// Hand every key typed on `fd` to `on_key`, on a thread of its own, until the input ends.
pub fn watch_keys(fd: RawFd, on_key: impl Fn(u8) + Send + 'static) -> io::Result<KeyWatcher> {
    let (stopped, stop) = pipe()?;
    let stopped = Arc::new(stopped);
    let watched = stopped.clone();
    let alive = Arc::new(AtomicBool::new(true));
    let thread_alive = alive.clone();
    struct MarkDone(Arc<AtomicBool>);
    impl Drop for MarkDone {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let thread = std::thread::Builder::new().name("whisperer-keys".into()).spawn(move || {
        let _done = MarkDone(thread_alive);
        read_keys(fd, watched.as_raw_fd(), on_key);
    })?;
    Ok(KeyWatcher { stop, _stopped: stopped, alive, thread: Some(thread) })
}

impl Drop for KeyWatcher {
    fn drop(&mut self) {
        // A byte rather than closing the pipe: a child process could have a copy of this end.
        unsafe { libc::write(self.stop.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

enum Next {
    Byte(u8),
    /// Nothing was typed in time.
    Nothing,
    /// Stopped, or the input ended.
    End,
}

/// True when a terminal descriptor has hung up rather than merely returning 0 under `VMIN = 0`
/// after its input queue was flushed.
fn tty_hung_up(fd: RawFd) -> bool {
    unsafe {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        if libc::poll(&mut pfd, 1, 0) == 1 && pfd.revents & libc::POLLHUP != 0 {
            return true;
        }
        let mut waiting: libc::c_int = 0;
        matches!(readable([fd], Some(Duration::ZERO)), Ok([true]) | Err(_))
            && (libc::ioctl(fd, libc::FIONREAD, &mut waiting) != 0 || waiting == 0)
    }
}

/// The next byte typed on `fd`, unless `stop` becomes readable first.
fn next_byte(fd: RawFd, stop: RawFd, timeout: Option<Duration>) -> Next {
    let is_tty = unsafe { libc::isatty(fd) == 1 };
    let deadline = timeout.map(|t| Instant::now() + t);
    loop {
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        match readable([fd, stop], left) {
            Err(_) | Ok([_, true]) => return Next::End,
            Ok([false, false]) => return Next::Nothing,
            Ok([true, false]) => match read_byte(fd) {
                Ok(Some(byte)) => return Next::Byte(byte),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Ok(None) if is_tty && !tty_hung_up(fd) => {
                    if left == Some(Duration::ZERO) {
                        return Next::Nothing;
                    }
                }
                Ok(None) | Err(_) => return Next::End,
            },
        }
    }
}

/// Hand on what is typed until `stop` is readable or the input ends. The sequences that arrow and
/// function keys send, and Alt with a key, are dropped: they begin with Esc and may contain a letter
/// that means something on its own.
fn read_keys(fd: RawFd, stop: RawFd, on_key: impl Fn(u8)) {
    const ESC: u8 = 0x1b;
    let mut next = next_byte(fd, stop, None);
    loop {
        next = match next {
            Next::End => return,
            Next::Nothing => next_byte(fd, stop, None),
            Next::Byte(ESC) => match next_byte(fd, stop, Some(ESC_DELAY)) {
                Next::Nothing => {
                    on_key(ESC);
                    Next::Nothing
                }
                Next::Byte(b'[') => loop {
                    // Parameters, then a final byte. Anything else means the sequence was cut off.
                    match next_byte(fd, stop, Some(ESC_DELAY)) {
                        Next::Byte(0x20..=0x3f) => {}
                        Next::Byte(0x40..=0x7e) => break Next::Nothing,
                        other => break other,
                    }
                },
                Next::Byte(b'O') => match next_byte(fd, stop, Some(ESC_DELAY)) {
                    Next::Byte(ESC) => Next::Byte(ESC),
                    Next::End => Next::End,
                    _ => Next::Nothing,
                },
                // Esc twice, or Alt with an arrow key.
                Next::Byte(ESC) => Next::Byte(ESC),
                Next::Byte(_) => Next::Nothing,
                Next::End => Next::End,
            },
            Next::Byte(key) => {
                on_key(key);
                Next::Nothing
            }
        };
    }
}

/// None at the end of the input; `Interrupted` when a signal came first.
fn read_byte(fd: RawFd) -> io::Result<Option<u8>> {
    let mut byte = 0u8;
    match unsafe { libc::read(fd, (&raw mut byte).cast(), 1) } {
        1 => Ok(Some(byte)),
        0 => Ok(None),
        _ => Err(io::Error::last_os_error()),
    }
}

/// A line typed on the terminal `fd` without being shown. None when `stop` becomes readable
/// first (Ctrl+C). The terminal is as before when this returns.
pub fn read_hidden(fd: RawFd, stop: RawFd) -> io::Result<Option<String>> {
    let _mode = Mode::hidden(fd)?;
    let mut line = Vec::new();
    loop {
        let [_, stopped] = readable([fd, stop], None)?;
        if stopped {
            return Ok(None);
        }
        match read_byte(fd) {
            Ok(None | Some(b'\n')) => return Ok(Some(String::from_utf8_lossy(&line).into_owned())),
            Ok(Some(b)) => line.push(b),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, channel};

    use super::*;

    /// A pseudo-terminal: (our end, the program's end).
    fn pty() -> (File, File) {
        let (mut ours, mut theirs) = (0, 0);
        let null = std::ptr::null_mut();
        check(unsafe { libc::openpty(&mut ours, &mut theirs, null, std::ptr::null_mut(), std::ptr::null_mut()) })
            .unwrap();
        // A child that a sibling test spawns would otherwise inherit these and keep the
        // hang-up away until it exits.
        for fd in [&mut ours, &mut theirs] {
            assert_eq!(unsafe { libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
        }
        unsafe { (File::from_raw_fd(ours), File::from_raw_fd(theirs)) }
    }

    fn flags(f: &File) -> libc::tcflag_t {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        check(unsafe { libc::tcgetattr(f.as_raw_fd(), &mut t) }).unwrap();
        t.c_lflag & (libc::ECHO | libc::ICANON | libc::ISIG)
    }

    #[test]
    fn modes_are_restored_when_dropped() {
        let (_ours, theirs) = pty();
        let before = flags(&theirs);
        assert_eq!(before, libc::ECHO | libc::ICANON | libc::ISIG);
        let mode = Mode::single_keys(theirs.as_raw_fd()).unwrap();
        assert_eq!(flags(&theirs), libc::ISIG, "Ctrl+C must still work");
        drop(mode);
        assert_eq!(flags(&theirs), before);
        assert!(Mode::hidden(File::open("/dev/null").unwrap().as_raw_fd()).is_err());
    }

    #[test]
    fn a_hidden_line_is_read_without_echo_and_ctrl_c_gives_up() {
        let (mut ours, theirs) = pty();
        let before = flags(&theirs);
        let stop = pty();
        let fd = theirs.as_raw_fd();
        // Typed only once echo is off, as after the prompt.
        let typist = std::thread::spawn(move || {
            while flags_of(fd) & libc::ECHO != 0 {
                std::thread::yield_now();
            }
            ours.write_all("sk-or-ä\n".as_bytes()).unwrap();
            ours
        });
        let line = read_hidden(fd, stop.1.as_raw_fd()).unwrap();
        assert_eq!(line.as_deref(), Some("sk-or-ä"));
        assert_eq!(flags(&theirs), before);
        let mut ours = typist.join().unwrap();
        // Whatever the terminal sends back now comes after this marker was written, so no echo
        // of the key precedes it.
        (&theirs).write_all(b"!").unwrap();
        let mut echoed = [0u8; 64];
        let n = ours.read(&mut echoed).unwrap();
        assert_eq!(&echoed[..n], b"!");

        let mut interrupt = stop.0;
        interrupt.write_all(b"x\n").unwrap();
        assert_eq!(read_hidden(fd, stop.1.as_raw_fd()).unwrap(), None);
        assert_eq!(flags(&theirs), before);
    }

    /// Signal handlers are per process, so they are tried in one of their own: this test binary
    /// again, running only the test `name`. True in that process.
    fn in_child(name: &str) -> bool {
        const CHILD: &str = "WHISPERER_SIGNAL_TEST";
        if std::env::var_os(CHILD).is_some() {
            // Whatever the parent ignores would stay ignored.
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGPIPE] {
                unsafe { libc::signal(signal, libc::SIG_DFL) };
            }
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("cli::tty::tests::{name}"), "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{}\n{said}{}", output.status, String::from_utf8_lossy(&output.stderr));
        assert!(said.contains("1 passed"), "no such test: {name}");
        false
    }

    fn action(signal: libc::c_int) -> libc::sigaction {
        let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
        check(unsafe { libc::sigaction(signal, std::ptr::null(), &mut now) }).unwrap();
        now
    }

    #[test]
    fn caught_signals_wake_the_waiter() {
        if !in_child("caught_signals_wake_the_waiter") {
            return;
        }
        let signals = Signals::catch().unwrap();
        assert!(!signals.wait(Duration::ZERO));
        for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
            assert_eq!(action(signal).sa_flags & libc::SA_RESTART, 0);
            unsafe {
                *libc::__error() = libc::EDOM;
                libc::raise(signal);
                assert_eq!(*libc::__error(), libc::EDOM, "the handler must leave errno alone");
            }
            assert!(signals.wait(Duration::from_secs(5)), "{signal}");
            assert!(read_byte(signals.fd()).unwrap().is_some());
        }
        // A second Ctrl+C must quit.
        assert_eq!(action(libc::SIGINT).sa_sigaction, libc::SIG_DFL);
    }

    #[test]
    fn dropped_signals_put_the_old_handlers_back() {
        static CAME: AtomicI32 = AtomicI32::new(0);
        extern "C" fn count(_: libc::c_int) {
            CAME.fetch_add(1, Ordering::SeqCst);
        }
        if !in_child("dropped_signals_put_the_old_handlers_back") {
            return;
        }
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            old.sa_sigaction = count as *const () as libc::sighandler_t;
            old.sa_flags = libc::SA_RESTART;
            check(libc::sigaction(libc::SIGTERM, &old, std::ptr::null_mut())).unwrap();
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        }
        let signals = Signals::catch().unwrap();
        assert_eq!(action(libc::SIGHUP).sa_sigaction, libc::SIG_IGN, "as under nohup");
        let fds = [signals.fd(), signals._write.as_raw_fd()];
        unsafe { libc::raise(libc::SIGINT) }; // which resets its handler
        drop(signals);
        for fd in fds {
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1, "a pipe end was left open");
        }

        assert_eq!(action(libc::SIGINT).sa_sigaction, libc::SIG_DFL);
        assert_eq!(action(libc::SIGHUP).sa_sigaction, libc::SIG_IGN);
        let term = action(libc::SIGTERM);
        assert_eq!(term.sa_sigaction, count as *const () as libc::sighandler_t);
        assert_eq!(term.sa_flags & libc::SA_RESTART, libc::SA_RESTART);
        unsafe { libc::raise(libc::SIGTERM) };
        assert_eq!(CAME.load(Ordering::SeqCst), 1);
        // A handler still running on another thread writes nowhere; SIGPIPE would end this process.
        assert_eq!(WAKE.load(Ordering::SeqCst), -1);
        on_signal(libc::SIGTERM);
    }

    /// As `whisperer key set` does it: /dev/tty, and a real Ctrl+C typed on it.
    #[test]
    fn a_hidden_line_works_on_dev_tty_and_ctrl_c_restores_the_echo() {
        if !in_child("a_hidden_line_works_on_dev_tty_and_ctrl_c_restores_the_echo") {
            return;
        }
        // Closing the terminal at the end would hang up on this process.
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
        let (ours, theirs) = pty();
        // Make the pseudo-terminal this process's own.
        check(unsafe { libc::setsid() }).unwrap();
        check(unsafe { libc::ioctl(theirs.as_raw_fd(), libc::TIOCSCTTY as libc::c_ulong, 0) }).unwrap();
        let tty = File::options().read(true).write(true).open("/dev/tty").unwrap();
        let before = flags(&tty);
        let signals = Signals::catch().unwrap();
        let read_typing = |typed: &'static [u8]| {
            let (mut ours, fd) = (ours.try_clone().unwrap(), theirs.as_raw_fd());
            let typist = std::thread::spawn(move || {
                while flags_of(fd) & libc::ECHO != 0 {
                    std::thread::yield_now();
                }
                ours.write_all(typed).unwrap();
            });
            let line = read_hidden(tty.as_raw_fd(), signals.fd()).unwrap();
            typist.join().unwrap();
            assert_eq!(flags(&tty), before);
            line
        };
        assert_eq!(read_typing(b"sk-or-x\n").as_deref(), Some("sk-or-x"));
        assert_eq!(read_typing(b"sk-or\x03"), None);
    }

    /// The keys `watch_keys` hands on, one by one.
    fn watched(fd: &impl AsRawFd) -> (KeyWatcher, Receiver<u8>) {
        let (send, keys) = channel();
        let watcher = watch_keys(fd.as_raw_fd(), move |key| send.send(key).unwrap()).unwrap();
        (watcher, keys)
    }

    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn escape_sequences_are_dropped_and_esc_alone_is_a_key() {
        let (input, typed) = pipe().unwrap();
        let mut typed = File::from(typed);
        let (_watcher, keys) = watched(&input);
        // Arrows (plain, with Ctrl, in application mode, with Alt), F5, F1 and Alt+c. Each is
        // followed by a digit to show that no more than the sequence is dropped.
        for (n, sequence) in
            ["\x1b[C", "\x1b[1;5C", "\x1bOC", "\x1b\x1b[C", "\x1b[15~", "\x1bOP", "\x1bc"].iter().enumerate()
        {
            typed.write_all(format!("{sequence}{n}").as_bytes()).unwrap();
            assert_eq!(keys.recv_timeout(LONG), Ok(b'0' + n as u8), "{sequence:?}");
        }
        typed.write_all(b"\x1b").unwrap();
        assert_eq!(keys.recv_timeout(LONG), Ok(0x1b));
        // A sequence that is cut off doesn't swallow the key typed later.
        typed.write_all(b"\x1b[1;").unwrap();
        std::thread::sleep(ESC_DELAY * 8);
        typed.write_all(b"s").unwrap();
        assert_eq!(keys.recv_timeout(LONG), Ok(b's'));
        assert!(keys.try_recv().is_err());
    }

    #[test]
    fn a_dropped_watcher_has_stopped_reading() {
        let (ours, theirs) = pty();
        let _mode = Mode::single_keys(theirs.as_raw_fd()).unwrap();
        let (watcher, keys) = watched(&theirs);
        (&ours).write_all(b"c").unwrap();
        assert_eq!(keys.recv_timeout(LONG), Ok(b'c'));
        drop(watcher);
        // Its thread is gone, and `on_key` with it; what is typed now is for someone else.
        assert_eq!(keys.try_recv(), Err(TryRecvError::Disconnected));
        (&ours).write_all(b"s").unwrap();
        assert_eq!(readable([theirs.as_raw_fd()], Some(LONG)).unwrap(), [true]);
        assert_eq!(read_byte(theirs.as_raw_fd()).unwrap(), Some(b's'));
        assert_eq!(read_byte(theirs.as_raw_fd()).unwrap(), None, "a read never waits");
    }

    #[test]
    fn a_watcher_ends_with_its_input_and_can_still_be_dropped() {
        let (input, typed) = pipe().unwrap();
        let (watcher, keys) = watched(&input);
        assert!(watcher.alive());
        drop(typed);
        assert_eq!(keys.recv_timeout(LONG), Err(RecvTimeoutError::Disconnected));
        let start = Instant::now();
        while watcher.alive() && start.elapsed() < LONG {
            std::thread::yield_now();
        }
        assert!(!watcher.alive());
        drop(watcher);
        assert!(readable([-1], None).is_err());
        assert!(readable([libc::FD_SETSIZE as RawFd], None).is_err());
    }

    #[test]
    fn a_tty_watcher_survives_an_input_flush_and_ends_on_hangup() {
        let (ours, theirs) = pty();
        let _mode = Mode::single_keys(theirs.as_raw_fd()).unwrap();
        let (watcher, keys) = watched(&theirs);
        assert!(watcher.alive());
        assert!(!tty_hung_up(theirs.as_raw_fd()));
        unsafe { libc::tcflush(theirs.as_raw_fd(), libc::TCIFLUSH) };
        assert!(!tty_hung_up(theirs.as_raw_fd()));
        (&ours).write_all(b"c").unwrap();
        assert_eq!(keys.recv_timeout(LONG), Ok(b'c'));
        assert!(watcher.alive());

        drop(ours);
        assert_eq!(keys.recv_timeout(LONG), Err(RecvTimeoutError::Disconnected));
        let start = Instant::now();
        while watcher.alive() && start.elapsed() < LONG {
            std::thread::yield_now();
        }
        assert!(!watcher.alive());
        assert!(tty_hung_up(theirs.as_raw_fd()));
    }

    fn flags_of(fd: RawFd) -> libc::tcflag_t {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        unsafe { libc::tcgetattr(fd, &mut t) };
        t.c_lflag
    }
}
