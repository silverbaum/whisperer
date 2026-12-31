//! Read-only queries over the meetings folder, for the CLI and the MCP server.
//!
//! Only reads meta.json-derived metadata and the markdown files; never writes, never touches
//! chunks/, the network or OpenRouter.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use regex::Regex;
use serde::Serialize;

use super::store::{self, ChunkStatus, Meeting, StepStatus};
use crate::config::Paths;
use crate::util::plural;

/// A tool-level failure with a one-line message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryError(pub String);

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MeetingState {
    Recording,
    /// Recorded, and being transcribed, cleaned or summarized.
    Processing,
    Done,
    /// The recording ended without being finished, e.g. in a crash.
    Incomplete,
}

impl MeetingState {
    pub fn as_str(self) -> &'static str {
        match self {
            MeetingState::Recording => "recording",
            MeetingState::Processing => "processing",
            MeetingState::Done => "done",
            MeetingState::Incomplete => "incomplete",
        }
    }
}

/// The `whisperer meetings` action that fixes a meeting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixAction {
    Finalize,
    Summarize,
}

impl FixAction {
    pub fn as_str(self) -> &'static str {
        match self {
            FixAction::Finalize => "finalize",
            FixAction::Summarize => "summarize",
        }
    }
}

/// What is unfinished about a meeting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attention {
    pub note: String,
    /// None: nothing to do, or nothing yet.
    pub action: Option<FixAction>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MeetingRow {
    pub id: String,
    pub title: Option<String>,
    pub started: String,
    pub ended: Option<String>,
    pub state: MeetingState,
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
    pub state: MeetingState,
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

const MAX_JSON: usize = 20_000;
const NONE_RECORDED: &str = "None recorded.";
const WINDOW: usize = 100;

static TURN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\*\*([^*\n]+)\*\* \(([0-9]+):([0-9]{2})(?::([0-9]{2}))?\) (.*)$").expect("valid regex")
});
static GAP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\*\[(.+)\]\*$").expect("valid regex"));
static STAMP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]+):([0-9]{2})(?::([0-9]{2}))?").expect("valid regex"));
static CHECKBOX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[[ xX]\]\s*").expect("valid regex"));
static WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+").expect("valid regex"));
static MD_EMPH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*|__|`").expect("valid regex"));

// ---------------------------------------------------------------- metadata & status

/// Exact meeting id or a unique prefix. Numbers are never positional indices.
fn resolve_id_in<'a>(found: &'a [Meeting], spec: &str) -> Result<&'a Meeting, QueryError> {
    let spec = spec.trim();
    if let Some(m) = found.iter().find(|m| m.id == spec) {
        return Ok(m);
    }
    let matches: Vec<&Meeting> =
        if spec.is_empty() { vec![] } else { found.iter().filter(|m| m.id.starts_with(spec)).collect() };
    match matches.as_slice() {
        [only] => Ok(only),
        [_, ..] => {
            let ids = matches.iter().map(|m| m.id.as_str()).collect::<Vec<_>>().join(", ");
            Err(QueryError(format!("meeting id '{spec}' is ambiguous: {ids}")))
        }
        [] => Err(QueryError(format!("no meeting with id '{spec}'"))),
    }
}

fn state_with_busy(m: &Meeting, busy: bool) -> MeetingState {
    let ended = m.ended.as_deref().is_some_and(|s| !s.is_empty());
    match (busy, ended) {
        (true, false) => MeetingState::Recording,
        (true, true) => MeetingState::Processing,
        (false, true) => MeetingState::Done,
        (false, false) => MeetingState::Incomplete,
    }
}

pub fn state(m: &Meeting) -> MeetingState {
    state_with_busy(m, store::busy(m))
}

/// The title, else the first line of the summary, else "".
pub fn display_name(m: &Meeting) -> String {
    if let Some(title) = m.title.as_deref().filter(|t| !t.is_empty()) {
        return title.to_string();
    }
    let summary = read_or_empty(&m.summary_path());
    if let Some(line) = summary_content(&summary).lines().next() {
        return MD_EMPH_RE.replace_all(line, "").chars().take(60).collect();
    }
    String::new()
}

/// Seconds; a crashed recording never saved its length, but its chunks tell.
pub fn length_s(m: &Meeting) -> f64 {
    if m.duration_s != 0.0 {
        return m.duration_s;
    }
    m.chunks.iter().map(|c| c.offset_s + c.duration_s).reduce(f64::max).unwrap_or(0.0)
}

fn attention_with_busy(m: &Meeting, busy: bool) -> Option<Attention> {
    let some = |note: &str, action| Some(Attention { note: note.into(), action });
    match state_with_busy(m, busy) {
        now @ (MeetingState::Recording | MeetingState::Processing) => return some(now.as_str(), None),
        MeetingState::Incomplete => return some("unfinished", Some(FixAction::Finalize)),
        MeetingState::Done => {}
    }
    let missing = m.chunks.iter().filter(|c| c.status != ChunkStatus::Done).count();
    if missing > 0 {
        return some(&format!("{missing} part{} not transcribed", plural(missing)), Some(FixAction::Finalize));
    }
    match m.summary_state() {
        StepStatus::Failed(why) if why.starts_with("no speech") => some("no speech", None),
        StepStatus::Failed(_) => some("no summary", Some(FixAction::Summarize)),
        _ => None,
    }
}

/// What is unfinished about a meeting and how to fix it; None if nothing is.
pub fn attention(m: &Meeting) -> Option<Attention> {
    attention_with_busy(m, store::busy(m))
}

// ---------------------------------------------------------------- dates, times & files

fn updated_time(path: &Path) -> Option<(i64, i64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.mtime(), meta.mtime_nsec()))
}

fn format_utc_iso(sec: i64, nsec: i64) -> Option<String> {
    // Match Python's datetime.fromtimestamp(mtime, timezone.utc).isoformat():
    // microsecond precision, omit fractional part when zero, "+00:00" suffix.
    let us_rounded = (nsec as f64 / 1000.0).round_ties_even() as i64;
    let total_sec = sec.checked_add(us_rounded.div_euclid(1_000_000))?;
    let us = us_rounded.rem_euclid(1_000_000) as u32;
    let dt: DateTime<Utc> = DateTime::from_timestamp(total_sec, us * 1000)?;
    Some(if us == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        dt.format("%Y-%m-%dT%H:%M:%S.%6f+00:00").to_string()
    })
}

/// Newest modification time of transcript.md or summary.md (None if neither exists).
fn meeting_updated(m: &Meeting) -> Option<String> {
    let newest = [updated_time(&m.transcript_path()), updated_time(&m.summary_path())].into_iter().flatten().max()?;
    format_utc_iso(newest.0, newest.1)
}

fn parse_date(value: &str) -> Result<NaiveDate, QueryError> {
    let b = value.as_bytes();
    let strict = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
    if strict && let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Ok(date);
    }
    Err(QueryError(format!("bad date '{value}': use YYYY-MM-DD")))
}

fn parse_iso_datetime(s: &str) -> Option<NaiveDateTime> {
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(dt);
        }
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0)
}

fn started_date(m: &Meeting) -> Option<NaiveDate> {
    parse_iso_datetime(&m.started).map(|dt| dt.date())
}

pub fn started_since(m: &Meeting, cutoff: NaiveDateTime) -> bool {
    parse_iso_datetime(&m.started).is_some_and(|dt| dt >= cutoff)
}

fn read_lossy(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_or_empty(path: &Path) -> String {
    read_lossy(path).unwrap_or_default()
}

fn readable(path: &Path) -> bool {
    fs::File::open(path).and_then(|f| f.metadata()).is_ok_and(|m| !m.is_dir())
}

// ---------------------------------------------------------------- meetings

fn meetings_in(
    found: &[Meeting],
    is_busy: impl Fn(&Meeting) -> bool,
    date_from: Option<&str>,
    date_to: Option<&str>,
    limit: i64,
) -> Result<Vec<MeetingRow>, QueryError> {
    let start = date_from.filter(|s| !s.is_empty()).map(parse_date).transpose()?;
    let end = date_to.filter(|s| !s.is_empty()).map(parse_date).transpose()?;
    let mut rows = Vec::new();
    for m in found {
        if limit > 0 && rows.len() >= limit as usize {
            break;
        }
        if start.is_some() || end.is_some() {
            let Some(day) = started_date(m) else { continue };
            if start.is_some_and(|s| day < s) || end.is_some_and(|e| day > e) {
                continue;
            }
        }
        rows.push(MeetingRow {
            id: m.id.clone(),
            title: m.title.clone(),
            started: m.started.clone(),
            ended: m.ended.clone(),
            state: state_with_busy(m, is_busy(m)),
            duration_s: m.duration_s,
            summary_status: m.summary_status.clone(),
            updated: meeting_updated(m),
        });
    }
    Ok(rows)
}

/// Meetings newest first, filtered on the start day (YYYY-MM-DD); at most `limit` (<= 0: all).
pub fn meetings(
    paths: &Paths,
    date_from: Option<&str>,
    date_to: Option<&str>,
    limit: i64,
) -> Result<Vec<MeetingRow>, QueryError> {
    meetings_in(&store::list_meetings(paths), store::busy, date_from, date_to, limit)
}

// ---------------------------------------------------------------- transcripts

/// `MM:SS` is (a, b, None); `H:MM:SS` is (a, b, Some(c)).
fn seconds(a: &str, b: &str, c: Option<&str>) -> i64 {
    let a: i64 = a.parse().unwrap_or(0);
    let b: i64 = b.parse().unwrap_or(0);
    match c {
        Some(c) => {
            a.saturating_mul(3600).saturating_add(b.saturating_mul(60)).saturating_add(c.parse::<i64>().unwrap_or(0))
        }
        None => a.saturating_mul(60).saturating_add(b),
    }
}

fn offset_mmss(s: i64) -> String {
    format!("{:02}:{:02}", s / 60, s % 60)
}

/// Turns and gap notes of a transcript.md.
///
/// A non-blank line that is not a header, gap marker or the `# ` title continues the previous
/// speaker turn (joined with a space, as `render` joins segments); lines before the first turn are
/// ignored.
pub fn parse_transcript(text: &str) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() || line.starts_with("# ") {
            continue;
        }
        if let Some(c) = TURN_RE.captures(line) {
            let s = seconds(&c[2], &c[3], c.get(4).map(|m| m.as_str()));
            turns.push(Turn {
                offset: offset_mmss(s),
                offset_s: s,
                speaker: Some(c[1].to_string()),
                text: c[5].to_string(),
            });
            continue;
        }
        if let Some(c) = GAP_RE.captures(line) {
            let inner = &c[1];
            let fallback = turns.last().map_or(0, |t| t.offset_s);
            let s =
                STAMP_RE.captures(inner).map_or(fallback, |st| seconds(&st[1], &st[2], st.get(3).map(|m| m.as_str())));
            turns.push(Turn { offset: offset_mmss(s), offset_s: s, speaker: None, text: inner.to_string() });
            continue;
        }
        if let Some(last) = turns.last_mut()
            && last.speaker.is_some()
        {
            last.text = format!("{} {}", last.text, line.trim()).trim().to_string();
        }
    }
    turns
}

