//! Meeting folders on disk: meta.json, per-chunk FLAC parts and the markdown outputs.
//!
//! Layout: DATA_DIR/meetings/YYYYMMDD-HHMMSS[-N]/{meta.json, chunks/NNNN.flac,
//! chunks/NNNN.levels.npy, transcript.raw.md, transcript.md, summary.md}. Audio is kept per chunk
//! so a crash or an STT failure can be retried later with `meetings finalize`. The files are
//! shared with the Python version, both ways.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};

use super::Side;
use super::channels::Levels;
use super::chunker::Chunk;
use crate::config::Paths;
use crate::openrouter::Segment;
use crate::util::FileLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChunkStatus {
    /// Still being recorded.
    Open,
    Pending,
    Done,
    Failed,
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
    pub fn cost(&self) -> f64 {
        self.cost_stt + self.cost_summary + self.cost_cleanup
    }
}

/// Make a new meeting folder with an empty meta.json.
pub fn create(
    _paths: &Paths,
    _started: NaiveDateTime,
    _title: Option<&str>,
    _model: &str,
    _summary_model: &str,
) -> io::Result<Meeting> {
    todo!()
}

pub fn save_meta(_meeting: &Meeting) -> io::Result<()> {
    todo!()
}

/// Unknown keys (a newer version's meta) are ignored; missing newer ones get their defaults.
pub fn load_meta(_folder: &Path) -> io::Result<Meeting> {
    todo!()
}

/// Record the chunk in meta.json first, then write its part and its levels. The lock guards the
/// meeting (the encode and the part write run outside it); if meta.json can't be written the
/// in-memory list is restored.
pub fn save_chunk(_meeting: &Mutex<Meeting>, _chunk: &Chunk, _status: ChunkStatus) -> io::Result<()> {
    todo!()
}

/// None if they were never kept, or the file is damaged.
pub fn chunk_levels(_meeting: &Meeting, _index: i64) -> Option<Levels> {
    todo!()
}

/// The chunk's FLAC file, or None if it is missing or isn't FLAC.
pub fn chunk_audio(_meeting: &Meeting, _index: i64) -> Option<Vec<u8>> {
    todo!()
}

pub fn chunk_samples(_meeting: &Meeting, _index: i64) -> Option<Vec<f32>> {
    todo!()
}

/// Every readable meeting, newest first.
pub fn list_meetings(_paths: &Paths) -> Vec<Meeting> {
    todo!()
}

/// A meeting by its number in the list, "latest", its id or a unique prefix of it.
/// Err is a message for the user.
pub fn resolve(_paths: &Paths, _spec: &str) -> Result<Meeting, String> {
    todo!()
}

pub fn delete(meeting: &Meeting) -> io::Result<()> {
    std::fs::remove_dir_all(&meeting.path)
}

/// Claim the meeting for changes until the lock is dropped; None if another process is recording
/// it or working on it.
pub fn acquire(_meeting: &Meeting) -> io::Result<Option<FileLock>> {
    todo!()
}

/// Whether some process is recording or processing this meeting.
pub fn busy(_meeting: &Meeting) -> bool {
    todo!()
}

/// True while a `whisperer meetings start` process holds meeting.lock.
pub fn recording_now(_paths: &Paths) -> bool {
    todo!()
}

/// Whether any whisperer process is recording or processing a meeting.
pub fn any_active(paths: &Paths) -> bool {
    recording_now(paths) || list_meetings(paths).iter().any(busy)
}
