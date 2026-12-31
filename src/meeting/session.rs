//! Run a meeting in a child process, for a front end such as the dashboard.
//!
//! `whisperer meetings start --events` does the recording and everything after it, and prints one
//! JSON object per line (see `Runner` in cli.rs). This side only starts it, follows the events and
//! asks it to stop. No UI code here, so another front end can use it too.
//!
//! The child's stdin is a lifeline: "stop" ends the recording, "discard" also deletes it, and the
//! pipe closing is like "stop", so the meeting is finished in the background even if the front end is killed.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::util::lock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Starting,
    Recording,
    Finishing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageLevel {
    Info,
    Warning,
    Error,
}

/// What the child reported. Level events only change `MeetingSession::level`.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionEvent {
    Started,
    Status {
        /// The end of the latest transcribed chunk.
        excerpt: Option<String>,
        warning: Option<String>,
    },
    Message {
        text: String,
        level: MessageLevel,
    },
    Finishing,
    Finished {
        name: String,
        /// Nobody has said which speaker is the user, and someone was on the microphone.
        you_open: bool,
        /// False when finalize had errors (missing chunks, failed summary, save failure).
        ok: bool,
    },
    /// Stopped before capture began, as asked.
    Cancelled,
    /// The recording was thrown away, as asked.
    Discarded,
    /// The very last event, always sent. `detail`: the child's error or crash diagnostic on failure.
    Exited {
        code: Option<i32>,
        finished: bool,
        detail: String,
    },
}

/// Builds the command to run for a device; tests supply a shell script.
pub type MakeCommand = Arc<dyn Fn(Option<&str>) -> Command + Send + Sync>;

pub struct MeetingSession {
    shared: Arc<Shared>,
    command: MakeCommand,
}

struct Shared {
    on_event: Box<dyn Fn(SessionEvent) + Send + Sync>,
    inner: Mutex<Inner>,
}

struct Inner {
    state: State,
    level: f32,
    stdin: Option<ChildStdin>,
    /// Asked for while the child was being started, before there was a stdin to write it to.
    pending_end: Option<&'static [u8]>,
    /// Let go of while the child was being started.
    closed: bool,
}

impl Inner {
    fn new(state: State) -> Self {
        Inner { state, level: 0.0, stdin: None, pending_end: None, closed: false }
    }
}

/// This very program.
fn whisperer() -> Command {
    Command::new(std::env::current_exe().unwrap_or_else(|_| "whisperer".into()))
}

/// `whisperer meetings start --events [-d DEVICE]` with this very program.
pub fn command(device: Option<&str>) -> Command {
    let mut command = whisperer();
    command.args(["meetings", "start", "--events"]);
    if let Some(device) = device.filter(|d| !d.is_empty()) {
        command.args(["-d", device]);
    }
    command
}