/// The turns in a time range and/or by one speaker.
///
/// A turn only has a start time, so the one being spoken at `start_s` is included (unless the next
/// begins right there).
pub fn select(
    mut turns: Vec<Turn>,
    start_s: Option<f64>,
    end_s: Option<f64>,
    speaker: Option<&str>,
    length: f64,
) -> Vec<Turn> {
    if let Some(start) = start_s {
        let mut before = Vec::new();
        let mut later = Vec::new();
        for t in turns {
            if (t.offset_s as f64) >= start {
                later.push(t);
            } else {
                before.push(t);
            }
        }
        let still_speaking = later.first().map_or(start < length, |first| (first.offset_s as f64) > start);
        if let Some(prev) = before.pop()
            && prev.speaker.is_some()
            && still_speaking
        {
            later.insert(0, prev);
        }
        turns = later;
    }
    if let Some(end) = end_s {
        turns.retain(|t| (t.offset_s as f64) <= end);
    }
    if let Some(speaker) = speaker {
        let want = speaker.to_lowercase();
        turns.retain(|t| t.speaker.as_deref().is_some_and(|s| s.to_lowercase() == want));
    }
    turns
}

fn transcript_of(
    m: &Meeting,
    text: &str,
    start_s: Option<f64>,
    end_s: Option<f64>,
    speaker: Option<&str>,
) -> TranscriptPage {
    let mut turns = parse_transcript(text);
    // Pages are cut by time, so turns that start out of order would be repeated or left out.
    turns.sort_by_key(|t| t.offset_s);
    let turns = select(turns, start_s, end_s, speaker, length_s(m));
    let total_turns = turns.len();
    let mut kept: Vec<Turn> = Vec::new();
    let mut next_start: Option<i64> = None;
    for (i, t) in turns.iter().enumerate() {
        kept.push(t.clone());
        let json_len = serde_json::to_string(&kept).map_or(0, |s| s.chars().count());
        if json_len <= MAX_JSON {
            continue;
        }
        // The next page starts at a second, so all turns of one second must be on the same page.
        let first = kept[0].offset_s;
        if first < t.offset_s {
            kept.retain(|k| k.offset_s < t.offset_s);
            next_start = Some(t.offset_s);
        } else {
            // One huge monologue or a burst within a second: keep it whole so paging moves on.
            let rest = &turns[i + 1..];
            let same = rest.iter().take_while(|r| r.offset_s == first).count();
            kept.extend_from_slice(&rest[..same]);
            next_start = rest.get(same).map(|next| next.offset_s);
        }
        break;
    }
    TranscriptPage {
        id: m.id.clone(),
        title: m.title.clone(),
        started: m.started.clone(),
        turns: kept,
        truncated: next_start.is_some(),
        next_start_s: next_start,
        total_turns,
    }
}

fn transcript_in(
    found: &[Meeting],
    is_busy: impl Fn(&Meeting) -> bool,
    spec: &str,
    start_s: Option<f64>,
    end_s: Option<f64>,
    speaker: Option<&str>,
) -> Result<TranscriptPage, QueryError> {
    let m = resolve_id_in(found, spec)?;
    let text = read_lossy(&m.transcript_path()).map_err(|_| {
        let status = m.summary_status.as_deref().unwrap_or("None");
        QueryError(format!(
            "meeting {} has no transcript (state: {}, summary_status: {status})",
            m.id,
            state_with_busy(m, is_busy(m)).as_str(),
        ))
    })?;
    Ok(transcript_of(m, &text, start_s, end_s, speaker))
}

