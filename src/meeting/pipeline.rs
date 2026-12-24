//! Chunk transcription pipeline: one worker thread, diarized STT per chunk.

use std::sync::{Arc, Mutex};

use super::Chunks;
use super::chunker::Chunk;
use super::store::Meeting;
use crate::openrouter::{DiarizeRequest, Remote};

/// The meeting while several threads work on it.
pub type SharedMeeting = Arc<Mutex<Meeting>>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub done: usize,
    pub pending: usize,
    pub failed: usize,
    /// The last segment of the latest transcribed chunk.
    pub last_text: Option<String>,
    pub last_age_s: Option<f64>,
    /// The end of the latest transcribed chunk, on one line.
    pub excerpt: Option<String>,
    /// Chunks that could not even be saved (their audio is gone).
    pub lost: usize,
    pub error: Option<String>,
    pub keyterms_refused: bool,
}

pub struct Pipeline {
    // TODO(pipeline)
}

impl Pipeline {
    /// `request` has the model, language, key terms and data policy for every chunk.
    pub fn new(_meeting: SharedMeeting, _remote: Arc<dyn Remote>, _request: DiarizeRequest) -> Self {
        todo!()
    }
    /// Save the chunk and queue it. Failures are counted for `status()`; the only error is a
    /// submit after `join`.
    pub fn submit(&self, _chunk: Chunk) -> Result<(), String> {
        todo!()
    }
    /// Save the chunk still being recorded, without transcribing it.
    pub fn checkpoint(&self, _chunk: Chunk) {
        todo!()
    }
    /// Transcribe the chunk's part already on disk again.
    pub fn retry(&self, _index: i64) {
        todo!()
    }
    /// Wait until everything queued is transcribed. Calling it again does nothing.
    pub fn join(&self) {
        todo!()
    }
    pub fn status(&self) -> Status {
        todo!()
    }
    pub fn segments(&self) -> Chunks {
        todo!()
    }
}
