//! Run a meeting in a child process, for a front end such as the dashboard.
//!
//! `whisperer meetings start --events` does the recording and everything after it, and prints one
//! JSON object per line (see `cli::Emit`). This side only starts it, follows the events and asks it
//! to stop. No UI code here, so another front end can use it too.
//!
//! The child's stdin is a lifeline: "stop" ends the recording, and so does the pipe closing, so the
//! meeting is finished in the background even if the front end is killed.

use std::process::Command;
use std::sync::Arc;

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
    // TODO(meetcli)
}

/// `whisperer meetings start --events [-d DEVICE]` with this very program.
pub fn command(_device: Option<&str>) -> Command {
    todo!()
}

/// Write a meeting's summary again, in a process that outlives the front end. Blocks; returns
/// whether it worked and the last thing it said.
pub fn summarize(_meeting_id: &str) -> (bool, String) {
    todo!()
}

impl MeetingSession {
    /// `on_event` is called on a reader thread.
    pub fn new(_on_event: impl Fn(SessionEvent) + Send + Sync + 'static, _command: MakeCommand) -> Self {
        todo!()
    }
    /// False if a meeting is already running here.
    pub fn start(&self, _device: Option<&str>) -> bool {
        todo!()
    }
    /// End the recording; the child then writes the transcript and the summary.
    pub fn stop(&self) {
        todo!()
    }
    /// Let go of the child: a recording ends, and the meeting is finished without us.
    pub fn close(&self) {
        todo!()
    }
    pub fn state(&self) -> State {
        todo!()
    }
    /// Loudness of the latest audio, 0..1.
    pub fn level(&self) -> f32 {
        todo!()
    }
}
