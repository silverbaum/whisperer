//! Meeting folders on disk: meta.json, per-chunk FLAC parts and the markdown outputs.
//!
//! Layout: DATA_DIR/meetings/YYYYMMDD-HHMMSS[-N]/{meta.json, chunks/NNNN.flac,
//! chunks/NNNN.levels.npy, transcript.raw.md, transcript.md, summary.md}. Audio is kept per chunk
//! so a crash or an STT failure can be retried later with `meetings finalize`. The files are
//! shared with the Python version, both ways.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use chrono::{NaiveDateTime, Timelike};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Side;
use super::channels::Levels;
use super::chunker::Chunk;
use crate::audio;
use crate::config::Paths;
use crate::openrouter::Segment;
use crate::util::{FileLock, lock, make_dirs, py_repr, try_flock, write_atomic};

const FLAC_MAGIC: &[u8] = b"fLaC";
/// Held by the process that records or changes the meeting.
const LOCK_NAME: &str = ".lock";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChunkStatus {
    /// Still being recorded.
    Open,
    Pending,
    Done,
    Failed,
}

impl ChunkStatus {
    /// As meta.json has it.
    pub fn as_str(self) -> &'static str {
        match self {
            ChunkStatus::Open => "open",
            ChunkStatus::Pending => "pending",
            ChunkStatus::Done => "done",
            ChunkStatus::Failed => "failed",
        }
    }
}