/// Turns of transcript.md, optionally filtered, capped to ~20 kB of JSON.
pub fn transcript(
    paths: &Paths,
    spec: &str,
    start_s: Option<f64>,
    end_s: Option<f64>,
    speaker: Option<&str>,
) -> Result<TranscriptPage, QueryError> {
    transcript_in(&store::list_meetings(paths), store::busy, spec, start_s, end_s, speaker)
}

// ---------------------------------------------------------------- notes

/// Split markdown on `## ` headings: {lowercased heading: body up to the next one}.
fn sections(text: &str) -> HashMap<String, String> {
    let mut out: HashMap<String, Vec<&str>> = HashMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            let key = heading.trim().to_lowercase();
            out.entry(key.clone()).or_default();
            current = Some(key);
        } else if let Some(key) = &current
            && let Some(lines) = out.get_mut(key)
        {
            lines.push(line);
        }
    }
    out.into_iter().map(|(k, v)| (k, v.join("\n").trim().to_string())).collect()
}

fn bullets(body: &str) -> Vec<String> {
    let mut items = Vec::new();
    for line in body.lines() {
        if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            let item = CHECKBOX_RE.replace(rest.trim(), "");
            if !item.is_empty() && item != NONE_RECORDED {
                items.push(item.into_owned());
            }
        }
    }
    items
}

fn notes_of(m: &Meeting, busy: bool) -> Notes {
    let mut base = Notes {
        id: m.id.clone(),
        title: m.title.clone(),
        started: m.started.clone(),
        state: state_with_busy(m, busy),
        summary_status: m.summary_status.clone(),
        updated: meeting_updated(m),
        summary: None,
        action_items: vec![],
        transcript_available: readable(&m.transcript_path()),
    };
    if m.summary_state() != StepStatus::Ok {
        return base;
    }
    let Ok(text) = read_lossy(&m.summary_path()) else {
        return base;
    };
    let secs = sections(&text);
    base.summary = Some(secs.get("summary").cloned().unwrap_or_default());
    base.action_items = bullets(secs.get("action items").map_or("", String::as_str));
    base
}

fn notes_in(found: &[Meeting], is_busy: impl Fn(&Meeting) -> bool, spec: &str) -> Result<Notes, QueryError> {
    let m = resolve_id_in(found, spec)?;
    Ok(notes_of(m, is_busy(m)))
}

/// Title, summary and action items from summary.md.
pub fn notes(paths: &Paths, spec: &str) -> Result<Notes, QueryError> {
    notes_in(&store::list_meetings(paths), store::busy, spec)
}

// ---------------------------------------------------------------- search

#[derive(Clone, Debug)]
pub struct SearchOptions<'a> {
    pub limit: i64,
    pub date_from: Option<&'a str>,
    pub date_to: Option<&'a str>,
    /// Limits it to the minute, where `date_from` takes whole days.
    pub since: Option<NaiveDateTime>,
}

impl Default for SearchOptions<'_> {
    fn default() -> Self {
        Self { limit: 10, date_from: None, date_to: None, since: None }
    }
}

fn tokens(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    WORD_RE.find_iter(&lower).map(|m| m.as_str().to_string()).collect()
}

fn edit_distance_le1(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len() == b.len() {
        return a.iter().zip(&b).filter(|(x, y)| x != y).count() <= 1;
    }
    if a.len().abs_diff(b.len()) != 1 {
        return false;
    }
    let (short, long) = if a.len() < b.len() { (&a, &b) } else { (&b, &a) };
    let first_diff = short.iter().zip(long.iter()).position(|(x, y)| x != y).unwrap_or(short.len());
    short[first_diff..] == long[first_diff + 1..]
}

/// The word without what Finnish consonant gradation changes: hinta/hinnan -> hina/hinan,
/// kauppa/kaupan -> kaupa/kaupan, katu/kadun -> katu/katun.
fn skeleton(word: &str) -> Vec<char> {
    let chars: Vec<char> = word.chars().collect();
    // Collapse non-overlapping adjacent identical pairs, matching Python's `re.sub(r"(.)\1", r"\1", word)`.
    let mut deduped = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        deduped.push(chars[i]);
        if i + 1 < chars.len() && chars[i] == chars[i + 1] {
            i += 2;
        } else {
            i += 1;
        }
    }
    // Drop [tkpg] between [nlrm] and [aeiouyäö], then fold 'd' -> 't'.
    let mut out = Vec::with_capacity(deduped.len());
    for i in 0..deduped.len() {
        let c = deduped[i];
        let drop = i > 0
            && i + 1 < deduped.len()
            && matches!(deduped[i - 1], 'n' | 'l' | 'r' | 'm')
            && matches!(c, 't' | 'k' | 'p' | 'g')
            && matches!(deduped[i + 1], 'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'ä' | 'ö');
        if !drop {
            out.push(if c == 'd' { 't' } else { c });
        }
    }
    out
}

/// Whether two words look like forms of one: a long common beginning, and only an ending's worth
/// of difference (budjetti/budjetin, sopimus/sopimuksen, price/pricing). Without a dictionary, so
/// related words match too; such hits count half.
fn inflected(a: &str, b: &str) -> bool {
    if a.chars().count().min(b.chars().count()) < 4 {
        return false;
    }
    let (sa, sb) = (skeleton(a), skeleton(b));
    let (short, long) = if sa.len() <= sb.len() { (&sa, &sb) } else { (&sb, &sa) };
    let same = short.iter().zip(long.iter()).position(|(x, y)| x != y).unwrap_or(short.len());
    (same as f64) >= (4.0_f64).max(0.7 * short.len() as f64) && short.len() - same <= 2 && long.len() - same <= 6
}

/// 1 for the word itself, a longer word starting with it or a one-letter typo, 0.5 for another
/// form of it, else 0.
fn token_match(q: &str, d: &str) -> f64 {
    let q_len = q.chars().count();
    if q == d || (q_len >= 4 && d.starts_with(q)) || (q_len >= 5 && edit_distance_le1(q, d)) {
        return 1.0;
    }
    if inflected(q, d) { 0.5 } else { 0.0 }
}

fn any_match(qs: &[String], d: &str) -> bool {
    qs.iter().any(|q| token_match(q, d) > 0.0)
}

/// Speaker turns only: no title, headers or gap notes.
fn content_turns(text: &str) -> Vec<Turn> {
    parse_transcript(text).into_iter().filter(|t| t.speaker.is_some()).collect()
}

/// summary.md without `#` headings, bullet or checkbox markers.
fn summary_content(text: &str) -> String {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        let trimmed = line.trim();
        let cleaned = if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            CHECKBOX_RE.replace(rest.trim(), "").into_owned()
        } else {
            trimmed.to_string()
        };
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    out.join("\n")
}

/// Up to ±WINDOW characters around the first matching word, cut at word boundaries.
fn window(text: &str, qs: &[String]) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for m in WORD_RE.find_iter(&collapsed) {
        if !any_match(qs, &m.as_str().to_lowercase()) {
            continue;
        }
        let start_ch = collapsed[..m.start()].chars().count();
        let end_ch = start_ch + m.as_str().chars().count();
        let chars: Vec<char> = collapsed.chars().collect();
        let mut lo = start_ch.saturating_sub(WINDOW);
        let mut hi = (end_ch + WINDOW).min(chars.len());
        if lo > 0 && chars[lo - 1] != ' ' {
            lo = chars[lo..start_ch].iter().position(|&c| c == ' ').map_or(start_ch, |p| lo + p + 1);
        }
        if hi < chars.len() && chars[hi] != ' ' {
            hi = chars[end_ch..hi].iter().rposition(|&c| c == ' ').map_or(end_ch, |p| end_ch + p);
        }
        let slice: String = chars[lo..hi].iter().collect();
        return Some(slice.trim().to_string());
    }
    None
}

