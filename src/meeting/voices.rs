//! Recognise the same person across chunks by voice.
//!
//! Every chunk is diarized on its own, so its speaker numbers mean nothing elsewhere. For a "roll
//! call", short clips of every (chunk, local speaker) are put into one recording and that is
//! diarized: clips that get the same number are the same voice. Its cost hardly depends on the
//! length of the meeting, and it works where the words give nothing away.
//!
//! One roll call sometimes takes two similar voices for one, so there are several, in different
//! orders, and what the chunks themselves say has the last word: two people the diarizer told
//! apart within a chunk are never merged.

use std::collections::HashMap;

use super::{Chunks, Pair, Sides};
use crate::openrouter::{ApiError, DiarizeRequest, Remote};

/// Each (chunk, speaker)'s voice as a group number, and the cost. `load` gives a chunk's 16 kHz
/// samples. Err if no roll call succeeded.
pub fn match_voices(
    _chunks: &Chunks,
    _load: &dyn Fn(i64) -> Option<Vec<f32>>,
    _sides: &Sides,
    _remote: &dyn Remote,
    _request: &DiarizeRequest,
) -> Result<(HashMap<Pair, usize>, f64), ApiError> {
    todo!()
}