/// How the summary or the cleanup went: what `summary_status` and `cleanup_status` say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepStatus<'a> {
    /// Not done, or a status this version doesn't know.
    None,
    Ok,
    /// Why not all of it.
    Partial(&'a str),
    /// Why not.
    Failed(&'a str),
}

impl<'a> StepStatus<'a> {
    fn parse(status: Option<&'a str>) -> Self {
        let status = status.unwrap_or_default();
        // One without a reason is its own.
        let reason = |step| status.strip_prefix(step).and_then(|s| s.strip_prefix(": ")).unwrap_or(status);
        match status {
            "ok" => StepStatus::Ok,
            s if s.starts_with("partial") => StepStatus::Partial(reason("partial")),
            s if s.starts_with("failed") => StepStatus::Failed(reason("failed")),
            _ => StepStatus::None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChunkMeta {
    pub index: i64,
    pub offset_s: f64,
    pub duration_s: f64,
    pub status: ChunkStatus,
    pub error: Option<String>,
    /// Filled when done.
    pub segments: Vec<Segment>,
    /// The side of each local speaker.
    pub sides: BTreeMap<i64, Side>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Meeting {
    pub id: String,
    pub path: PathBuf,
    pub title: Option<String>,
    /// ISO 8601, local.
    pub started: String,
    pub ended: Option<String>,
    pub duration_s: f64,
    pub model: String,
    pub summary_model: String,
    pub chunks: Vec<ChunkMeta>,
    pub cost_stt: f64,
    pub cost_summary: f64,
    /// None / "ok" / "failed: reason"
    pub summary_status: Option<String>,
    /// {"c1:0": "Speaker 1"} in insertion order.
    pub speakers: Vec<(String, String)>,
    /// None / "ok" / "partial: reason" / "failed: reason"
    pub cleanup_status: Option<String>,
    pub cost_cleanup: f64,
    /// What cleaned transcript.md; None: not cleaned, or not recorded.
    pub cleanup_model: Option<String>,
    /// The "Speaker N" labels shown as "You". None: not known; empty: the user said none of them.
    pub you: Option<Vec<String>>,
    /// {"Speaker N": name the user gave}
    pub names: BTreeMap<String, String>,
}

impl Meeting {
    pub fn chunk_path(&self, index: i64) -> PathBuf {
        self.path.join("chunks").join(format!("{index:04}.flac"))
    }
    pub fn levels_path(&self, index: i64) -> PathBuf {
        self.path.join("chunks").join(format!("{index:04}.levels.npy"))
    }
    pub fn raw_transcript_path(&self) -> PathBuf {
        self.path.join("transcript.raw.md")
    }
    pub fn transcript_path(&self) -> PathBuf {
        self.path.join("transcript.md")
    }
    pub fn summary_path(&self) -> PathBuf {
        self.path.join("summary.md")
    }
    /// The meeting-wide label of a (chunk, local speaker), if it has one.
    pub fn speaker(&self, chunk: i64, speaker: i64) -> Option<&str> {
        let key = format!("c{chunk}:{speaker}");
        self.speakers.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str())
    }
    /// The distinct meeting-wide labels in order of appearance.
    pub fn speaker_labels(&self) -> Vec<&str> {
        let mut out: Vec<&str> = vec![];
        for (_, who) in &self.speakers {
            if !out.contains(&who.as_str()) {
                out.push(who);
            }
        }
        out
    }
    pub fn summary_state(&self) -> StepStatus<'_> {
        StepStatus::parse(self.summary_status.as_deref())
    }
    pub fn cleanup_state(&self) -> StepStatus<'_> {
        StepStatus::parse(self.cleanup_status.as_deref())
    }
    pub fn cost(&self) -> f64 {
        self.cost_stt + self.cost_summary + self.cost_cleanup
    }
}

fn invalid(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

/// Python's `datetime.isoformat()`: fractional seconds only when there are some.
fn isoformat(t: NaiveDateTime) -> String {
    let base = t.format("%Y-%m-%dT%H:%M:%S").to_string();
    match t.nanosecond() / 1000 {
        0 => base,
        micros => format!("{base}.{micros:06}"),
    }
}

/// Make a new meeting folder with an empty meta.json.
pub fn create(
    paths: &Paths,
    started: NaiveDateTime,
    title: Option<&str>,
    model: &str,
    summary_model: &str,
) -> io::Result<Meeting> {
    let root = paths.meetings_dir();
    // Only tighten a directory we create, never the user's existing one.
    let fresh = !paths.data_dir.exists();
    make_dirs(&root, 0o700)?;
    if fresh {
        fs::set_permissions(&paths.data_dir, fs::Permissions::from_mode(0o700))?;
    }
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let base = started.format("%Y%m%d-%H%M%S").to_string();
    let mut n = 1;
    let (id, folder) = loop {
        let id = if n == 1 { base.clone() } else { format!("{base}-{n}") };
        let folder = root.join(&id);
        match fs::DirBuilder::new().mode(0o700).create(&folder) {
            Ok(()) => break (id, folder),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    };
    fs::DirBuilder::new().mode(0o700).create(folder.join("chunks"))?;
    let meeting = Meeting {
        id,
        path: folder,
        title: title.map(str::to_owned),
        started: isoformat(started),
        ended: None,
        duration_s: 0.0,
        model: model.to_owned(),
        summary_model: summary_model.to_owned(),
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
    save_meta(&meeting)?;
    Ok(meeting)
}

/// JSON has no NaN or infinity, and a null would make the file unreadable.
fn finite(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

pub fn save_meta(meeting: &Meeting) -> io::Result<()> {
    // The keys and their order are those of the Python version's dataclass.
    let chunks: Vec<Value> = meeting
        .chunks
        .iter()
        .map(|c| {
            let segments: Vec<Value> = c
                .segments
                .iter()
                .map(|s| json!({"start": finite(s.start), "end": finite(s.end), "speaker": s.speaker, "text": s.text}))
                .collect();
            let sides: serde_json::Map<String, Value> =
                c.sides.iter().map(|(s, side)| (s.to_string(), json!(side.as_str()))).collect();
            json!({
                "index": c.index, "offset_s": finite(c.offset_s), "duration_s": finite(c.duration_s),
                "status": c.status.as_str(), "error": c.error, "segments": segments, "sides": sides,
            })
        })
        .collect();
    let speakers: serde_json::Map<String, Value> =
        meeting.speakers.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    let data = json!({
        "title": meeting.title, "started": meeting.started, "ended": meeting.ended,
        "duration_s": finite(meeting.duration_s), "model": meeting.model, "summary_model": meeting.summary_model,
        "chunks": chunks, "cost_stt": finite(meeting.cost_stt), "cost_summary": finite(meeting.cost_summary),
        "summary_status": meeting.summary_status, "speakers": speakers,
        "cleanup_status": meeting.cleanup_status, "cost_cleanup": finite(meeting.cost_cleanup),
        "cleanup_model": meeting.cleanup_model, "you": meeting.you, "names": meeting.names,
    });
    let mut text = serde_json::to_string_pretty(&data).map_err(io::Error::other)?;
    text.push('\n');
    write_atomic(&meeting.path.join("meta.json"), text.as_bytes())
}

// What a meta.json holds. Fields that older versions didn't write have defaults; keys this
// version doesn't know are ignored by serde.
#[derive(Deserialize)]
struct MetaFile {
    title: Option<String>,
    started: String,
    ended: Option<String>,
    duration_s: f64,
    model: String,
    summary_model: String,
    #[serde(default)]
    chunks: Vec<ChunkFile>,
    cost_stt: f64,
    cost_summary: f64,
    summary_status: Option<String>,
    #[serde(default)]
    speakers: serde_json::Map<String, Value>,
    #[serde(default)]
    cleanup_status: Option<String>,
    #[serde(default)]
    cost_cleanup: f64,
    #[serde(default)]
    cleanup_model: Option<String>,
    #[serde(default)]
    you: Option<Vec<String>>,
    #[serde(default)]
    names: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct ChunkFile {
    index: i64,
    offset_s: f64,
    duration_s: f64,
    status: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    segments: Vec<SegmentFile>,
    #[serde(default)]
    sides: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct SegmentFile {
    start: f64,
    end: f64,
    speaker: i64,
    text: String,
}

impl From<ChunkFile> for ChunkMeta {
    fn from(c: ChunkFile) -> Self {
        // A status from a newer version counts as failed, so `finalize` looks at the chunk again.
        let status = match c.status.as_deref() {
            None | Some("pending") => ChunkStatus::Pending,
            Some("open") => ChunkStatus::Open,
            Some("done") => ChunkStatus::Done,
            Some(_) => ChunkStatus::Failed,
        };
        ChunkMeta {
            index: c.index,
            offset_s: c.offset_s,
            duration_s: c.duration_s,
            status,
            error: c.error,
            segments: c
                .segments
                .into_iter()
                .map(|s| Segment { start: s.start, end: s.end, speaker: s.speaker, text: s.text })
                .collect(),
            sides: c.sides.iter().filter_map(|(k, v)| Some((k.parse().ok()?, Side::parse(v)))).collect(),
        }
    }
}

/// Unknown keys (a newer version's meta) are ignored; missing newer ones get their defaults.
pub fn load_meta(folder: &Path) -> io::Result<Meeting> {
    let text = fs::read_to_string(folder.join("meta.json"))?;
    let data: MetaFile = serde_json::from_str(&text).map_err(invalid)?;
    let id = folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Meeting {
        id,
        path: folder.to_path_buf(),
        title: data.title,
        started: data.started,
        ended: data.ended,
        duration_s: data.duration_s,
        model: data.model,
        summary_model: data.summary_model,
        chunks: data.chunks.into_iter().map(ChunkMeta::from).collect(),
        cost_stt: data.cost_stt,
        cost_summary: data.cost_summary,
        summary_status: data.summary_status,
        speakers: data.speakers.into_iter().filter_map(|(k, v)| Some((k, v.as_str()?.to_owned()))).collect(),
        cleanup_status: data.cleanup_status,
        cost_cleanup: data.cost_cleanup,
        cleanup_model: data.cleanup_model,
        you: data.you,
        names: data.names,
    })
}

/// Record the chunk in meta.json first, then write its part and its levels. The lock guards the
/// meeting. Encoding and the part write run outside it.
pub fn save_chunk(meeting: &Mutex<Meeting>, chunk: &Chunk, status: ChunkStatus) -> io::Result<()> {
    // Without sound there is no file worth sending: an empty one counts as unreadable.
    let data = match chunk.samples.is_empty() {
        true => vec![],
        false => audio::encode(&audio::to_i16(&chunk.samples), chunk.sample_rate, "flac").map_err(io::Error::other)?,
    };
    write_chunk(meeting, chunk, status, &data)
}

// A crash between the steps leaves a pending entry with missing or shorter audio.
// The pipeline checks the FLAC length before transcribing it.
fn write_chunk(meeting: &Mutex<Meeting>, chunk: &Chunk, status: ChunkStatus, data: &[u8]) -> io::Result<()> {
    let (part, levels_path) = {
        let mut m = lock(meeting);
        let old = m.chunks.clone();
        m.chunks.retain(|c| c.index != chunk.index);
        m.chunks.push(ChunkMeta {
            index: chunk.index,
            offset_s: chunk.offset_s,
            duration_s: chunk.duration_s(),
            status,
            error: None,
            segments: vec![],
            sides: BTreeMap::new(),
        });
        m.chunks.sort_by_key(|c| c.index);
        if let Err(e) = save_meta(&m) {
            // Keep the intended final length for the next save. Restoring Open here would
            // let finalize mistake the last checkpoint for the whole recording.
            if status != ChunkStatus::Pending
                || !old.iter().any(|c| c.index == chunk.index && c.status == ChunkStatus::Open)
            {
                m.chunks = old;
            }
            return Err(e);
        }
        (m.chunk_path(chunk.index), m.levels_path(chunk.index))
    };
    if let Some(dir) = part.parent() {
        make_dirs(dir, 0o700)?;
    }
    write_atomic(&part, data)?;
    if let Some(levels) = &chunk.levels {
        write_atomic(&levels_path, &npy_encode(levels)?)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- levels as .npy

const NPY_MAGIC: &[u8] = b"\x93NUMPY";

/// numpy format 1.0 of `np.stack([mic, system])` as int8: shape (2, n), C order.
fn npy_encode(levels: &Levels) -> io::Result<Vec<u8>> {
    if levels.mic.len() != levels.system.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the two level channels differ in length"));
    }
    let mut header = format!("{{'descr': '|i1', 'fortran_order': False, 'shape': (2, {}), }}", levels.mic.len());
    // Padded with spaces and a newline so that the data starts at a multiple of 64 bytes.
    let unpadded = NPY_MAGIC.len() + 4 + header.len() + 1;
    header.push_str(&" ".repeat((64 - unpadded % 64) % 64));
    header.push('\n');
    let mut out = Vec::with_capacity(10 + header.len() + 2 * levels.mic.len());
    out.extend_from_slice(NPY_MAGIC);
    out.extend_from_slice(&[1, 0]);
    out.extend_from_slice(&(header.len() as u16).to_le_bytes());
    out.extend_from_slice(header.as_bytes());
    out.extend(levels.mic.iter().chain(&levels.system).map(|&v| v as u8));
    Ok(out)
}

/// The text after `'key':` in a numpy header dict, whatever the order of its keys.
fn npy_value<'a>(header: &'a str, key: &str) -> Option<&'a str> {
    let at = header.find(&format!("'{key}'"))? + key.len() + 2;
    header[at..].trim_start().strip_prefix(':').map(str::trim_start)
}

/// Both channels from an int8 (2, n) array in any form numpy writes it; None for anything else.
fn npy_decode(data: &[u8]) -> Option<Levels> {
    let rest = data.strip_prefix(NPY_MAGIC)?;
    let (&major, rest) = rest.split_first()?;
    let rest = rest.get(1..)?; // minor version
    let (len, rest) = match major {
        1 => (u16::from_le_bytes(rest.get(..2)?.try_into().ok()?) as usize, rest.get(2..)?),
        2 | 3 => (u32::from_le_bytes(rest.get(..4)?.try_into().ok()?) as usize, rest.get(4..)?),
        _ => return None,
    };
    let header = std::str::from_utf8(rest.get(..len)?).ok()?.replace('"', "'");
    let body = &rest[len..];
    let descr = npy_value(&header, "descr")?.strip_prefix('\'')?;
    let descr = descr.split('\'').next()?.trim_start_matches(['|', '<', '>', '=']);
    let fortran = npy_value(&header, "fortran_order")?.starts_with("True");
    let shape = npy_value(&header, "shape")?.strip_prefix('(')?.split(')').next()?;
    let dims: Vec<usize> =
        shape.split(',').map(str::trim).filter(|d| !d.is_empty()).map(str::parse).collect::<Result<_, _>>().ok()?;
    let [2, n] = dims[..] else { return None };
    if descr != "i1" {
        return None;
    }
    let body = body.get(..n.checked_mul(2)?)?;
    let ints = |bytes: &mut dyn Iterator<Item = &u8>| bytes.map(|&b| b as i8).collect();
    Some(if fortran {
        // Column-major: the two channels alternate.
        Levels { mic: ints(&mut body.iter().step_by(2)), system: ints(&mut body.iter().skip(1).step_by(2)) }
    } else {
        Levels { mic: ints(&mut body[..n].iter()), system: ints(&mut body[n..].iter()) }
    })
}

/// None if they were never kept, or the file is damaged.
pub fn read_levels(path: &Path) -> Option<Levels> {
    npy_decode(&fs::read(path).ok()?)
}

/// A chunk's FLAC file, or None if it is missing or isn't FLAC.
pub fn read_audio(path: &Path) -> Option<Vec<u8>> {
    let data = fs::read(path).ok()?;
    data.starts_with(FLAC_MAGIC).then_some(data)
}

pub fn chunk_samples(meeting: &Meeting, index: i64) -> Option<Vec<f32>> {
    audio::decode_flac(&read_audio(&meeting.chunk_path(index))?).ok().map(|(samples, _rate)| samples)
}

// ---------------------------------------------------------------- listing

static ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]{8})-([0-9]{6})(?:-([0-9]+))?$").expect("valid regex")); // YYYYMMDD-HHMMSS[-N]

/// What orders the folders: the time, then the collision suffix. None if it isn't a meeting's name.
fn sort_key(name: &str) -> Option<(String, u64)> {
    let m = ID.captures(name)?;
    let n = m.get(3).map_or(Some(1), |n| n.as_str().parse().ok())?;
    Some((format!("{}{}", &m[1], &m[2]), n))
}

/// Every readable meeting, newest first.
pub fn list_meetings(paths: &Paths) -> Vec<Meeting> {
    let Ok(entries) = fs::read_dir(paths.meetings_dir()) else { return vec![] };
    let mut found: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter_map(|folder| {
            // Not a meeting folder, or no/unreadable/odd meta.json.
            let key = sort_key(&folder.file_name()?.to_string_lossy())?;
            Some((key, load_meta(&folder).ok()?))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|(_, m)| m).collect()
}

/// A meeting by its number in the list, "latest", its id or a unique prefix of it.
/// Err is a message for the user.
pub fn resolve(paths: &Paths, spec: &str) -> Result<Meeting, String> {
    let mut meetings = list_meetings(paths);
    if spec == "latest" {
        return if meetings.is_empty() {
            Err("no meetings yet; record one with `whisperer meetings start`".into())
        } else {
            Ok(meetings.swap_remove(0))
        };
    }
    let number = spec.parse::<usize>().ok().filter(|_| spec.bytes().all(|b| b.is_ascii_digit()));
    if let Some(n) = number.filter(|n| (1..=meetings.len()).contains(n)) {
        return Ok(meetings.swap_remove(n - 1));
    }
    if let Some(i) = meetings.iter().position(|m| m.id == spec) {
        return Ok(meetings.swap_remove(i));
    }
    let prefixed: Vec<usize> = (0..meetings.len()).filter(|&i| meetings[i].id.starts_with(spec)).collect();
    match prefixed[..] {
        [i] => Ok(meetings.swap_remove(i)),
        [] => Err(format!("no meeting matches {} (see `whisperer meetings`)", py_repr(spec))),
        _ => {
            let ids: Vec<&str> = prefixed.iter().map(|&i| meetings[i].id.as_str()).collect();
            Err(format!("meeting id {} is ambiguous: {}", py_repr(spec), ids.join(", ")))
        }
    }
}

pub fn delete(meeting: &Meeting) -> io::Result<()> {
    std::fs::remove_dir_all(&meeting.path)
}

/// Delete the meeting unless it is being recorded or worked on; one that is already gone is fine.
/// Err is a message for the user.
pub fn delete_idle(meeting: &Meeting) -> Result<(), String> {
    let deleted = match acquire(meeting) {
        Ok(None) => return Err("this meeting is still being recorded or written".into()),
        Ok(Some(_held)) => delete(meeting),
        Err(e) => Err(e),
    };
    match deleted {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("could not delete the meeting: {e}")),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------- locks

/// Whether another process holds the lock file. A probe only reads: it must not create the file.
/// Its lock is a shared one, so that two probes at once don't take each other for a holder.
fn locked(path: &Path) -> bool {
    let Ok(file) = File::open(path) else { return false };
    loop {
        // SAFETY: the descriptor is open; closing the file releases the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
            return false;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return true; // held, or can't tell: assume someone is working
        }
    }
}

/// Claim the meeting for changes until the lock is dropped; None if another process is recording
/// it or working on it.
pub fn acquire(meeting: &Meeting) -> io::Result<Option<FileLock>> {
    let path = meeting.path.join(LOCK_NAME);
    for _ in 0..5 {
        let file = OpenOptions::new().read(true).append(true).create(true).open(&path)?;
        if let Some(held) = try_flock(file)? {
            return Ok(Some(held));
        }
        std::thread::sleep(Duration::from_millis(20)); // it may only have been a `busy` probe
    }
    Ok(None)
}

/// Whether some process is recording or processing this meeting.
pub fn busy(meeting: &Meeting) -> bool {
    locked(&meeting.path.join(LOCK_NAME))
}

/// True while a `whisperer meetings start` process holds meeting.lock.
pub fn recording_now(paths: &Paths) -> bool {
    locked(&paths.cache_dir.join("meeting.lock"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use chrono::{Duration as Delta, NaiveDate};

    use super::*;
    use crate::config::Config;

    /// A meta.json as the Python version writes it (non-ASCII, escapes, every status, "you", names).
    const PYTHON_META: &str = r#"{
  "title": "Sync – ä",
  "started": "2026-12-21T10:00:00.250000",
  "ended": "2026-12-21T10:31:00",
  "duration_s": 1860.5,
  "model": "m/x",
  "summary_model": "s/y",
  "chunks": [
    {
      "index": 1,
      "offset_s": 0.0,
      "duration_s": 180.25,
      "status": "done",
      "error": null,
      "segments": [
        {
          "start": 0.5,
          "end": 2.0,
          "speaker": 0,
          "text": "Hei \"maailma\"\n"
        },
        {
          "start": 2.0,
          "end": 3.5,
          "speaker": 1,
          "text": "ok"
        }
      ],
      "sides": {
        "0": "mic",
        "1": "call"
      }
    },
    {
      "index": 2,
      "offset_s": 180.25,
      "duration_s": 60.0,
      "status": "failed",
      "error": "HTTP 402: no credit",
      "segments": [],
      "sides": {}
    },
    {
      "index": 3,
      "offset_s": 240.25,
      "duration_s": 1.5,
      "status": "open",
      "error": null,
      "segments": [],
      "sides": {}
    }
  ],
  "cost_stt": 0.0123,
  "cost_summary": 0.001,
  "summary_status": "ok",
  "speakers": {
    "c1:0": "Speaker 1",
    "c1:1": "Speaker 2"
  },
  "cleanup_status": "partial: x",
  "cost_cleanup": 0.0005,
  "cleanup_model": "a/b",
  "you": [
    "Speaker 1"
  ],
  "names": {
    "Speaker 2": "Anna"
  }
}
"#;

    fn paths(dir: &tempfile::TempDir) -> Paths {
        Config::for_test(dir.path()).paths
    }

    fn when() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 21).unwrap().and_hms_opt(10, 0, 0).unwrap()
    }

    fn new(paths: &Paths, at: NaiveDateTime) -> Meeting {
        create(paths, at, None, "m", "s").unwrap()
    }

    fn ids(paths: &Paths) -> Vec<String> {
        list_meetings(paths).into_iter().map(|m| m.id).collect()
    }

    fn chunk(index: i64, offset_s: f64) -> Chunk {
        Chunk { index, offset_s, samples: vec![0.1; 16000], sample_rate: 16000, levels: None }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn step_statuses_are_told_apart() {
        use StepStatus::{Failed, None, Ok, Partial};
        let cases = [
            (Option::None, None),
            (Some(""), None),
            (Some("from the future"), None),
            (Some("ok"), Ok),
            (Some("partial: 1 of 3 turns"), Partial("1 of 3 turns")),
            (Some("failed: HTTP 500: busy"), Failed("HTTP 500: busy")),
            (Some("failed"), Failed("failed")),
        ];
        for (status, expected) in cases {
            assert_eq!(StepStatus::parse(status), expected, "{status:?}");
        }
    }

    #[test]
    fn create_writes_a_meta_that_loads_back() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(&dir);
        let m = create(&p, when(), Some("Sync"), "m", "s").unwrap();
        assert_eq!(m.id, "20261221-100000");
        assert_eq!(m.started, "2026-12-21T10:00:00");
        assert_eq!(load_meta(&m.path).unwrap(), m);
        assert!(m.path.join("chunks").is_dir());
        let later = when() + Delta::microseconds(250_000);
        assert_eq!(new(&p, later).started, "2026-12-21T10:00:00.250000"); // as Python's isoformat
    }

    #[test]
    fn meta_written_by_python_loads_and_is_written_back_identically() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("20261221-100000");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("meta.json"), PYTHON_META).unwrap();
        let m = load_meta(&folder).unwrap();
        assert_eq!((m.id.as_str(), m.title.as_deref()), ("20261221-100000", Some("Sync – ä")));
        assert_eq!(
            m.chunks.iter().map(|c| c.status).collect::<Vec<_>>(),
            [ChunkStatus::Done, ChunkStatus::Failed, ChunkStatus::Open]
        );
        assert_eq!(m.chunks[0].segments[0].text, "Hei \"maailma\"\n");
        assert_eq!(m.chunks[0].sides, BTreeMap::from([(0, Side::Mic), (1, Side::Call)]));
        assert_eq!(m.chunks[1].error.as_deref(), Some("HTTP 402: no credit"));
        assert_eq!(m.speaker(1, 1), Some("Speaker 2"));
        assert_eq!(m.you, Some(vec!["Speaker 1".to_string()]));
        assert_eq!(m.names["Speaker 2"], "Anna");
        save_meta(&m).unwrap();
        assert_eq!(fs::read_to_string(folder.join("meta.json")).unwrap(), PYTHON_META);
    }

    #[test]
    fn newer_and_older_metas_load() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(&dir);
        let m = new(&p, when());
        let write = |text: &str| fs::write(m.path.join("meta.json"), text).unwrap();
        // Written before speakers, cleanup, "you" and names existed; a chunk without a status.
        write(
            r#"{"title": null, "started": "2026-12-21T10:00:00", "ended": null, "duration_s": 0, "model": "m",
                 "summary_model": "s", "chunks": [{"index": 1, "offset_s": 0, "duration_s": 1.5}],
                 "cost_stt": 0, "cost_summary": 0, "summary_status": null}"#,
        );
        let old = load_meta(&m.path).unwrap();
        assert_eq!(
            (old.speakers.len(), old.you.clone(), old.cleanup_status.clone(), old.cost_cleanup),
            (0, None, None, 0.0)
        );
        assert_eq!((old.chunks[0].status, old.chunks[0].duration_s), (ChunkStatus::Pending, 1.5));
        // From the future: extra keys, and a status this version doesn't know.
        write(
            r#"{"title": "t", "started": "x", "ended": null, "duration_s": 0.0, "model": "m", "summary_model": "s",
                 "chunks": [{"index": 1, "offset_s": 0.0, "duration_s": 1.0, "status": "retrying", "extra": 1}],
                 "cost_stt": 0.0, "cost_summary": 0.0, "summary_status": null, "from_the_future": [1]}"#,
        );
        let newer = load_meta(&m.path).unwrap();
        assert_eq!((newer.title.as_deref(), newer.chunks[0].status), (Some("t"), ChunkStatus::Failed));
        assert_eq!(ids(&p), std::slice::from_ref(&m.id));
    }

    #[test]
    fn list_skips_what_is_not_a_meeting_and_delete_removes() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(&dir);
        let m = new(&p, when());
        let root = p.meetings_dir();
        fs::create_dir(root.join("99999999-000000")).unwrap(); // no meta.json
        for (name, body) in
            [("20261220-090000", "null"), ("20261219-090000", "[]"), ("20261218-090000", "42"), ("scratch", "{}")]
        {
            fs::create_dir(root.join(name)).unwrap();
            fs::write(root.join(name).join("meta.json"), body).unwrap();
        }
        fs::write(root.join("20261217-090000"), "a file, not a folder").unwrap();
        assert_eq!(ids(&p), std::slice::from_ref(&m.id));
        assert!(resolve(&p, &m.id).is_ok());
        delete(&m).unwrap();
        assert!(!m.path.exists() && list_meetings(&p).is_empty());
    }

    #[test]
    fn list_is_newest_first_across_collision_suffixes() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(&dir);
        let a = new(&p, when());
        let b = new(&p, when());
        let later = new(&p, when() + Delta::minutes(5));
        assert!(b.id.ends_with("-2"));
        assert_eq!(ids(&p), [later.id, b.id, a.id]);
    }

    #[test]
    fn resolve_by_number_id_prefix_and_latest() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(&dir);
        assert_eq!(resolve(&p, "latest").unwrap_err(), "no meetings yet; record one with `whisperer meetings start`");
        let a = new(&p, when());
        let b = new(&p, when() + Delta::minutes(5));
        assert_eq!(resolve(&p, "latest").unwrap().id, b.id);
        assert_eq!((resolve(&p, "1").unwrap().id, resolve(&p, "2").unwrap().id), (b.id.clone(), a.id.clone()));
        assert_eq!(resolve(&p, "20261221-1005").unwrap().id, b.id);
        assert_eq!(resolve(&p, &a.id).unwrap(), a);
        assert_eq!(resolve(&p, "9").unwrap_err(), "no meeting matches '9' (see `whisperer meetings`)");
        assert_eq!(resolve(&p, "0").unwrap_err(), "no meeting matches '0' (see `whisperer meetings`)");
        assert_eq!(
            resolve(&p, "202612").unwrap_err(),
            "meeting id '202612' is ambiguous: 20261221-100500, 20261221-100000"
        );
        assert!(resolve(&p, "it's").unwrap_err().contains("\"it's\""));
    }

    #[test]
    fn folders_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(&dir);
        let m = new(&p, when());
        for path in [&p.data_dir, &p.meetings_dir(), &m.path, &m.path.join("chunks"), &m.path.join("meta.json")] {
            assert_eq!(mode(path), if path.is_dir() { 0o700 } else { 0o600 }, "{path:?}");
        }
    }

    #[test]
    fn an_existing_data_dir_keeps_its_mode() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(&dir);
        fs::create_dir_all(&p.data_dir).unwrap();
        fs::set_permissions(&p.data_dir, fs::Permissions::from_mode(0o755)).unwrap();
        new(&p, when());
        assert_eq!(mode(&p.data_dir), 0o755);
        assert_eq!(mode(&p.meetings_dir()), 0o700);
    }

    #[test]
    fn acquire_is_exclusive_and_busy_reports_it_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let m = new(&paths(&dir), when());
        let files = || fs::read_dir(&m.path).unwrap().count();
        let before = files();
        assert!(!busy(&m));
        assert_eq!(files(), before); // a probe never creates the lock file
        let held = acquire(&m).unwrap().unwrap();
        assert!(busy(&m) && acquire(&m).unwrap().is_none());
        drop(held);
        assert!(!busy(&m));
        assert!(acquire(&m).unwrap().is_some());
    }

    #[test]
    fn recording_now_follows_the_meeting_lock() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(&dir);
        assert!(!recording_now(&p));
        fs::create_dir_all(&p.cache_dir).unwrap();
        let held = try_flock(File::create(p.cache_dir.join("meeting.lock")).unwrap()).unwrap().unwrap();
        assert!(recording_now(&p));
        drop(held);
        assert!(!recording_now(&p));
    }

    /// The lock a `busy` or `recording_now` probe holds for a moment.
    fn probing(path: &Path) -> File {
        let file = File::open(path).unwrap();
        // SAFETY: the descriptor is open.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) }, 0);
        file
    }

    #[test]
    fn probes_do_not_take_each_other_for_a_holder() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(&dir);
        let m = new(&p, when());
        fs::create_dir_all(&p.cache_dir).unwrap();
        drop(acquire(&m).unwrap().unwrap()); // leaves the lock file
        let meeting_lock = p.cache_dir.join("meeting.lock");
        File::create(&meeting_lock).unwrap();
        let others = (probing(&m.path.join(LOCK_NAME)), probing(&meeting_lock));
        assert!(!busy(&m) && !recording_now(&p));
        drop(others);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| (0..200).for_each(|_| assert!(!busy(&m) && !recording_now(&p))));
            }
        });
        // A real holder is still seen by all of them.
        let _held = acquire(&m).unwrap().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| assert!(busy(&m)));
            }
        });
    }

    #[test]
    fn acquire_waits_out_a_probe_but_reports_a_real_error() {
        let dir = tempfile::tempdir().unwrap();
        let m = new(&paths(&dir), when());
        drop(acquire(&m).unwrap());
        let lock_file = m.path.join(LOCK_NAME);
        let probe = probing(&lock_file);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(10));
                drop(probe);
            });
            assert!(acquire(&m).unwrap().is_some());
        });
        fs::remove_file(&lock_file).unwrap();
        // A FIFO opens, but can't be locked.
        let fifo = std::ffi::CString::new(lock_file.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid C string.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(acquire(&m).unwrap_err().raw_os_error(), Some(libc::ENOTSUP));
    }

    #[test]
    fn delete_idle_spares_a_meeting_in_use_and_accepts_one_that_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let m = new(&paths(&dir), when());
        let held = acquire(&m).unwrap().unwrap();
        assert_eq!(delete_idle(&m).unwrap_err(), "this meeting is still being recorded or written");
        assert!(load_meta(&m.path).is_ok());
        drop(held);
        assert_eq!(delete_idle(&m), Ok(()));
        assert!(!m.path.exists());
        assert_eq!(delete_idle(&m), Ok(()));
        assert!(!m.path.exists());
    }

    // Fixtures: np.save of np.stack([[-20, -127, 5], [-60, -6, 0]]) as int8, C and Fortran order.
    const NPY_C: &str = "934e554d5059010076007b276465736372273a20277c6931272c2027666f727472616e5f6f72646572273a2046616c73652c20277368617065273a2028322c2033292c207d202020202020202020202020202020202020202020202020202020202020202020202020202020202020202020202020202020202020202020200aec8105c4fa00";
    const NPY_FORTRAN: &str = "934e554d5059010076007b276465736372273a20277c6931272c2027666f727472616e5f6f72646572273a20547275652c20277368617065273a2028322c2033292c207d20202020202020202020202020202020202020202020202020202020202020202020202020202020202020202020202020202020202020202020200aecc481fa0500";

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    fn levels() -> Levels {
        Levels { mic: vec![-20, -127, 5], system: vec![-60, -6, 0] }
    }

    #[test]
    fn levels_are_written_as_numpy_does_and_read_whatever_numpy_writes() {
        assert_eq!(npy_encode(&levels()).unwrap(), unhex(NPY_C));
        assert_eq!(npy_decode(&unhex(NPY_C)), Some(levels()));
        assert_eq!(npy_decode(&unhex(NPY_FORTRAN)), Some(levels()));
        let empty = Levels::default();
        let bytes = npy_encode(&empty).unwrap();
        assert_eq!((bytes.len() % 64, npy_decode(&bytes)), (0, Some(empty)));
        // A longer shape number changes the header; the data still starts on a 64 byte boundary.
        let long = Levels { mic: vec![1; 100_000], system: vec![-1; 100_000] };
        let bytes = npy_encode(&long).unwrap();
        assert_eq!((bytes.len() - 200_000) % 64, 0);
        assert_eq!(npy_decode(&bytes), Some(long));
        assert!(npy_encode(&Levels { mic: vec![1], system: vec![] }).is_err());
    }

    #[test]
    fn damaged_or_foreign_levels_files_give_none() {
        let good = unhex(NPY_C);
        let mut v2 = vec![];
        v2.extend_from_slice(&good[..6]);
        v2.extend_from_slice(&[2, 0]);
        v2.extend_from_slice(&0x76u32.to_le_bytes());
        v2.extend_from_slice(&good[10..]);
        assert_eq!(npy_decode(&v2), Some(levels())); // format 2.0 has a 4 byte header length
        let patched = |from: &str, to: &str| {
            let at = good.windows(from.len()).position(|w| w == from.as_bytes()).unwrap();
            [&good[..at], to.as_bytes(), &good[at + from.len()..]].concat()
        };
        for bad in [
            b"junk".to_vec(),
            vec![],
            good[..good.len() - 1].to_vec(),                // data cut off
            good[..20].to_vec(),                            // header cut off
            [&good[..8], &[3, 0xff], &good[10..]].concat(), // header length beyond the file
            patched("(2, 3)", "(3, 2)"),                    // not two channels
            patched("(2, 3)", "(6,  )"),                    // one dimension
            patched("|i1", "<f4"),                          // another dtype
            [&good[..6], &[9, 0], &good[8..]].concat(),     // unknown format version
        ] {
            assert_eq!(npy_decode(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn chunk_part_and_levels_are_private_and_the_meta_lists_the_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let m = Mutex::new(new(&paths(&dir), when()));
        let mut c = chunk(2, 1.0);
        c.levels = Some(levels());
        write_chunk(&m, &c, ChunkStatus::Open, b"fLaCdata").unwrap();
        write_chunk(&m, &chunk(1, 0.0), ChunkStatus::Pending, b"fLaC").unwrap();
        let m = lock(&m);
        assert_eq!((mode(&m.chunk_path(2)), mode(&m.levels_path(2))), (0o600, 0o600));
        assert_eq!(read_audio(&m.chunk_path(2)).as_deref(), Some(&b"fLaCdata"[..]));
        assert_eq!(read_levels(&m.levels_path(2)), Some(levels()));
        assert_eq!(read_levels(&m.levels_path(1)), None); // recorded without levels
        let again = load_meta(&m.path).unwrap();
        assert_eq!(
            again.chunks.iter().map(|c| (c.index, c.status, c.duration_s)).collect::<Vec<_>>(),
            [(1, ChunkStatus::Pending, 1.0), (2, ChunkStatus::Open, 1.0)]
        );
        assert_eq!(read_audio(&m.chunk_path(3)), None);
        fs::write(m.chunk_path(2), b"garbage").unwrap();
        assert_eq!(read_audio(&m.chunk_path(2)), None);
        fs::write(m.levels_path(2), b"junk").unwrap();
        assert_eq!(read_levels(&m.levels_path(2)), None);
    }

    #[test]
    fn the_meta_entry_is_written_before_the_part() {
        let dir = tempfile::tempdir().unwrap();
        let m = Mutex::new(new(&paths(&dir), when()));
        let path = lock(&m).path.clone();
        fs::remove_dir(path.join("chunks")).unwrap();
        fs::write(path.join("chunks"), "in the way").unwrap(); // the part can't be written
        assert!(write_chunk(&m, &chunk(1, 0.0), ChunkStatus::Pending, b"fLaC").is_err());
        let again = load_meta(&path).unwrap();
        assert_eq!(again.chunks.iter().map(|c| (c.index, c.status)).collect::<Vec<_>>(), [(1, ChunkStatus::Pending)]);
        assert_eq!(read_audio(&again.chunk_path(1)), None);
    }

    #[test]
    fn the_chunk_list_is_restored_when_meta_json_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let m = Mutex::new(new(&paths(&dir), when()));
        write_chunk(&m, &chunk(1, 0.0), ChunkStatus::Pending, b"fLaC").unwrap();
        lock(&m).chunks[0].status = ChunkStatus::Done;
        let before = lock(&m).chunks.clone();
        let meta = lock(&m).path.join("meta.json");
        fs::remove_file(&meta).unwrap();
        fs::create_dir_all(meta.join("not empty")).unwrap(); // the rename onto it fails
        for index in [1, 2] {
            assert!(write_chunk(&m, &chunk(index, 0.0), ChunkStatus::Pending, b"fLaC").is_err());
        }
        assert_eq!(lock(&m).chunks, before);
    }

    #[test]
    fn failed_levels_write_keeps_the_complete_audio() {
        let dir = tempfile::tempdir().unwrap();
        let m = Mutex::new(new(&paths(&dir), when()));
        let mut part = chunk(1, 0.0);
        save_chunk(&m, &part, ChunkStatus::Open).unwrap();
        part.samples.resize(32000, 0.2);
        part.levels = Some(levels());
        fs::create_dir(lock(&m).levels_path(1)).unwrap();
        assert!(save_chunk(&m, &part, ChunkStatus::Pending).is_err());
        let saved = load_meta(&lock(&m).path).unwrap();
        assert_eq!(chunk_samples(&saved, 1).unwrap().len(), 32000);
        assert_eq!(saved.chunks[0].status, ChunkStatus::Pending);
    }

    #[test]
    fn saved_chunk_decodes_back() {
        let dir = tempfile::tempdir().unwrap();
        let m = Mutex::new(new(&paths(&dir), when()));
        save_chunk(&m, &chunk(1, 0.0), ChunkStatus::Pending).unwrap();
        save_chunk(&m, &Chunk { samples: vec![], ..chunk(3, 0.0) }, ChunkStatus::Pending).unwrap();
        let m = lock(&m);
        assert!(read_audio(&m.chunk_path(1)).unwrap().starts_with(b"fLaC"));
        let samples = chunk_samples(&m, 1).unwrap();
        assert_eq!(samples.len(), 16000);
        assert!((samples[100] - 0.1).abs() < 1e-3);
        assert_eq!(chunk_samples(&m, 2), None);
        assert_eq!(read_audio(&m.chunk_path(3)), None); // nothing to send
        fs::write(m.chunk_path(1), b"fLaC but not really").unwrap();
        assert_eq!(chunk_samples(&m, 1), None);
    }
}