/// Give the child its own session so a Ctrl-C or a closing terminal doesn't reach it.
fn detached(mut command: Command) -> Command {
    // SAFETY: setsid is async-signal-safe, and nothing else happens between fork and exec.
    unsafe {
        command.pre_exec(|| if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    command
}

/// As Python's `returncode`: the negated signal number for a killed child.
fn exit_code(status: ExitStatus) -> Option<i32> {
    status.code().or_else(|| status.signal().map(|s| -s))
}

/// Write a meeting's summary again, in a process that outlives the front end. Blocks; returns
/// whether it worked and the last thing it said.
pub fn summarize(meeting_id: &str) -> (bool, String) {
    run_to_end(summarize_command(meeting_id))
}

fn summarize_command(meeting_id: &str) -> Command {
    let mut command = whisperer();
    command.args(["meetings", "summarize", meeting_id]);
    command
}

/// Retry failed chunks and rewrite transcript and summary for a meeting, in a process that outlives
/// the front end. Blocks; returns whether it worked and the last relevant thing it said.
pub fn finalize(meeting_id: &str) -> (bool, String) {
    run_to_end(finalize_command(meeting_id))
}

fn finalize_command(meeting_id: &str) -> Command {
    let mut command = whisperer();
    command.args(["meetings", "finalize", meeting_id]);
    command
}

fn run_to_end(command: Command) -> (bool, String) {
    run_one_off(command).unwrap_or_else(|e| (false, e.to_string()))
}

fn run_one_off(command: Command) -> io::Result<(bool, String)> {
    // Plain-text subcommand. One pipe keeps both streams in order.
    let (mut output, writer) = io::pipe()?;
    let mut cmd = detached(command);
    cmd.stdin(Stdio::null()).stdout(writer.try_clone()?).stderr(writer);
    let mut child = cmd.spawn()?;
    drop(cmd); // it holds our writers, and reading ends only when all are closed
    let mut said = Vec::new();
    let _ = output.read_to_end(&mut said); // what arrived before a failure still counts
    let status = child.wait()?;
    let said = String::from_utf8_lossy(&said);
    let lines: Vec<&str> = said.trim().lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    // `finalize` prints "saved to <path>" even on failure; keep the actual failure line when it did.
    let last = if status.success() {
        lines.last().copied()
    } else {
        lines.iter().rev().find(|l| !l.starts_with("saved to ")).or(lines.last()).copied()
    };
    Ok((
        status.success(),
        last.map(str::to_owned).unwrap_or_else(|| format!("exit {}", exit_code(status).unwrap_or(-1))),
    ))
}

impl MeetingSession {
    /// `on_event` can be called concurrently by the stdout and stderr readers.
    pub fn new(on_event: impl Fn(SessionEvent) + Send + Sync + 'static, command: MakeCommand) -> Self {
        let inner = Mutex::new(Inner::new(State::Idle));
        MeetingSession { shared: Arc::new(Shared { on_event: Box::new(on_event), inner }), command }
    }

    /// False if a meeting is already running here.
    pub fn start(&self, device: Option<&str>) -> bool {
        {
            let mut inner = lock(&self.shared.inner);
            if inner.state != State::Idle {
                return false;
            }
            *inner = Inner::new(State::Starting);
        }
        if let Err(e) = self.launch(device) {
            *lock(&self.shared.inner) = Inner::new(State::Idle);
            (self.shared.on_event)(SessionEvent::Exited { code: None, finished: false, detail: e.to_string() });
        }
        true
    }

    fn launch(&self, device: Option<&str>) -> io::Result<()> {
        let mut child = detached((self.command)(device))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        {
            let mut inner = lock(&self.shared.inner);
            let mut stdin = child.stdin.take();
            // What was asked for meanwhile. A discard counts even if we then let go of the child.
            if let (Some(how), Some(stdin)) = (inner.pending_end.take(), &mut stdin) {
                let _ = stdin.write_all(how); // as in `end`
            }
            inner.stdin = stdin.filter(|_| !inner.closed);
        }
        let shared = self.shared.clone();
        let reader = std::thread::Builder::new().name("whisperer-meeting-events".into());
        // If this fails the closure is dropped, the lifeline closes and the child finishes alone.
        reader.spawn(move || shared.read(child)).map(drop).inspect_err(|_| self.close())
    }

    /// End the recording; the child then writes the transcript and the summary.
    pub fn stop(&self) {
        self.end(b"stop\n");
    }

    /// End the recording and delete it, without a transcript or a summary.
    pub fn discard(&self) {
        self.end(b"discard\n");
    }

    fn end(&self, how: &'static [u8]) {
        let mut inner = lock(&self.shared.inner);
        if matches!(inner.state, State::Starting | State::Recording) {
            inner.state = State::Finishing;
            match &mut inner.stdin {
                // Fails if the child is already gone; "exited" is on its way.
                Some(stdin) => drop(stdin.write_all(how)),
                None => inner.pending_end = Some(how), // `launch` sends it
            }
        }
    }

    /// Let go of the child: a recording ends, and the meeting is finished without us.
    pub fn close(&self) {
        let mut inner = lock(&self.shared.inner);
        inner.closed |= inner.stdin.take().is_none(); // then `launch` lets go of it
    }

    pub fn state(&self) -> State {
        lock(&self.shared.inner).state
    }

    /// Loudness of the latest audio, 0..1.
    pub fn level(&self) -> f32 {
        lock(&self.shared.inner).level
    }
}

impl Drop for MeetingSession {
    fn drop(&mut self) {
        self.close();
    }
}

impl Shared {
    fn read_stderr(&self, stderr: impl Read) -> Option<String> {
        let mut diagnostic = None;
        let mut panic: Option<String> = None;
        let mut backtrace = false;
        for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&line);
            let text = line.trim();
            if let Some(warning) = text.strip_prefix("whisperer: ") {
                (self.on_event)(SessionEvent::Message { text: warning.into(), level: MessageLevel::Warning });
            } else if text == "stack backtrace:" {
                backtrace = true;
            } else if text.contains("panicked at") {
                panic = Some(text.to_owned());
                backtrace = false;
            } else if backtrace || text.is_empty() || text.contains("RUST_BACKTRACE") {
                continue;
            } else if let Some(header) = &mut panic {
                // Rust usually prints the panic payload on the line after the location.
                if header.ends_with(':') {
                    header.push(' ');
                    header.push_str(text);
                }
            } else {
                diagnostic = Some(text.to_owned());
            }
        }
        panic.or(diagnostic)
    }

    fn read(self: Arc<Self>, mut child: Child) {
        let output = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let shared = self.clone();
        let reader = std::thread::Builder::new().name("whisperer-meeting-stderr".into());
        let diagnostics = reader.spawn(move || shared.read_stderr(stderr));
        let (mut error, mut message, mut finished) = (None, None, false);
        for line in BufReader::new(output).split(b'\n').map_while(Result::ok) {
            let Ok(event) = serde_json::from_slice::<Value>(&line) else { continue };
            let Some(kind) = event["event"].as_str() else { continue };
            let string = |key: &str| event[key].as_str().map(str::to_owned);
            let report = {
                let mut inner = lock(&self.inner);
                match kind {
                    "level" => {
                        inner.level = event["level"].as_f64().unwrap_or(0.0) as f32;
                        None
                    }
                    "status" => Some(SessionEvent::Status { excerpt: string("excerpt"), warning: string("warning") }),
                    "message" => {
                        let text = string("text").unwrap_or_default();
                        let level = match event["level"].as_str() {
                            Some("error") => MessageLevel::Error,
                            Some("warning") => MessageLevel::Warning,
                            _ => MessageLevel::Info,
                        };
                        if !text.is_empty() {
                            if level == MessageLevel::Error {
                                error = Some(text.clone());
                            } else {
                                message = Some(text.clone());
                            }
                        }
                        Some(SessionEvent::Message { text, level })
                    }
                    "started" => {
                        if inner.state == State::Starting {
                            inner.state = State::Recording;
                        }
                        Some(SessionEvent::Started)
                    }
                    "finishing" => {
                        (inner.state, inner.level) = (State::Finishing, 0.0);
                        Some(SessionEvent::Finishing)
                    }
                    "cancelled" => {
                        finished = true;
                        Some(SessionEvent::Cancelled)
                    }
                    "discarded" => {
                        finished = true;
                        Some(SessionEvent::Discarded)
                    }
                    "finished" => {
                        finished = true;
                        Some(SessionEvent::Finished {
                            name: string("name").unwrap_or_default(),
                            you_open: event["you_open"].as_bool().unwrap_or(false),
                            ok: event["ok"].as_bool().unwrap_or(true),
                        })
                    }
                    _ => None,
                }
            };
            if let Some(report) = report {
                (self.on_event)(report);
            }
        }
        let code = child.wait().ok().and_then(exit_code);
        // All warnings must have reached the front end before Exited, even on success.
        let diagnostic = match diagnostics {
            Ok(reader) => reader.join().unwrap_or_default(),
            Err(e) => Some(e.to_string()),
        };
        *lock(&self.inner) = Inner::new(State::Idle);
        // Older children reported failures as plain messages.
        let detail = if code == Some(0) { String::new() } else { error.or(diagnostic).or(message).unwrap_or_default() };
        (self.on_event)(SessionEvent::Exited { code, finished, detail });
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    const RECORDER: &str = r#"
echo '{"event": "started", "id": "x", "microphone": "Mic"}'
echo '{"event": "level", "level": 0.25}'
echo '{"event": "status", "done": 1, "excerpt": "hello — päivää", "warning": null}'
if read -r line && [ "$line" = stop ]; then how=stopped; else how=orphaned; fi
echo '{"event": "finishing"}'
printf %s "$how" > "$1"
echo '{"event": "finished", "id": "x", "name": "Sync", "you_open": true}'
"#;

    struct Rig {
        session: MeetingSession,
        events: mpsc::Receiver<SessionEvent>,
    }

    impl Rig {
        fn new(make: MakeCommand) -> Self {
            let (sender, events) = mpsc::channel();
            let session = MeetingSession::new(move |e| drop(sender.send(e)), make);
            Rig { session, events }
        }

        fn script(script: &'static str, arg: &Path) -> Self {
            let arg = arg.to_path_buf();
            Rig::new(Arc::new(move |_| {
                let mut c = Command::new("sh");
                c.args(["-c", script, "sh"]).arg(&arg);
                c
            }))
        }

        /// Events up to and including the first that matches.
        fn until(&self, wanted: impl Fn(&SessionEvent) -> bool) -> Vec<SessionEvent> {
            let mut seen = vec![];
            loop {
                let event = self.events.recv_timeout(Duration::from_secs(10)).expect("no such event");
                let done = wanted(&event);
                seen.push(event);
                if done {
                    return seen;
                }
            }
        }

        fn exited(&self) -> (Option<i32>, bool, String) {
            match self.until(|e| matches!(e, SessionEvent::Exited { .. })).pop() {
                Some(SessionEvent::Exited { code, finished, detail }) => (code, finished, detail),
                other => panic!("{other:?}"),
            }
        }
    }

    fn status(e: &SessionEvent) -> bool {
        matches!(e, SessionEvent::Status { .. })
    }

    #[test]
    fn records_until_stopped_and_can_start_again() {
        let dir = tempfile::tempdir().unwrap();
        let how = dir.path().join("how");
        let rig = Rig::script(RECORDER, &how);
        assert_eq!(rig.session.state(), State::Idle);
        assert!(rig.session.start(None));
        let seen = rig.until(status);
        assert_eq!(
            seen,
            [SessionEvent::Started, SessionEvent::Status { excerpt: Some("hello — päivää".into()), warning: None }]
        );
        assert_eq!((rig.session.state(), rig.session.level()), (State::Recording, 0.25));
        assert!(!rig.session.start(None)); // one at a time
        rig.session.stop();
        rig.session.stop();
        let seen = rig.until(|e| matches!(e, SessionEvent::Exited { .. }));
        assert_eq!(
            seen,
            [
                SessionEvent::Finishing,
                SessionEvent::Finished { name: "Sync".into(), you_open: true, ok: true },
                SessionEvent::Exited { code: Some(0), finished: true, detail: String::new() },
            ]
        );
        assert_eq!(std::fs::read_to_string(&how).unwrap(), "stopped");
        assert_eq!((rig.session.state(), rig.session.level()), (State::Idle, 0.0));
        assert!(rig.session.start(None));
        rig.session.stop();
        assert!(rig.exited().1);
    }

    #[test]
    fn discarding_is_not_a_failure() {
        let script =
            r#"echo '{"event": "started"}'; read -r line; [ "$line" = discard ] && echo '{"event": "discarded"}'"#;
        let rig = Rig::script(script, Path::new(""));
        rig.session.start(None);
        rig.until(|e| *e == SessionEvent::Started);
        rig.session.discard();
        rig.session.stop(); // too late
        rig.until(|e| *e == SessionEvent::Discarded);
        assert_eq!(rig.exited(), (Some(0), true, String::new()));
    }

    #[test]
    fn letting_go_of_the_child_leaves_it_to_finish() {
        for dropped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let how = dir.path().join("how");
            let Rig { session, events } = Rig::script(RECORDER, &how);
            session.start(None);
            while !status(&events.recv_timeout(Duration::from_secs(10)).unwrap()) {}
            if dropped {
                drop(session);
            } else {
                session.close();
            }
            while !matches!(events.recv_timeout(Duration::from_secs(10)).unwrap(), SessionEvent::Exited { .. }) {}
            assert_eq!(std::fs::read_to_string(&how).unwrap(), "orphaned");
        }
    }

    /// `act` on a session whose child is still being started; its stdin isn't there yet.
    fn while_launching(script: &'static str, arg: &Path, act: impl Fn(&MeetingSession)) -> Rig {
        let (launching, is_launching) = mpsc::channel();
        let (go, may_go) = mpsc::channel::<()>();
        let (may_go, arg) = (Mutex::new(may_go), arg.to_path_buf());
        let rig = Rig::new(Arc::new(move |_| {
            launching.send(()).unwrap();
            let _ = lock(&may_go).recv_timeout(Duration::from_secs(10));
            let mut c = Command::new("sh");
            c.args(["-c", script, "sh"]).arg(&arg);
            c
        }));
        let session = &rig.session;
        std::thread::scope(|scope| {
            scope.spawn(|| session.start(None));
            is_launching.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(session.state(), State::Starting);
            act(session);
            go.send(()).unwrap();
        });
        rig
    }

    #[test]
    fn a_stop_or_close_while_the_child_is_starting_is_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let how = dir.path().join("how");
        let stop = |s: &MeetingSession| {
            s.stop();
            assert_eq!(s.state(), State::Finishing);
            s.discard(); // too late
        };
        let rig = while_launching(RECORDER, &how, stop);
        assert_eq!(rig.exited(), (Some(0), true, String::new()));
        assert_eq!(std::fs::read_to_string(&how).unwrap(), "stopped");
        let rig = while_launching(RECORDER, &how, MeetingSession::close);
        assert_eq!(rig.exited(), (Some(0), true, String::new()));
        assert_eq!(std::fs::read_to_string(&how).unwrap(), "orphaned");
    }

    #[test]
    fn a_discard_while_the_child_is_starting_is_not_lost() {
        let script = r#"read -r line; [ "$line" = discard ] && echo '{"event": "discarded"}'"#;
        for then_close in [false, true] {
            let rig = while_launching(script, Path::new(""), |s| {
                s.discard();
                if then_close {
                    s.close();
                }
            });
            rig.until(|e| *e == SessionEvent::Discarded);
            assert_eq!(rig.exited(), (Some(0), true, String::new()));
        }
    }

    #[test]
    fn stderr_warnings_arrive_live_and_before_a_successful_exit() {
        let rig = Rig::script(
            r#"
echo '{"event":"started"}' >&2
printf '%262144s\n' '' >&2
echo 'whisperer: ignored option' >&2
read -r line
echo 'whisperer: no speaker labels' >&2
echo '{"event":"finished","name":"Sync"}'
"#,
            Path::new(""),
        );
        rig.session.start(None);
        let warning = |text: &str| SessionEvent::Message { text: text.into(), level: MessageLevel::Warning };
        // More than a pipeful on stderr before any stdout, followed by a wait for our stop.
        assert_eq!(rig.until(|_| true), [warning("ignored option")]);
        rig.session.stop();
        let mut seen = rig.until(|e| matches!(e, SessionEvent::Exited { .. }));
        assert_eq!(seen.pop(), Some(SessionEvent::Exited { code: Some(0), finished: true, detail: String::new() }));
        // Either pipe can be read first.
        assert_eq!(seen.len(), 2);
        assert!(seen.contains(&warning("no speaker labels")));
        assert!(seen.contains(&SessionEvent::Finished { name: "Sync".into(), you_open: false, ok: true }));
    }

    #[test]
    fn cancelling_before_recording_and_finished_with_errors_are_parsed() {
        let rig = Rig::script(r#"echo '{"event":"cancelled"}'; exit 1"#, Path::new(""));
        rig.session.start(None);
        assert_eq!(
            rig.until(|e| matches!(e, SessionEvent::Exited { .. })),
            [SessionEvent::Cancelled, SessionEvent::Exited { code: Some(1), finished: true, detail: String::new() }]
        );

        let rig = Rig::script(
            r#"echo '{"event":"finished","name":"Sync","you_open":true,"ok":false}'; exit 1"#,
            Path::new(""),
        );
        rig.session.start(None);
        assert_eq!(
            rig.until(|e| matches!(e, SessionEvent::Exited { .. })),
            [
                SessionEvent::Finished { name: "Sync".into(), you_open: true, ok: false },
                SessionEvent::Exited { code: Some(1), finished: true, detail: String::new() },
            ]
        );
    }

    #[test]
    fn a_panic_survives_the_backtrace_and_its_hint() {
        let rig = Rig::script(
            r#"
echo '{"event":"message","text":"starting"}'
echo "thread 'main' panicked at src/main.rs:42:1:" >&2
echo 'recorder failed' >&2
echo 'stack backtrace:' >&2
echo '   0: std::panicking::begin_panic' >&2
echo 'note: run with `RUST_BACKTRACE=full` for a verbose backtrace.' >&2
exit 101
"#,
            Path::new(""),
        );
        rig.session.start(None);
        assert_eq!(
            rig.exited(),
            (Some(101), false, "thread 'main' panicked at src/main.rs:42:1: recorder failed".into())
        );

        let rig = Rig::script(
            r#"echo "thread 'main' panicked at 'boom'" >&2
echo 'note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace' >&2
exit 101"#,
            Path::new(""),
        );
        rig.session.start(None);
        assert_eq!(rig.exited(), (Some(101), false, "thread 'main' panicked at 'boom'".into()));
    }

    #[test]
    fn messages_have_levels_and_a_structured_error_wins_over_stderr_and_later_notices() {
        let rig = Rig::script(
            r#"
echo '{"event":"message","text":"legacy"}'
echo '{"event":"message","level":"info","text":"opening"}'
echo '{"event":"message","level":"error","text":"capture denied"}'
echo '{"event":"message","level":"warning","text":"no recording saved"}'
echo 'unrelated stderr' >&2
exit 1
"#,
            Path::new(""),
        );
        rig.session.start(None);
        assert_eq!(
            rig.until(|e| matches!(e, SessionEvent::Exited { .. })),
            [
                SessionEvent::Message { text: "legacy".into(), level: MessageLevel::Info },
                SessionEvent::Message { text: "opening".into(), level: MessageLevel::Info },
                SessionEvent::Message { text: "capture denied".into(), level: MessageLevel::Error },
                SessionEvent::Message { text: "no recording saved".into(), level: MessageLevel::Warning },
                SessionEvent::Exited { code: Some(1), finished: false, detail: "capture denied".into() },
            ]
        );
    }

    #[test]
    fn a_child_that_dies_says_why() {
        let nowhere = Path::new("");
        let rig = Rig::script(r#"echo '{"event": "message", "text": "no API key"}'; exit 1"#, nowhere);
        rig.session.start(None);
        assert_eq!(rig.exited(), (Some(1), false, "no API key".into()));
        // Not an event but a crash on stderr, after noise that parses as JSON.
        let rig = Rig::script("echo '[1]'; echo boom >&2; echo; exit 101", nowhere);
        rig.session.start(None);
        assert_eq!(rig.exited(), (Some(101), false, "boom".into()));
        let rig = Rig::script("kill -9 $$", nowhere);
        rig.session.start(None);
        assert_eq!(rig.exited().0, Some(-9));
    }

    #[test]
    fn a_child_that_cannot_start() {
        let rig = Rig::new(Arc::new(|_| Command::new("/nonexistent/whisperer")));
        assert!(rig.session.start(None));
        let (code, finished, detail) = rig.exited();
        assert_eq!((code, finished, rig.session.state()), (None, false, State::Idle));
        assert!(!detail.is_empty());
    }

    #[test]
    fn a_one_off_command_reports_its_last_words() {
        let sh = |script: &str| {
            let mut c = Command::new("sh");
            c.args(["-c", script]);
            run_to_end(c)
        };
        assert_eq!(sh("echo one; echo 'saved to x' >&2; echo"), (true, "saved to x".into()));
        assert_eq!(
            sh("echo 'summary failed: HTTP 500'; echo 'saved to /tmp/m'; exit 1"),
            (false, "summary failed: HTTP 500".into())
        );
        assert_eq!(sh("exit 3"), (false, "exit 3".into()));
        // A session of its own: the shell leads its process group, unlike a plain child of ours.
        assert_eq!(sh(r#"[ "$(ps -o pgid= -p $$ | tr -d ' ')" = $$ ] && echo own"#), (true, "own".into()));
        assert!(!run_to_end(Command::new("/nonexistent/whisperer")).0);
    }

    #[test]
    fn command_runs_this_whisperer() {
        let cmd = command(Some("USB Mic"));
        assert_eq!(cmd.get_program(), std::env::current_exe().unwrap());
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["meetings", "start", "--events", "-d", "USB Mic"]);
        assert_eq!(command(None).get_args().count(), 3);

        let id = "2026-12-21_10-00-00";
        for (cmd, action) in [(summarize_command(id), "summarize"), (finalize_command(id), "finalize")] {
            assert_eq!(cmd.get_program(), std::env::current_exe().unwrap());
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["meetings", action, id]);
        }
    }
}
