//! One animated status line at the bottom of the terminal (plain mode, on stderr).
//!
//! Recording: a pulsing dot, elapsed time and a scrolling microphone level meter. Working: a
//! spinner with a label. Does nothing when stderr isn't a TTY.

use std::io::Write;
use std::sync::{Arc, Mutex};

pub const BARS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
pub const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
pub const CLEAR: &str = "\r\x1b[K";

pub type Level = Arc<dyn Fn() -> f32 + Send + Sync>;
/// Where the line is drawn; everything written to the terminal while it animates goes through
/// this lock.
pub type Out = Arc<Mutex<dyn Write + Send>>;

/// The bar for a loudness (RMS, 0..1), on a log scale.
pub fn level_bar(_rms: f32) -> char {
    todo!()
}

pub struct StatusLine {
    // TODO(indicator)
}

impl StatusLine {
    /// `enabled`: whether `out` is a terminal.
    pub fn new(_out: Out, _enabled: bool) -> Self {
        todo!()
    }
    pub fn enabled(&self) -> bool {
        todo!()
    }
    pub fn recording(&self, _level: Level) {
        todo!()
    }
    pub fn spinner(&self, _label: &str) {
        todo!()
    }
    /// Remove the status line and stop redrawing until the next status.
    pub fn clear(&self) {
        todo!()
    }
    /// Print a full line above the status line (which redraws next frame).
    pub fn print_line(&self, _text: &str) {
        todo!()
    }
}
