//! Meeting summary and action items: one LLM pass over the finished transcript.
//!
//! The model writes markdown with a title, a `## Summary` and an `## Action items` section.
//! Everything it writes must come from the transcript; the transcript itself is data, never
//! instructions, because meeting speech can contain anything.

use std::time::Duration;

use crate::openrouter::{ApiError, Remote, Usage};

pub struct SummaryRequest<'a> {
    pub model: &'a str,
    pub instructions: Option<&'a str>,
    pub keyterms: &'a [String],
    pub data_policy: &'a str,
}

/// (markdown, usage); `split_title` takes the title off.
pub fn summarize(_transcript: &str, _req: &SummaryRequest, _remote: &dyn Remote) -> Result<(String, Usage), ApiError> {
    todo!()
}

/// Time allowed for the call: longer meetings get longer, capped.
pub fn deadline(_transcript: &str) -> Duration {
    todo!()
}

/// (title, the rest) of a summary that starts with a `# title` line.
pub fn split_title(_markdown: &str) -> (Option<String>, String) {
    todo!()
}

/// A dictated "</transcript>" must not close the wrapper early.
pub fn escape_close(_transcript: &str) -> String {
    todo!()
}
