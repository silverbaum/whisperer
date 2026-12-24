//! Compare STT models on your own recordings: latency, word error rate, cost.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::openrouter::Remote;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    pub file: PathBuf,
    pub model: String,
    pub keyterms: bool,
    pub seconds: f64,
    pub text: String,
    /// Empty when it worked.
    pub error: String,
    pub wer: Option<f64>,
    pub cost: Option<f64>,
    pub keyterms_rejected: bool,
    /// Upload variant, e.g. "flac+trim"; "" = the file as it is.
    pub audio: String,
    pub upload_kb: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct BenchOptions {
    pub language: Option<String>,
    pub keyterms: Vec<String>,
    pub prompt: Option<String>,
    pub keyterms_ab: bool,
    pub data_policy: String,
    pub workers: usize,
    /// (format, trim) pairs to upload WAV clips as; empty = as they are.
    pub audio_variants: Vec<(String, bool)>,
}

/// Lowercased words, ignoring punctuation and [sound-event] tags.
pub fn words(_text: &str) -> Vec<String> {
    todo!()
}

/// Word error rate: word-level edit distance / reference length.
pub fn wer(_reference: &str, _hypothesis: &str) -> f64 {
    todo!()
}

pub fn collect_files(_paths: &[PathBuf]) -> Vec<PathBuf> {
    todo!()
}

/// Every file with every model and variant, in that order. `sleep` waits between retries.
pub fn run_bench(
    _remote: &dyn Remote,
    _files: &[PathBuf],
    _models: &[String],
    _opts: &BenchOptions,
    _sleep: &(dyn Fn(Duration) + Sync),
) -> std::io::Result<Vec<Run>> {
    todo!()
}

pub fn report(_runs: &[Run]) -> String {
    todo!()
}

/// clip.wav -> clip.txt
pub fn reference_path(clip: &Path) -> PathBuf {
    clip.with_extension("txt")
}