fn transcript_snippets(turns: &[Turn], qs: &[String], limit: usize) -> Vec<Snippet> {
    let mut snippets = Vec::new();
    for t in turns {
        if let Some(w) = window(&t.text, qs) {
            snippets.push(Snippet { source: "transcript".into(), offset: Some(t.offset.clone()), text: w });
            if snippets.len() >= limit {
                break;
            }
        }
    }
    snippets
}

fn summary_snippet(text: &str, qs: &[String]) -> Option<Snippet> {
    for m in WORD_RE.find_iter(text) {
        if any_match(qs, &m.as_str().to_lowercase()) {
            let pos = text[..m.start()].chars().count();
            let chars: Vec<char> = text.chars().collect();
            let slice =
                if pos < 80 { &chars[..chars.len().min(160)] } else { &chars[pos - 80..(pos + 80).min(chars.len())] };
            let chunk: String = slice.iter().collect();
            let text = chunk.split_whitespace().collect::<Vec<_>>().join(" ");
            return Some(Snippet { source: "summary".into(), offset: None, text });
        }
    }
    None
}

fn search_in(found: &[Meeting], query: &str, opts: &SearchOptions) -> Result<Vec<Hit>, QueryError> {
    let mut seen = HashSet::new();
    let qs: Vec<String> = tokens(query).into_iter().filter(|t| seen.insert(t.clone())).collect();
    if qs.is_empty() {
        return Err(QueryError("empty query".into()));
    }
    let start = opts.date_from.filter(|s| !s.is_empty()).map(parse_date).transpose()?;
    let end = opts.date_to.filter(|s| !s.is_empty()).map(parse_date).transpose()?;
    let mut hits = Vec::new();
    for m in found {
        if start.is_some() || end.is_some() {
            let Some(day) = started_date(m) else { continue };
            if start.is_some_and(|s| day < s) || end.is_some_and(|e| day > e) {
                continue;
            }
        }
        if let Some(cutoff) = opts.since
            && !started_since(m, cutoff)
        {
            continue;
        }
        let turns = content_turns(&read_or_empty(&m.transcript_path()));
        let summary_text = summary_content(&read_or_empty(&m.summary_path()));
        // (token, weight): summary and title words count double.
        let mut doc: Vec<(String, f64)> = Vec::new();
        for t in &turns {
            for tok in tokens(&t.text) {
                doc.push((tok, 1.0));
            }
        }
        for tok in tokens(&summary_text) {
            doc.push((tok, 2.0));
        }
        if let Some(title) = &m.title {
            for tok in tokens(title) {
                doc.push((tok, 2.0));
            }
        }
        if !qs.iter().all(|q| doc.iter().any(|(d, _)| token_match(q, d) > 0.0)) {
            continue;
        }
        let weighted: f64 =
            doc.iter().map(|(d, w)| w * qs.iter().map(|q| token_match(q, d)).fold(0.0_f64, f64::max)).sum();
        let denom = (doc.len().max(10) as f64).log10().max(1.0);
        let score = ((weighted / denom) * 100.0).round_ties_even() / 100.0;
        let mut snippets = transcript_snippets(&turns, &qs, 3);
        if snippets.len() < 3
            && let Some(s) = summary_snippet(&summary_text, &qs)
        {
            snippets.push(s);
        }
        if snippets.is_empty()
            && let Some(title) = m.title.as_deref().filter(|t| !t.is_empty())
        {
            snippets.push(Snippet { source: "title".into(), offset: None, text: title.to_string() });
        }
        hits.push(Hit { id: m.id.clone(), title: m.title.clone(), started: m.started.clone(), score, snippets });
    }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| b.started.cmp(&a.started)));
    hits.truncate(opts.limit.max(0) as usize);
    Ok(hits)
}

/// Ranked fuzzy search over transcript.md and summary.md; every query token must match.
pub fn search(paths: &Paths, query: &str, opts: &SearchOptions) -> Result<Vec<Hit>, QueryError> {
    search_in(&store::list_meetings(paths), query, opts)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::*;
    use crate::config::Config;
    use crate::meeting::store::ChunkMeta;

    fn d1() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 21).unwrap().and_hms_opt(10, 0, 0).unwrap()
    }
    fn d2() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 22).unwrap().and_hms_opt(9, 0, 0).unwrap()
    }

    /// Build a Meeting under `dir` directly (without calling unimplemented `store::create`).
    fn make_meeting(
        dir: &Path,
        started: NaiveDateTime,
        id_suffix: &str,
        title: Option<&str>,
        summary: Option<&str>,
        transcript: Option<&str>,
        ended: bool,
    ) -> Meeting {
        let id = format!("{}{id_suffix}", started.format("%Y%m%d-%H%M%S"));
        let folder = dir.join(&id);
        fs::create_dir_all(&folder).unwrap();
        let m = Meeting {
            id,
            path: folder,
            title: title.map(String::from),
            started: started.format("%Y-%m-%dT%H:%M:%S").to_string(),
            ended: ended.then(|| (started + chrono::Duration::minutes(5)).format("%Y-%m-%dT%H:%M:%S").to_string()),
            duration_s: 0.0,
            model: "m".into(),
            summary_model: "s".into(),
            chunks: vec![],
            cost_stt: 0.0,
            cost_summary: 0.0,
            summary_status: None,
            speakers: vec![],
            cleanup_status: None,
            cost_cleanup: 0.0,
            cleanup_model: None,
            you: None,
            names: BTreeMap::new(),
        };
        if let Some(s) = summary {
            fs::write(m.summary_path(), s).unwrap();
        }
        if let Some(t) = transcript {
            fs::write(m.transcript_path(), t).unwrap();
        }
        m
    }

    fn set_mtime(path: &Path, sec: i64, usec: i64) {
        let c = CString::new(path.as_os_str().as_bytes()).unwrap();
        let times = [
            libc::timeval { tv_sec: sec, tv_usec: usec as libc::suseconds_t },
            libc::timeval { tv_sec: sec, tv_usec: usec as libc::suseconds_t },
        ];
        assert_eq!(unsafe { libc::utimes(c.as_ptr(), times.as_ptr()) }, 0);
    }

    const TRANSCRIPT: &str = "\
# Meeting transcript

**Speaker 1** (00:07) Montako kananmunaa?
**Speaker 12** (00:09) Kaksi (00:09) on luku.
*[01:00–01:30 not transcribed — run `whisperer meetings finalize 1`]*
**Speaker 2** (1:02:03) Myöhäinen kommentti.
";

    const REAL: &str = "\
# Meeting transcript

**Speaker 1** (00:05) Etsitään ilmainen parkkipaikka keskustasta.
Toinen kappale samasta puheenvuorosta.

*[10:00–20:00 not transcribed — run `whisperer meetings finalize N`]*

**Speaker 2** (20:03) Kananmunia kauppaan.
";

    const REAL_SUMMARY: &str = "\
## Summary
Parkkipaikka ja ostokset.

## Action items
- [ ] Osta kananmunia — Speaker 2 (20:03)
";

    const SUMMARY: &str = "\
## Summary
First line.
Second line.

