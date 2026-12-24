//! Mix the meeting's mic and system streams and cut them into chunks.
//!
//! Buffers arrive per channel, at irregular sizes, each with a PTS on the shared meeting clock.
//! Both channels are placed on one timeline (sample index = (pts - origin) * rate, origin = the
//! first buffer's PTS), summed (mic x0.7, system x1.0) and cut into chunks: at the first quiet
//! stretch once `min_s` is reached, or exactly at `max_s`.
//!
//! Not synchronised: the owner puts it in a Mutex, since ScreenCaptureKit may deliver the two
//! channels on different threads at once.

use super::channels::Levels;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channel {
    Mic,
    System,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    /// 1-based.
    pub index: i64,
    /// Start on the meeting clock (0 = first buffer).
    pub offset_s: f64,
    /// Mono, in [-1, 1].
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    /// Each channel's loudness before the mix.
    pub levels: Option<Levels>,
}

impl Chunk {
    pub fn duration_s(&self) -> f64 {
        self.samples.len() as f64 / self.sample_rate as f64
    }
}

#[derive(Clone, Debug)]
pub struct ChunkerOptions {
    pub sample_rate: u32,
    pub min_s: f64,
    pub max_s: f64,
    pub silence_s: f64,
    pub silence_db: f64,
}

impl Default for ChunkerOptions {
    fn default() -> Self {
        ChunkerOptions { sample_rate: 16000, min_s: 180.0, max_s: 600.0, silence_s: 0.8, silence_db: -50.0 }
    }
}

/// Finished chunks go here. An error is remembered in `Chunker::last_error` and must not desync
/// the buffers.
pub type OnChunk = Box<dyn FnMut(Chunk) -> Result<(), String> + Send>;

pub struct Chunker {
    /// Samples that arrived after their chunk was already emitted.
    pub skew_dropped: u64,
    pub last_error: Option<String>,
    // TODO(chunker)
}

impl Chunker {
    pub fn new(_opts: ChunkerOptions, _on_chunk: OnChunk) -> Self {
        todo!()
    }
    pub fn feed(&mut self, _channel: Channel, _samples: &[f32], _pts_s: f64) {
        todo!()
    }
    /// The open chunk so far, as `on_chunk` would get it if it were cut now.
    pub fn snapshot(&self) -> Option<Chunk> {
        todo!()
    }
    pub fn flush(&mut self) {
        todo!()
    }
}
