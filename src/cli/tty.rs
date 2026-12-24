//! The terminal: modes that are put back, and signals that wake a waiting thread.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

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
            t.c_cc[libc::VMIN] = 1;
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

/// The write end of the pipe the signal handler reports to.
static WAKE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    // Only async-signal-safe calls here.
    unsafe { libc::write(WAKE.load(Ordering::Relaxed), [1u8].as_ptr().cast(), 1) };
}

/// Ctrl+C, SIGTERM and SIGHUP, turned into a readable file descriptor, so that the program can
/// restore the terminal and finish its work before it leaves.
pub struct Signals {
    pipe: OwnedFd,
}

impl Signals {
    /// Once per process.
    pub fn catch() -> io::Result<Signals> {
        let mut ends = [0; 2];
        check(unsafe { libc::pipe(ends.as_mut_ptr()) })?;
        for fd in ends {
            check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
        }
        check(unsafe { libc::fcntl(ends[1], libc::F_SETFL, libc::O_NONBLOCK) })?;
        WAKE.store(ends[1], Ordering::Relaxed); // stays open for as long as the handlers do
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only writes to a pipe.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                check(libc::sigaction(signal, std::ptr::null(), &mut old))?;
                if old.sa_sigaction == libc::SIG_IGN {
                    continue; // nohup and the like: leave it ignored
                }
                let mut new: libc::sigaction = std::mem::zeroed();
                new.sa_sigaction = on_signal as *const () as libc::sighandler_t;
                new.sa_flags = libc::SA_RESTART;
                // A second Ctrl+C quits at once, should shutting down hang.
                if signal == libc::SIGINT {
                    new.sa_flags |= libc::SA_RESETHAND;
                }
                check(libc::sigaction(signal, &new, std::ptr::null_mut()))?;
            }
        }
        // SAFETY: a fresh descriptor that nothing else owns.
        Ok(Signals { pipe: unsafe { OwnedFd::from_raw_fd(ends[0]) } })
    }

    /// True once a signal has arrived, waiting at most `timeout` for it.
    pub fn wait(&self, timeout: Duration) -> bool {
        let mut fds = [readable(self.pipe.as_raw_fd())];
        poll(&mut fds, timeout.as_millis() as i32) && fds[0].revents != 0
    }

    pub fn fd(&self) -> RawFd {
        self.pipe.as_raw_fd()
    }
}

fn readable(fd: RawFd) -> libc::pollfd {
    libc::pollfd { fd, events: libc::POLLIN, revents: 0 }
}

/// False on a timeout, an interruption or an error.
fn poll(fds: &mut [libc::pollfd], timeout_ms: i32) -> bool {
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) > 0 }
}

/// Hand every key typed on `fd` to `on_key`, on a thread of its own, until the input ends.
pub fn watch_keys(fd: RawFd, on_key: impl Fn(u8) + Send + 'static) {
    std::thread::spawn(move || {
        while let Ok(Some(key)) = read_byte(fd) {
            on_key(key);
        }
    });
}

/// None at the end of the input.
fn read_byte(fd: RawFd) -> io::Result<Option<u8>> {
    loop {
        let mut byte = 0u8;
        match unsafe { libc::read(fd, (&raw mut byte).cast(), 1) } {
            1 => return Ok(Some(byte)),
            0 => return Ok(None),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

/// A line typed on the terminal `fd` without being shown. None when `stop` becomes readable
/// first (Ctrl+C). The terminal is as before when this returns.
pub fn read_hidden(fd: RawFd, stop: RawFd) -> io::Result<Option<String>> {
    let _mode = Mode::hidden(fd)?;
    let mut line = Vec::new();
    loop {
        let mut fds = [readable(fd), readable(stop)];
        if !poll(&mut fds, -1) {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[1].revents != 0 {
            return Ok(None);
        }
        match read_byte(fd)? {
            None | Some(b'\n') => return Ok(Some(String::from_utf8_lossy(&line).into_owned())),
            Some(b) => line.push(b),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{Read, Write};

    use super::*;

    /// A pseudo-terminal: (our end, the program's end).
    fn pty() -> (File, File) {
        let (mut ours, mut theirs) = (0, 0);
        let null = std::ptr::null_mut();
        check(unsafe { libc::openpty(&mut ours, &mut theirs, null, std::ptr::null_mut(), std::ptr::null_mut()) })
            .unwrap();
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
    /// again, running only this test.
    #[test]
    fn caught_signals_wake_the_waiter() {
        const CHILD: &str = "WHISPERER_SIGNAL_TEST";
        if std::env::var_os(CHILD).is_none() {
            let name = "cli::tty::tests::caught_signals_wake_the_waiter";
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env(CHILD, "1")
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "{status}");
            return;
        }
        // Whatever the parent ignores would stay ignored.
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            unsafe { libc::signal(signal, libc::SIG_DFL) };
        }
        let signals = Signals::catch().unwrap();
        assert!(!signals.wait(Duration::ZERO));
        for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
            unsafe { libc::raise(signal) };
            assert!(signals.wait(Duration::from_millis(40)), "{signal}");
            assert!(read_byte(signals.fd()).unwrap().is_some());
        }
        // A second Ctrl+C must quit.
        let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
        check(unsafe { libc::sigaction(libc::SIGINT, std::ptr::null(), &mut now) }).unwrap();
        assert_eq!(now.sa_sigaction, libc::SIG_DFL);
    }

    fn flags_of(fd: RawFd) -> libc::tcflag_t {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        unsafe { libc::tcgetattr(fd, &mut t) };
        t.c_lflag
    }
}
