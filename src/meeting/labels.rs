//! Who is who in a recorded meeting: the names and "You" shown instead of "Speaker N", and what
//! helps to tell the speakers apart. No capture or network code, so the dashboard can use it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;

use super::store::Meeting;
use super::{Chunks, Pair, Side, Sides};

pub const MAX_NAME: usize = 40;

#[derive(Clone, Debug, PartialEq)]
pub struct Voice {
    /// "Speaker N"
    pub label: String,
    pub seconds: f64,
    pub sides: BTreeSet<Side>,
    /// (offset in the meeting, text)
    pub samples: Vec<(f64, String)>,
}

/// The transcribed chunks.
pub fn segments(_meeting: &Meeting) -> Chunks {
    todo!()
}

pub fn sides(_meeting: &Meeting) -> Sides {
    todo!()
}

pub fn mapping(_meeting: &Meeting) -> HashMap<Pair, String> {
    todo!()
}

/// transcript.md (uncleaned) from the chunks in meta and the stored speaker map.
pub fn render(_meeting: &Meeting) -> String {
    todo!()
}

pub fn shown(meeting: &Meeting, label: &str) -> String {
    super::speakers::shown(label, meeting.you.as_deref(), &meeting.names).to_string()
}

/// Every speaker with the longest things they said, in the order they were said.
pub fn voices(_meeting: &Meeting, _samples: usize) -> Vec<Voice> {
    todo!()
}

/// A name that can stand in a transcript's `**name** (00:00)` line.
pub fn clean_name(_name: &str) -> String {
    todo!()
}

/// Store who is who and put it in transcript.md, whose cleaned text stays. Ok(false) if that was
/// edited by hand, so its speaker lines no longer match and were left alone. The caller holds the
/// meeting's lock.
pub fn assign(
    _meeting: &mut Meeting,
    _you: Option<Vec<String>>,
    _names: &BTreeMap<String, String>,
) -> io::Result<bool> {
    todo!()
}

/// After the speakers were numbered again: the user's names and "You" follow the (chunk, speaker)
/// pairs they were given to. `before` is the old `meeting.speakers`.
pub fn carry_over(_meeting: &mut Meeting, _before: &[(String, String)]) {
    todo!()
}
