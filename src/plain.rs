//! Plain terminal front end: turns engine events into log lines plus one animated status line
//! (recording meter, transcribing/cleanup spinner).

use crate::engine::{Dictation, Event};
use crate::indicator::{Level, Out};

/// "whisperer: MSG" on stderr, wiping a half-drawn status line so the two don't mix.
pub fn log(_msg: &str) {
    todo!()
}

pub fn cost_line(_d: &Dictation) -> String {
    todo!()
}

pub struct PlainUi {
    // TODO(plain)
}

pub struct PlainOptions {
    pub show_session_cost: bool,
    /// False when the caller prints the text itself.
    pub echo_text: bool,
}

impl PlainUi {
    /// On stderr.
    pub fn new(_level: Level, _opts: PlainOptions) -> Self {
        todo!()
    }
    pub fn with_out(_out: Out, _is_tty: bool, _level: Level, _opts: PlainOptions) -> Self {
        todo!()
    }
    /// Called from the engine's threads.
    pub fn handle(&self, _event: &Event) {
        todo!()
    }
    pub fn close(&self) {
        todo!()
    }
}
