//! Read-only queries over the meetings folder, for the CLI and the MCP server.
//!
//! Only reads meta.json-derived metadata and the markdown files; never writes, never touches
//! chunks/, the network or OpenRouter.

use chrono::NaiveDateTime;
use serde::Serialize;

use super::store::Meeting;
use crate::config::Paths;

/// A tool-level failure with a one-line message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryError(pub String);

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MeetingRow {
    pub id: String,
    pub title: Option<String>,
    pub started: String,
    pub ended: Option<String>,
    pub state: String,
    pub duration_s: f64,
    pub summary_status: Option<String>,
    pub updated: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Turn {
    /// mm:ss
    pub offset: String,
    pub offset_s: i64,
    /// None for a gap note.
    pub speaker: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TranscriptPage {
    pub id: String,
    pub title: Option<String>,
    pub started: String,
    pub turns: Vec<Turn>,
    pub truncated: bool,
    pub next_start_s: Option<i64>,
    pub total_turns: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Notes {
    pub id: String,
    pub title: Option<String>,
    pub started: String,
    pub state: String,
    pub summary_status: Option<String>,
    pub updated: Option<String>,
    pub summary: Option<String>,
    pub action_items: Vec<String>,
    pub transcript_available: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Snippet {
    /// transcript / summary / title
    pub source: String,
    pub offset: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Hit {
    pub id: String,
    pub title: Option<String>,
    pub started: String,
    pub score: f64,
    pub snippets: Vec<Snippet>,
}

/// recording / processing / done / incomplete
pub fn state(_m: &Meeting) -> &'static str {
    todo!()
}

/// The title, else the first line of the summary, else "".
pub fn display_name(_m: &Meeting) -> String {
    todo!()
}

/// Seconds; a crashed recording never saved its length, but its chunks tell.
pub fn length_s(_m: &Meeting) -> f64 {
    todo!()
}

/// What is unfinished about a meeting and the `whisperer meetings` action that fixes it.
pub fn attention(_m: &Meeting) -> Option<(String, Option<&'static str>)> {
    todo!()
}

pub fn started_since(_m: &Meeting, _cutoff: NaiveDateTime) -> bool {
    todo!()
}

/// Meetings newest first, filtered on the start day (YYYY-MM-DD); at most `limit` (<= 0: all).
pub fn meetings(
    _paths: &Paths,
    _date_from: Option<&str>,
    _date_to: Option<&str>,
    _limit: i64,
) -> Result<Vec<MeetingRow>, QueryError> {
    todo!()
}

/// Turns and gap notes of a transcript.md.
pub fn parse_transcript(_text: &str) -> Vec<Turn> {
    todo!()
}

/// The turns in a time range and/or by one speaker.
pub fn select(
    _turns: Vec<Turn>,
    _start_s: Option<f64>,
    _end_s: Option<f64>,
    _speaker: Option<&str>,
    _length: f64,
) -> Vec<Turn> {
    todo!()
}

/// Turns of transcript.md, optionally filtered, capped to ~20 kB of JSON.
pub fn transcript(
    _paths: &Paths,
    _spec: &str,
    _start_s: Option<f64>,
    _end_s: Option<f64>,
    _speaker: Option<&str>,
) -> Result<TranscriptPage, QueryError> {
    todo!()
}

/// Title, summary and action items from summary.md.
pub fn notes(_paths: &Paths, _spec: &str) -> Result<Notes, QueryError> {
    todo!()
}

#[derive(Clone, Debug, Default)]
pub struct SearchOptions<'a> {
    pub limit: i64,
    pub date_from: Option<&'a str>,
    pub date_to: Option<&'a str>,
    /// Limits it to the minute, where `date_from` takes whole days.
    pub since: Option<NaiveDateTime>,
}

/// Ranked fuzzy search over transcript.md and summary.md; every query token must match.
pub fn search(_paths: &Paths, _query: &str, _opts: &SearchOptions) -> Result<Vec<Hit>, QueryError> {
    todo!()
}