## Action items
- [ ] Book the parking — Speaker 1 (00:12)
- [x] Email the team
";

    fn needs(note: &str, action: Option<FixAction>) -> Option<Attention> {
        Some(Attention { note: note.into(), action })
    }

    #[test]
    fn states_are_serialized_as_they_are_shown() {
        use MeetingState::{Done, Incomplete, Processing, Recording};
        for state in [Recording, Processing, Done, Incomplete] {
            assert_eq!(serde_json::to_value(state).unwrap(), state.as_str());
        }
    }

    #[test]
    fn meetings_fields_filters_and_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let a = make_meeting(
            tmp.path(),
            d1(),
            "",
            Some("Parking"),
            Some("## Summary\nx\n"),
            Some("**Speaker 1** (00:01) etsitään ilmainen parkkipaikka\n"),
            true,
        );
        let b = make_meeting(tmp.path(), d2(), "", Some("Lunch"), None, None, true);
        let list = [b.clone(), a.clone()];

        let rows = meetings_in(&list, |_| false, None, None, 20).unwrap();
        assert_eq!(rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec![b.id.as_str(), a.id.as_str()]);
        assert_eq!(rows[0].state, MeetingState::Done);
        assert!(rows[0].updated.is_none());
        assert!(rows[1].updated.is_some());

        let from = meetings_in(&list, |_| false, Some("2026-12-22"), None, 20).unwrap();
        assert_eq!(from.iter().map(|r| r.title.as_deref()).collect::<Vec<_>>(), vec![Some("Lunch")]);
        let to = meetings_in(&list, |_| false, None, Some("2026-12-21"), 20).unwrap();
        assert_eq!(to.iter().map(|r| r.title.as_deref()).collect::<Vec<_>>(), vec![Some("Parking")]);
        assert_eq!(meetings_in(&list, |_| false, None, None, 1).unwrap().len(), 1);
        assert_eq!(meetings_in(&list, |_| false, None, None, 0).unwrap().len(), 2);
        assert_eq!(meetings_in(&list, |_| false, None, None, -1).unwrap().len(), 2);
        assert_eq!(meetings_in(&list, |_| false, Some(""), Some(""), 20).unwrap().len(), 2);
        assert!(meetings_in(&list, |_| false, Some("21.12.2026"), None, 20).is_err());
        assert!(meetings_in(&list, |_| false, Some("2026-1-5"), None, 20).is_err());
    }

    #[test]
    fn updated_is_newest_of_transcript_and_summary() {
        let tmp = tempfile::tempdir().unwrap();
        let m = make_meeting(tmp.path(), d1(), "", Some("One"), None, Some("**Speaker 1** (00:01) hi\n"), true);
        set_mtime(&m.transcript_path(), 1000, 0);
        assert_eq!(meeting_updated(&m).as_deref(), Some("1970-01-01T00:16:40+00:00"));

        fs::write(m.summary_path(), "## Summary\nx\n").unwrap();
        set_mtime(&m.summary_path(), 2000, 500_000);
        assert_eq!(meeting_updated(&m).as_deref(), Some("1970-01-01T00:33:20.500000+00:00"));
        assert_eq!(notes_of(&m, false).updated.as_deref(), Some("1970-01-01T00:33:20.500000+00:00"));

        set_mtime(&m.transcript_path(), 3000, 0);
        assert_eq!(meeting_updated(&m).as_deref(), Some("1970-01-01T00:50:00+00:00"));

        let empty = make_meeting(tmp.path(), d2(), "", Some("Empty"), None, None, true);
        assert!(meeting_updated(&empty).is_none());
    }

    #[test]
    fn states_and_resolve_id() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = make_meeting(tmp.path(), d2(), "", Some("Live"), None, None, false);
        let crashed = make_meeting(tmp.path(), d1(), "", Some("Crash"), None, None, false);
        let busy_done = make_meeting(
            tmp.path(),
            NaiveDate::from_ymd_opt(2026, 12, 20).unwrap().and_hms_opt(9, 0, 0).unwrap(),
            "",
            Some("Summing up"),
            None,
            None,
            true,
        );
        let done = make_meeting(
            tmp.path(),
            NaiveDate::from_ymd_opt(2026, 12, 20).unwrap().and_hms_opt(8, 0, 0).unwrap(),
            "",
            Some("Done"),
            None,
            None,
            true,
        );
        assert_eq!(state_with_busy(&rec, true), MeetingState::Recording);
        assert_eq!(state_with_busy(&crashed, false), MeetingState::Incomplete);
        assert_eq!(state_with_busy(&busy_done, true), MeetingState::Processing);
        assert_eq!(state_with_busy(&done, false), MeetingState::Done);

        let list = [rec.clone(), crashed.clone()];
        assert_eq!(resolve_id_in(&list, &crashed.id).unwrap().id, crashed.id);
        assert_eq!(resolve_id_in(&list, &crashed.id[..8]).unwrap().id, crashed.id);
        assert!(resolve_id_in(&list, "1").is_err());
        assert!(resolve_id_in(&list, "nope").is_err());
        assert!(resolve_id_in(&list, "  ").is_err());
        let ambig = resolve_id_in(&list, "2026").unwrap_err();
        assert!(ambig.0.contains("ambiguous"), "{}", ambig.0);

        // Exact match beats prefix when `-2` sibling exists.
        let dup = make_meeting(tmp.path(), d1(), "-2", Some("Dup"), None, None, true);
        let pair = [dup, crashed.clone()];
        assert_eq!(resolve_id_in(&pair, &crashed.id).unwrap().id, crashed.id);
    }

    #[test]
    fn parse_transcript_turns_gaps_hours_and_continuations() {
        let turns = parse_transcript(TRANSCRIPT);
        assert_eq!(turns.len(), 4);
        assert_eq!(
            turns[0],
            Turn {
                offset: "00:07".into(),
                offset_s: 7,
                speaker: Some("Speaker 1".into()),
                text: "Montako kananmunaa?".into()
            }
        );
        assert_eq!(turns[1].speaker.as_deref(), Some("Speaker 12"));
        assert_eq!(turns[1].text, "Kaksi (00:09) on luku.");
        assert_eq!(turns[2].speaker, None);
        assert_eq!(turns[2].offset_s, 60);
        assert!(turns[2].text.contains("not transcribed"));
        assert_eq!(
            turns[3],
            Turn {
                offset: "62:03".into(),
                offset_s: 3723,
                speaker: Some("Speaker 2".into()),
                text: "Myöhäinen kommentti.".into()
            }
        );

        let real = parse_transcript(REAL);
        assert_eq!(real[0].text, "Etsitään ilmainen parkkipaikka keskustasta. Toinen kappale samasta puheenvuorosta.");
        assert_eq!(
            real.iter().map(|t| t.speaker.as_deref()).collect::<Vec<_>>(),
            vec![Some("Speaker 1"), None, Some("Speaker 2")]
        );

        // Lines before the first turn and lines following a gap note are ignored.
        let edge = "orphan line\n*[00:10 gap]*\nignored after gap\n**Speaker 1** (00:20) \ncontinued\n";
        let parsed = parse_transcript(edge);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].speaker, None);
        assert_eq!(parsed[0].text, "00:10 gap");
        assert_eq!(parsed[1].text, "continued");
    }

    #[test]
    fn select_filters_time_in_progress_and_speaker() {
        let turns = parse_transcript(TRANSCRIPT);
        let ranged = select(turns.clone(), Some(9.0), Some(60.0), None, 0.0);
        assert_eq!(ranged.iter().map(|t| t.offset_s).collect::<Vec<_>>(), vec![9, 60]);
        let sp = select(turns, None, None, Some("speaker 12"), 0.0);
        assert_eq!(sp.iter().map(|t| t.speaker.as_deref()).collect::<Vec<_>>(), vec![Some("Speaker 12")]);

        let two = parse_transcript("**Speaker 1** (00:00) a long story\n**Speaker 2** (20:00) ok\n");
        let at = |s, speaker| {
            select(two.clone(), Some(s), None, speaker, 1500.0).into_iter().map(|t| t.offset).collect::<Vec<_>>()
        };
        assert_eq!(at(600.0, None), vec!["00:00", "20:00"]);
        assert_eq!(at(1200.0, None), vec!["20:00"]);
        assert_eq!(at(1300.0, None), vec!["20:00"]);
        assert!(at(1600.0, None).is_empty());
        assert_eq!(at(600.0, Some("Speaker 2")), vec!["20:00"]);

        // A gap note before start_s is not pulled in as an in-progress turn.
        let with_gap = parse_transcript("*[00:00–05:00 gap]*\n**Speaker 2** (10:00) ok\n");
        let after_gap = select(with_gap, Some(60.0), None, None, 900.0);
        assert_eq!(after_gap.len(), 1);
        assert_eq!(after_gap[0].offset, "10:00");
    }

    #[test]
    fn transcript_truncation_paging_huge_turn_and_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let lines: String =
            (0..400).map(|i| format!("**Speaker 1** ({:02}:{:02}) {}\n", i / 60, i % 60, "x".repeat(90))).collect();
        let m = make_meeting(tmp.path(), d1(), "", Some("Long"), None, Some(&lines), true);
        let first = transcript_of(&m, &lines, None, None, None);
        assert!(first.truncated);
        assert_eq!(first.total_turns, 400);
        assert!(!first.turns.is_empty() && first.turns.len() < 400);
        assert_eq!(first.next_start_s, Some(first.turns.last().unwrap().offset_s + 1));
        let mut seen = first.turns.len();
        let mut page = first;
        while page.truncated {
            page = transcript_of(&m, &lines, page.next_start_s.map(|s| s as f64), None, None);
            assert!(!page.turns.is_empty());
            seen += page.turns.len();
        }
        assert_eq!(seen, 400);

        // One huge monologue still makes forward progress.
        let mono = format!(
            "# Meeting transcript\n\n**Speaker 1** (00:00) {}\n**Speaker 2** (21:00) loppu\n",
            "sana ".repeat(6000)
        );
        let p1 = transcript_of(&m, &mono, None, None, None);
        assert_eq!(p1.turns.len(), 1);
        assert!(p1.truncated);
        assert_eq!(p1.next_start_s, Some(1260));
        let p2 = transcript_of(&m, &mono, Some(1260.0), None, None);
        assert_eq!(p2.turns.len(), 1);
        assert_eq!(p2.turns[0].text, "loppu");
        assert!(!p2.truncated);

        // Single huge turn at the end of the meeting is not marked truncated.
        let only_mono = format!("**Speaker 1** (00:00) {}\n", "sana ".repeat(6000));
        let only_page = transcript_of(&m, &only_mono, None, None, None);
        assert_eq!(only_page.turns.len(), 1);
        assert!(!only_page.truncated);
        assert_eq!(only_page.next_start_s, None);

        // Missing transcript reports state and summary_status.
        let empty = make_meeting(tmp.path(), d2(), "", Some("No transcript"), None, None, true);
        let err = transcript_in(&[empty], |_| false, &d2().format("%Y%m%d-%H%M%S").to_string(), None, None, None)
            .unwrap_err();
        assert!(err.0.contains("no transcript"));
        assert!(err.0.contains("state: done, summary_status: None"), "{}", err.0);
    }

    #[test]
    fn paging_ends_and_shows_every_turn_once_when_many_share_a_second() {
        let tmp = tempfile::tempdir().unwrap();
        let m = make_meeting(tmp.path(), d1(), "", Some("Burst"), None, None, true);
        let turn = |s: i64, i: usize| format!("**Speaker 1** ({:02}:{:02}) {i} {}\n", s / 60, s % 60, "x".repeat(90));
        let text = |seconds: &[i64]| -> String { seconds.iter().enumerate().map(|(i, &s)| turn(s, i)).collect() };
        let burst = |s| vec![s; 300]; // about 40 kB of JSON
        let cases: [(Vec<i64>, usize); 5] = [
            (burst(5), 1),
            ([burst(5), vec![6, 7]].concat(), 2),
            ([vec![1, 2], burst(5)].concat(), 2),
            ([vec![1, 2], burst(5), vec![9]].concat(), 3),
            ([vec![1, 4], burst(5), vec![3, 9], burst(8)].concat(), 4), // out of order
        ];
        for (seconds, pages) in cases {
            let text = text(&seconds);
            let mut seen: Vec<String> = vec![];
            let mut start = None;
            let mut count = 0;
            loop {
                let page = transcript_of(&m, &text, start, None, None);
                count += 1;
                assert!(count <= pages, "paging goes on: {start:?}");
                seen.extend(page.turns.into_iter().map(|t| t.text));
                let Some(next) = page.next_start_s else { break };
                assert!(start.is_none_or(|s| next as f64 > s));
                start = Some(next as f64);
            }
            assert_eq!(count, pages);
            let mut numbers: Vec<usize> = seen.iter().map(|t| t.split(' ').next().unwrap().parse().unwrap()).collect();
            numbers.sort_unstable();
            assert_eq!(numbers, (0..seconds.len()).collect::<Vec<_>>());
        }
    }

    #[test]
    fn notes_sections_bullets_statuses_and_invalid_utf8() {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = make_meeting(tmp.path(), d1(), "", Some("T"), Some(SUMMARY), None, true);
        m.summary_status = Some("ok".into());
        let out = notes_of(&m, false);
        assert_eq!(out.summary.as_deref(), Some("First line.\nSecond line."));
        assert_eq!(out.action_items, vec!["Book the parking — Speaker 1 (00:12)", "Email the team"]);
        assert!(out.updated.is_some());
        assert_eq!(out.state, MeetingState::Done);
        assert!(!out.transcript_available);

        // "None recorded." filtered out.
        fs::write(m.summary_path(), "## Summary\nHi.\n\n## Action items\n- None recorded.\n").unwrap();
        assert!(notes_of(&m, false).action_items.is_empty());

        // Non-ok summary status hides summary & action items, still reports transcript_available.
        fs::write(m.transcript_path(), "**Speaker 1** (00:01) Hei.\n").unwrap();
        m.summary_status = Some("failed: timeout".into());
        let out = notes_of(&m, false);
        assert!(out.summary.is_none());
        assert!(out.action_items.is_empty());
        assert_eq!(out.summary_status.as_deref(), Some("failed: timeout"));
        assert!(out.transcript_available);

        // Missing file, directory-as-transcript, repeated headings, missing Summary section, and invalid UTF-8.
        let mut m2 = make_meeting(tmp.path(), d2(), "", Some("BadUTF8"), None, None, true);
        m2.summary_status = Some("ok".into());
        assert!(notes_of(&m2, false).summary.is_none());
        fs::create_dir(m2.transcript_path()).unwrap();
        assert!(!notes_of(&m2, false).transcript_available);
        fs::write(m2.summary_path(), "## Action items\n* [X] First\n## Action items\n- Second\n").unwrap();
        let merged = notes_of(&m2, false);
        assert_eq!(merged.summary.as_deref(), Some(""));
        assert_eq!(merged.action_items, vec!["First", "Second"]);
        fs::write(m2.summary_path(), b"## Summary\nHyv\xff\n").unwrap();
        assert_eq!(notes_of(&m2, false).summary.as_deref(), Some("Hyv\u{FFFD}"));
    }

    #[test]
    fn search_density_fuzzy_finnish_and_boilerplate() {
        let tmp = tempfile::tempdir().unwrap();
        let filler: String = (0..500).map(|i| format!("sana{i}")).collect::<Vec<_>>().join(" ");
        let long_m = make_meeting(
            tmp.path(),
            d2(),
            "",
            Some("Long"),
            None,
            Some(&format!("**Speaker 1** (00:10) {filler} parkkipaikka {filler} parkkipaikka.\n")),
            true,
        );
        let short_m =
            make_meeting(tmp.path(), d1(), "", Some("Short"), Some("## Summary\nParkkipaikka.\n"), None, true);
        let hits = search_in(&[long_m.clone(), short_m.clone()], "parkkipaikka", &SearchOptions::default()).unwrap();
        assert_eq!(
            hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec![short_m.id.as_str(), long_m.id.as_str()]
        );
        assert_eq!(hits[0].score, 2.0);
        let expected_long = ((2.0 / (1003.0_f64).log10()) * 100.0).round_ties_even() / 100.0;
        assert_eq!(hits[1].score, expected_long);

        // Title matches count double too.
        let titled = make_meeting(
            tmp.path(),
            d1(),
            "-2",
            Some("Budget review"),
            None,
            Some(&format!("**Speaker 1** (00:01) {filler}\n")),
            true,
        );
        let thits = search_in(&[titled], "budget", &SearchOptions::default()).unwrap();
        let expected_title = ((2.0 / (502.0_f64).log10()) * 100.0).round_ties_even() / 100.0;
        assert_eq!(thits[0].score, expected_title);
        assert_eq!(
            thits[0].snippets,
            vec![Snippet { source: "title".into(), offset: None, text: "Budget review".into() }]
        );

        // Case-insensitivity, prefix (>=4 chars), typo (edit dist 1, >=5 chars), AND semantics, filters.
        let a = make_meeting(
            tmp.path(),
            d1(),
            "-3",
            Some("A"),
            None,
            Some("**Speaker 1** (00:10) Etsitään ilmainen parkkipaikka.\n"),
            true,
        );
        let b = make_meeting(
            tmp.path(),
            d2(),
            "-3",
            Some("B"),
            Some("## Summary\nParkkipaikka ja parkkipaikka.\n"),
            None,
            true,
        );
        let pair = [b.clone(), a.clone()];
        let h = search_in(&pair, "PARKKIPAIKKA", &SearchOptions::default()).unwrap();
        assert_eq!(h.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), vec![b.id.as_str(), a.id.as_str()]);
        assert_eq!(h[0].snippets[0].source, "summary");
        assert_eq!(
            h[1].snippets[0],
            Snippet {
                source: "transcript".into(),
                offset: Some("00:10".into()),
                text: "Etsitään ilmainen parkkipaikka.".into()
            }
        );
        assert_eq!(search_in(&pair, "park", &SearchOptions::default()).unwrap().len(), 2);
        assert!(search_in(&pair, "par", &SearchOptions::default()).unwrap().is_empty());
        assert_eq!(search_in(&pair, "parkki", &SearchOptions::default()).unwrap().len(), 2);
        assert_eq!(search_in(&pair, "parkkipaika", &SearchOptions::default()).unwrap().len(), 2);
        assert_eq!(search_in(&pair, "parkkipaikna", &SearchOptions::default()).unwrap().len(), 2);
        assert!(search_in(&pair, "parkkilaina", &SearchOptions::default()).unwrap().is_empty());
        assert!(search_in(&pair, "parkkipaikka kananmuna", &SearchOptions::default()).unwrap().is_empty());
        assert_eq!(
            search_in(&pair, "parkkipaikka", &SearchOptions { date_from: Some("2026-12-22"), ..Default::default() })
                .unwrap()[0]
                .id,
            b.id
        );
        assert_eq!(
            search_in(&pair, "parkkipaikka", &SearchOptions { since: Some(d2()), ..Default::default() })
                .unwrap()
                .iter()
                .map(|x| x.id.as_str())
                .collect::<Vec<_>>(),
            vec![b.id.as_str()]
        );
        assert_eq!(
            search_in(&pair, "parkkipaikka", &SearchOptions { limit: 1, ..Default::default() }).unwrap()[0].id,
            b.id
        );
        assert!(
            search_in(&pair, "parkkipaikka", &SearchOptions { limit: 0, ..Default::default() }).unwrap().is_empty()
        );
        assert!(search_in(&pair, "  !! ", &SearchOptions::default()).is_err());

        // Ignores render boilerplate.
        let real = make_meeting(tmp.path(), d1(), "-4", Some("Real"), Some(REAL_SUMMARY), Some(REAL), true);
        let one = [real.clone()];
        for q in [
            "meeting",
            "transcript",
            "action items",
            "summary",
            "not transcribed",
            "finalize",
            "whisperer",
            "mee",
            "act",
            "sum",
            "tra",
            "00",
        ] {
            assert!(search_in(&one, q, &SearchOptions::default()).unwrap().is_empty(), "{q}");
        }
        let sp = search_in(&one, "speaker", &SearchOptions::default()).unwrap();
        assert_eq!(sp[0].snippets[0].source, "summary");
        let cont = search_in(&one, "toinen", &SearchOptions::default()).unwrap();
        assert_eq!(cont[0].snippets[0].offset.as_deref(), Some("00:05"));
        assert!(cont[0].snippets[0].text.ends_with("Toinen kappale samasta puheenvuorosta."));
        let summ = search_in(&one, "ostokset", &SearchOptions::default()).unwrap();
        assert_eq!(summ[0].snippets[0].source, "summary");
        assert!(!summ[0].snippets[0].text.contains('#'));
    }

    #[test]
    fn search_window_and_utf8_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let before = vec!["alku"; 60].join(" ");
        let after = vec!["loppu"; 60].join(" ");
        let m = make_meeting(
            tmp.path(),
            d1(),
            "",
            Some("W"),
            None,
            Some(&format!("**Speaker 1** (01:05) {before} parkkipaikka {after}\n")),
            true,
        );
        let s = &search_in(&[m], "parkkipaikka", &SearchOptions::default()).unwrap()[0].snippets[0];
        assert_eq!(s.source, "transcript");
        assert_eq!(s.offset.as_deref(), Some("01:05"));
        assert!(s.text.contains("parkkipaikka") && s.text.chars().count() <= 220);
        assert!(!s.text.starts_with("lku") && s.text.split_whitespace().next() == Some("alku"));

        // Multi-byte UTF-8 characters around the ±100/±80 character window never split a char.
        let wide = vec!["ääkkönen"; 30].join(" ");
        let m_utf8 = make_meeting(
            tmp.path(),
            d2(),
            "",
            Some("UTF8"),
            Some(&format!("## Summary\n{wide} öljy {wide}\n")),
            Some(&format!("**Speaker 1** (00:01) {wide} öljy {wide}\n")),
            true,
        );
        let h = search_in(&[m_utf8], "öljy", &SearchOptions::default()).unwrap();
        assert_eq!(h[0].snippets.len(), 2);
        assert!(h[0].snippets[0].text.contains("öljy"));
        assert!(h[0].snippets[1].text.contains("öljy"));

        // 3-char multi-byte query ("yöä", 5 bytes) must NOT trigger >= 4 char prefix match.
        assert_eq!(token_match("yöä", "yöäkkö"), 0.0);
    }

    #[test]
    fn finnish_skeleton_and_inflected_words() {
        let cases = [
            ("hinta", "hina"),
            ("hinnan", "hinan"),
            ("kauppa", "kaupa"),
            ("kaupan", "kaupan"),
            ("katu", "katu"),
            ("kadun", "katun"),
            ("budjetti", "butjeti"),
            ("budjetin", "butjetin"),
            ("asiakkaan", "asiakan"),
            ("ranta", "rana"),
            ("rannalla", "ranala"),
            ("aaa", "aa"),
            ("aaaa", "aa"),
            ("kampa", "kama"),
            ("kamman", "kaman"),
            ("aurinko", "aurino"),
            ("auringon", "aurinon"),
            ("pöytä", "pöytä"),
            ("pöydän", "pöytän"),
        ];
        for (word, want) in cases {
            let got: String = skeleton(word).into_iter().collect();
            assert_eq!(got, want, "skeleton({word})");
        }

        let tmp = tempfile::tempdir().unwrap();
        for (i, (word, form)) in [
            ("budjetti", "budjetin"),
            ("budjetissa", "budjetti"),
            ("hinta", "hinnan"),
            ("sopimus", "sopimuksen"),
            ("asiakas", "asiakkaan"),
            ("kauppa", "kaupan"),
            ("ranta", "rannalla"),
            ("price", "pricing"),
        ]
        .iter()
        .enumerate()
        {
            let m = make_meeting(
                tmp.path(),
                d1(),
                &format!("-pos{i}"),
                None,
                None,
                Some(&format!("**Speaker 1** (00:05) puhutaan nyt {form} tilanteesta\n")),
                true,
            );
            let hits = search_in(&[m], word, &SearchOptions::default()).unwrap();
            assert_eq!(hits.len(), 1, "{word} -> {form}");
            assert!(hits[0].snippets[0].text.contains(form));
        }

        for (i, (word, other)) in [
            ("vuokra", "vuosi"),
            ("huomenna", "huomio"),
            ("sopimus", "sopeutua"),
            ("hinta", "hissi"),
            ("meeting", "metal"),
        ]
        .iter()
        .enumerate()
        {
            let m = make_meeting(
                tmp.path(),
                d1(),
                &format!("-neg{i}"),
                None,
                None,
                Some(&format!("**Speaker 1** (00:05) tässä on {other} vain\n")),
                true,
            );
            assert!(search_in(&[m], word, &SearchOptions::default()).unwrap().is_empty(), "{word} vs {other}");
        }

        // Exact word outranks inflected form even when older.
        let exact = make_meeting(
            tmp.path(),
            d1(),
            "-ex",
            None,
            None,
            Some("**Speaker 1** (00:05) nyt katsotaan budjetti vielä kerran\n"),
            true,
        );
        let infl = make_meeting(
            tmp.path(),
            d2(),
            "-in",
            None,
            None,
            Some("**Speaker 1** (00:05) nyt katsotaan budjetin vielä kerran\n"),
            true,
        );
        let hits = search_in(&[infl.clone(), exact.clone()], "budjetti", &SearchOptions::default()).unwrap();
        assert_eq!(hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), vec![exact.id.as_str(), infl.id.as_str()]);
    }

    #[test]
    fn name_length_attention_and_since() {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = make_meeting(tmp.path(), d1(), "", None, Some("## Summary\n- We **shipped** it.\n"), None, false);
        m.chunks = vec![
            ChunkMeta {
                index: 1,
                offset_s: 0.0,
                duration_s: 30.0,
                status: ChunkStatus::Failed,
                error: None,
                segments: vec![],
                sides: BTreeMap::new(),
            },
            ChunkMeta {
                index: 2,
                offset_s: 30.0,
                duration_s: 12.0,
                status: ChunkStatus::Done,
                error: None,
                segments: vec![],
                sides: BTreeMap::new(),
            },
        ];
        assert_eq!(display_name(&m), "We shipped it.");
        assert_eq!(length_s(&m), 42.0);
        assert_eq!(attention_with_busy(&m, false), needs("unfinished", Some(FixAction::Finalize)));
        assert_eq!(attention_with_busy(&m, true), needs("recording", None));

        m.ended = Some("x".into());
        assert_eq!(attention_with_busy(&m, true), needs("processing", None));
        assert_eq!(attention_with_busy(&m, false), needs("1 part not transcribed", Some(FixAction::Finalize)));

        m.chunks[1].status = ChunkStatus::Pending;
        assert_eq!(attention_with_busy(&m, false), needs("2 parts not transcribed", Some(FixAction::Finalize)));

        m.chunks[0].status = ChunkStatus::Done;
        m.chunks[1].status = ChunkStatus::Done;
        m.summary_status = Some("failed: no speech".into());
        assert_eq!(attention_with_busy(&m, false), needs("no speech", None));
        m.summary_status = Some("failed: HTTP 500".into());
        assert_eq!(attention_with_busy(&m, false), needs("no summary", Some(FixAction::Summarize)));
        m.summary_status = Some("ok".into());
        assert_eq!(attention_with_busy(&m, false), None);

        // Multi-byte display_name truncates cleanly at 60 characters.
        let long_fi = "ä".repeat(70);
        fs::write(m.summary_path(), format!("## Summary\n`{long_fi}`\n")).unwrap();
        assert_eq!(display_name(&m).chars().count(), 60);

        // started_since compares to the minute/second, including fractional timestamps.
        assert!(started_since(&m, d1()));
        assert!(!started_since(&m, d1() + chrono::Duration::seconds(1)));
        m.started = "2026-12-21T10:00:00.500000".into();
        assert!(started_since(&m, d1()));
    }

    #[test]
    fn end_to_end_meetings_transcript_notes_and_search() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(tmp.path());
        let mut a = store::create(&cfg.paths, d1(), Some("One"), "m", "s").unwrap();
        a.ended = Some("2026-12-21T10:05:00".into());
        a.summary_status = Some("ok".into());
        store::save_meta(&a).unwrap();
        fs::write(a.summary_path(), SUMMARY).unwrap();
        fs::write(a.transcript_path(), TRANSCRIPT).unwrap();

        let b = store::create(&cfg.paths, d2(), Some("Two"), "m", "s").unwrap();
        let lock = store::acquire(&b).unwrap().unwrap();
        let rows = meetings(&cfg.paths, None, None, 20).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].state, MeetingState::Recording);
        assert_eq!(rows[1].state, MeetingState::Done);
        drop(lock);
        assert_eq!(state(&b), MeetingState::Incomplete);
        assert_eq!(attention(&b), needs("unfinished", Some(FixAction::Finalize)));

        let page = transcript(&cfg.paths, &a.id, Some(9.0), Some(60.0), None).unwrap();
        assert_eq!(page.turns.len(), 2);
        let n = notes(&cfg.paths, &a.id).unwrap();
        assert_eq!(n.action_items.len(), 2);
        let hits = search(&cfg.paths, "kananmunaa", &SearchOptions::default()).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, a.id);
    }
}
