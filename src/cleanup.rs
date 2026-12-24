//! Optional LLM pass that tidies a raw transcript before it is inserted.
//!
//! It turns dictation into text that reads as if it had been typed: fillers and false starts go,
//! spoken self-corrections are applied, and the wording is tidied, keeping the meaning. It never
//! translates, answers or adds content. Any failure, timeout or suspicious output falls back to
//! the raw transcript, so turning this on can only cost latency, never lose dictation.

use std::time::Duration;

use crate::openrouter::{Api, Usage};

pub const DEFAULT_CLEANUP_MODEL: &str = "openai/gpt-6-luna";
pub const DEFAULT_CLEANUP_REASONING: &str = "auto";
pub const DEFAULT_CLEANUP_ROUTING: &str = "auto";
pub const ROUTING: [&str; 4] = ["auto", "latency", "price", "balanced"];

/// The fixed rules. TODO(cleanup): the text from cleanup.py, unchanged.
pub const SYSTEM_PROMPT: &str = "";
/// A rule and short examples appended to SYSTEM_PROMPT. TODO(cleanup)
pub const DEFAULT_GUIDE: &str = "";

#[derive(Clone, Debug, PartialEq)]
pub struct CleanupRequest {
    pub model: String,
    pub keyterms: Vec<String>,
    pub instructions: Option<String>,
    pub guide: Option<String>,
    pub reasoning: String,
    pub routing: String,
    pub data_policy: String,
    /// Base seconds; longer texts get more (see `cleanup_deadline`).
    pub timeout: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CleanupResult {
    /// The cleaned text, or the raw text when there was a problem.
    pub text: String,
    /// A short reason why the raw text was kept.
    pub problem: Option<String>,
    pub usage: Usage,
    pub provider: Option<String>,
}

pub fn cleanup(_api: &Api, _text: &str, _req: &CleanupRequest) -> CleanupResult {
    todo!()
}

/// Time allowed for the whole cleanup, all retries included.
pub fn cleanup_deadline(_text: &str, _base: f64) -> Duration {
    todo!()
}

/// Shortest acceptable output, as a fraction of the input.
pub fn min_ratio(_text: &str) -> f64 {
    todo!()
}

/// OpenRouter provider preferences for a `cleanup_routing` value; None for "auto".
/// Err on an unknown routing.
pub fn routing_body(_routing: &str) -> Result<Option<Usage>, String> {
    todo!()
}

pub fn effective_reasoning(_model: &str, _reasoning: &str) -> String {
    todo!()
}

/// Escape the prompt's own tags in a transcript, so it can't close the <transcript> block early.
pub fn escape_tags(_text: &str) -> String {
    todo!()
}

pub fn unescape_tags(_text: &str) -> String {
    todo!()
}
