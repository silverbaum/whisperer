//! WAV, and shrinking a recording before upload: trim silence and compress it.
//!
//! Both steps are optional and can only help: if anything goes wrong, the original WAV is sent.
//! Formats are open and royalty-free: FLAC (lossless), and Opus or Vorbis in an Ogg container.

use std::fmt;

pub const FORMATS: [&str; 4] = ["wav", "flac", "opus", "vorbis"];

/// What the STT API calls each format (Opus and Vorbis travel in an Ogg container).
pub fn api_format(fmt: &str) -> &'static str {
    match fmt {
        "flac" => "flac",
        "opus" | "vorbis" => "ogg",
        _ => "wav",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    /// The input isn't a 16-bit mono WAV like the recorder writes (e.g. a file given to
    /// `whisperer transcribe`): it is sent as it is.
    NotARecording(String),
    Encode(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioError::NotARecording(e) | AudioError::Encode(e) => f.write_str(e),
        }
    }
}
impl std::error::Error for AudioError {}

/// (samples, sample rate) of a 16-bit mono PCM WAV; NotARecording for anything else.
pub fn decode_wav(_wav: &[u8]) -> Result<(Vec<i16>, u32), AudioError> {
    todo!()
}

pub fn encode_wav(_samples: &[i16], _sample_rate: u32) -> Vec<u8> {
    todo!()
}

/// Encode as wav / flac / opus / vorbis.
pub fn encode(_samples: &[i16], _sample_rate: u32, _fmt: &str) -> Result<Vec<u8>, AudioError> {
    todo!()
}

/// Mono samples in [-1, 1] from a FLAC file (stereo is averaged), with its sample rate.
pub fn decode_flac(_data: &[u8]) -> Result<(Vec<f32>, u32), AudioError> {
    todo!()
}

/// Floats in [-1, 1] as 16-bit samples, clipped, scaled the way libsndfile does it.
pub fn to_i16(_samples: &[f32]) -> Vec<i16> {
    todo!()
}

/// Cut silence before and after the speech and shorten long pauses. Returns the input unchanged
/// when no speech is found, so a quiet recording is never emptied.
pub fn trim_silence(_samples: &[i16], _sample_rate: u32) -> Vec<i16> {
    todo!()
}

pub struct Prepared {
    pub data: Vec<u8>,
    /// The API's name for the format.
    pub format: &'static str,
    /// Seconds of audio in it.
    pub seconds: f64,
}

/// Audio to upload from a recorded WAV. Callers fall back to the original on any error.
pub fn prepare(_wav: &[u8], _fmt: &str, _trim: bool) -> Result<Prepared, AudioError> {
    todo!()
}
