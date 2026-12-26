//! Run a meeting in a child process, for a front end such as the dashboard.
//!
//! `whisperer meetings start --events` does the recording and everything after it, and prints one
//! JSON object per line (see `Runner` in cli.rs). This side only starts it, follows the events and
//! asks it to stop. No UI code here, so another front end can use it too.
//!
//! The child's stdin is a lifeline: "stop" ends the recording, "discard" also deletes it, and the
//! pipe closing is like "stop", so the meeting is finished in the background even if the front end is killed.

use std::io::{self, BufRead, BufReader, PipeReader, Read, Write};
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

/// What the child reported. Level events only change `MeetingSession::level`.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionEvent {
    Started,
    Status {
        /// The end of the latest transcribed chunk.
        excerpt: Option<String>,
        warning: Option<String>,
    },
    Message(String),
    Finishing,
    Finished {
        name: String,
        /// Nobody has said which speaker is the user, and someone was on the microphone.
        you_open: bool,
    },
    /// The recording was thrown away, as asked.
    Discarded,
    /// The very last event, always sent. `detail`: the child's last words when it failed.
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

/// Start `command` in a session of its own, so that a Ctrl-C or a closing terminal doesn't reach
/// it, with stderr joined to stdout so that nothing is ever printed over the front end.
fn spawn_detached(mut command: Command, stdin: Stdio) -> io::Result<(Child, PipeReader)> {
    let (output, writer) = io::pipe()?;
    command.stdin(stdin).stdout(writer.try_clone()?).stderr(writer);
    // SAFETY: setsid is async-signal-safe, and nothing else happens between fork and exec.
    unsafe {
        command.pre_exec(|| if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    // `command` goes out of scope here and with it our ends of the pipe: the reader sees the end.
    Ok((command.spawn()?, output))
}

/// As Python's `returncode`: the negated signal number for a killed child.
fn exit_code(status: ExitStatus) -> Option<i32> {
    status.code().or_else(|| status.signal().map(|s| -s))
}

/// Write a meeting's summary again, in a process that outlives the front end. Blocks; returns
/// whether it worked and the last thing it said.
pub fn summarize(meeting_id: &str) -> (bool, String) {
    let mut command = whisperer();
    command.args(["meetings", "summarize", meeting_id]);
    run_to_end(command)
}

fn run_to_end(command: Command) -> (bool, String) {
    let (mut child, mut output) = match spawn_detached(command, Stdio::null()) {
        Ok(started) => started,
        Err(e) => return (false, e.to_string()),
    };
    let mut said = Vec::new();
    let _ = output.read_to_end(&mut said); // what arrived before a failure still counts
    let status = match child.wait() {
        Ok(status) => status,
        Err(e) => return (false, e.to_string()),
    };
    let said = String::from_utf8_lossy(&said);
    let last = said.trim().lines().next_back().map(str::to_owned);
    (status.success(), last.unwrap_or_else(|| format!("exit {}", exit_code(status).unwrap_or(-1))))
}

impl MeetingSession {
    /// `on_event` is called on a reader thread.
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
        let (mut child, output) = spawn_detached((self.command)(device), Stdio::piped())?;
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
        reader.spawn(move || shared.read(child, output)).map(drop).inspect_err(|_| self.close())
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
    fn read(&self, mut child: Child, output: PipeReader) {
        let (mut detail, mut finished) = (String::new(), false);
        let mut output = BufReader::new(output);
        let mut line = Vec::new();
        while matches!(output.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            let text = String::from_utf8_lossy(&line).trim().to_owned();
            line.clear();
            let event: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let Some(kind) = event["event"].as_str() else {
                // A warning or a panic message.
                if !text.is_empty() {
                    detail = text;
                }
                continue;
            };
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
                        detail = string("text").unwrap_or_default();
                        Some(SessionEvent::Message(detail.clone()))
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
                    "discarded" => {
                        finished = true;
                        Some(SessionEvent::Discarded)
                    }
                    "finished" => {
                        finished = true;
                        Some(SessionEvent::Finished {
                            name: string("name").unwrap_or_default(),
                            you_open: event["you_open"].as_bool().unwrap_or(false),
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
        *lock(&self.inner) = Inner::new(State::Idle);
        if code == Some(0) {
            detail.clear();
        }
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
                SessionEvent::Finished { name: "Sync".into(), you_open: true },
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
    }
}
