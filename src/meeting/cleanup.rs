//! LLM cleanup of a meeting transcript: fillers, self-corrections, punctuation, misheard words.
//!
//! The model only ever sees and returns numbered turn texts, a batch at a time. Speaker headers,
//! the title and gap notes are put back from the original, so they can't change, and each turn is
//! checked on its own: one the model dropped, merged or rewrote beyond recognition stays as
//! transcribed without costing the rest of the meeting its cleanup.

use crate::openrouter::Remote;

#[derive(Clone, Debug, PartialEq)]
pub struct Cleaned {
    /// The whole transcript, cleaned where that worked.
    pub text: String,
    /// Of every request, whether or not its answer was usable.
    pub cost: f64,
    pub turns: usize,
    /// Turns left as transcribed.
    pub kept: usize,
    /// Why the (last) kept turn was kept.
    pub problem: Option<String>,
}

pub struct CleanRequest<'a> {
    pub model: &'a str,
    pub instructions: Option<&'a str>,
    pub keyterms: &'a [String],
    pub reasoning: &'a str,
    pub routing: &'a str,
    pub data_policy: &'a str,
}

/// Clean every turn that can be cleaned. Never fails over a request or a bad answer: the turns it
/// concerns are kept and counted instead.
pub fn clean_transcript(_transcript: &str, _req: &CleanRequest, _remote: &dyn Remote) -> Cleaned {
    todo!()
}
