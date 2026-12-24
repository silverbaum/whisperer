//! Which side of a call each diarized speaker is on, from how loud the two channels were.
//!
//! The microphone and the computer's audio are mixed before transcription, but their levels are
//! kept. Someone on the call is always audible in the computer's audio; someone in the room never
//! is. (The other way round proves nothing: loudspeakers leak into the mic.) A side is only named
//! when nearly all of the evidence agrees, else it is "unsure".

use std::collections::BTreeMap;

use super::Side;
use crate::openrouter::Segment;

pub const FRAME_S: f64 = 0.1; // one level per channel per frame
pub const SILENCE_DB: i8 = -127;

/// dB per frame of each channel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Levels {
    pub mic: Vec<i8>,
    pub system: Vec<i8>,
}

/// The segments, and the side of every speaker in them. A speaker with clear stretches on both
/// sides is two people the diarizer took for one: the mic part gets a new number.
pub fn attribute(_segments: Vec<Segment>, _levels: Option<&Levels>) -> (Vec<Segment>, BTreeMap<i64, Side>) {
    todo!()
}
