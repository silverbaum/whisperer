//! Merge per-chunk anonymous diarization labels into meeting-wide speakers, and render the
//! transcript as markdown. Speakers are matched by voice (voices.rs); `reconcile`, which only has
//! the words to go by, is for when that fails.

use std::collections::{BTreeMap, HashMap};

use super::{Chunks, Pair, Sides};
use crate::openrouter::{Remote, Usage};

pub const YOU: &str = "You";

pub struct Reconciled {
    pub mapping: HashMap<Pair, String>,
    /// False when the LLM call or its answer failed; every pair then has its own label.
    pub ok: bool,
    pub usage: Usage,
}

/// Map every (chunk, local speaker) to "Speaker N", numbered by first appearance, by asking a
/// chat model.
pub fn reconcile(
    _chunks: &Chunks,
    _sides: &Sides,
    _model: &str,
    _data_policy: &str,
    _remote: &dyn Remote,
) -> Reconciled {
    todo!()
}

/// `voices::match_voices`'s answer as "Speaker N", numbered by first appearance.
pub fn by_voice(_chunks: &Chunks, _voices: &HashMap<Pair, usize>) -> HashMap<Pair, String> {
    todo!()
}

/// mm:ss, or h:mm:ss from an hour on.
pub fn stamp(_seconds: f64) -> String {
    todo!()
}

/// What a "Speaker N" label is shown as: "You", the name the user gave, or itself.
pub fn shown<'a>(_label: &'a str, _you: Option<&[String]>, _names: &'a BTreeMap<String, String>) -> &'a str {
    todo!()
}

/// A chunk without a transcript.
pub struct Gap {
    pub index: i64,
    pub offset_s: f64,
    pub duration_s: f64,
}

/// Markdown transcript; consecutive segments by one speaker form one paragraph, and every gap
/// becomes a note in time order.
pub fn render(
    _chunks: &Chunks,
    _mapping: &HashMap<Pair, String>,
    _offsets: &HashMap<i64, f64>,
    _gaps: &[Gap],
    _you: Option<&[String]>,
    _names: &BTreeMap<String, String>,
) -> String {
    todo!()
}
