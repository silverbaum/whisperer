//! Dictation history: one JSON object per line in ~/.local/share/whisperer/history.jsonl, oldest
//! first, trimmed to the `history_size` setting.
//!
//! This is the only place dictated text is stored on disk. history_size = 0 keeps nothing (and
//! deletes the file). The file format is shared with the Python version, both ways.

use std::io;
use std::path::{Path, PathBuf};

use chrono::{NaiveDate, NaiveDateTime};
use serde::{Deserialize, Serialize};

use crate::engine::Dictation;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// ISO 8601, local time, to the second.
    pub time: String,
    pub text: String,
    pub raw: String,
    pub seconds: f64,
    pub model: String,
    pub cleanup_model: Option<String>,
    pub stt_cost: Option<f64>,
    pub cleanup_cost: Option<f64>,
    pub inserted: bool,
    // Timings in seconds and what served the request; absent in entries saved before whisperer
    // recorded them (they load as None).
    pub queue_s: Option<f64>,
    pub stt_s: Option<f64>,
    pub cleanup_s: Option<f64>,
    pub insert_s: Option<f64>,
    pub total_s: Option<f64>,
    pub cleanup_outcome: Option<String>,
    pub stt_provider: Option<String>,
    pub cleanup_provider: Option<String>,
}

impl Entry {
    pub fn from_dictation(_d: &Dictation, _when: NaiveDateTime) -> Self {
        todo!()
    }
    /// The timestamp; entries with an invalid one are never loaded.
    pub fn when(&self) -> NaiveDateTime {
        todo!()
    }
    pub fn cost(&self) -> Option<f64> {
        todo!()
    }
    pub fn cleaned(&self) -> bool {
        self.cleanup_model.as_deref().is_some_and(|m| !m.is_empty()) && self.text != self.raw
    }
}

/// Used from one thread at a time; wrap it in a Mutex to share it.
pub struct History {
    path: PathBuf,
    size: usize,
    // TODO(history): the cached line count, see history.py
}

impl History {
    pub fn new(path: PathBuf, size: usize) -> Self {
        History { path, size }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn size(&self) -> usize {
        self.size
    }
    /// The newest `size` entries, oldest first. Unreadable lines are skipped.
    pub fn load(&self) -> Vec<Entry> {
        todo!()
    }
    pub fn cost_on(&self, _day: NaiveDate) -> f64 {
        todo!()
    }
    /// Append a dictation (Ok(None) when size is 0) and trim the file.
    pub fn add(&mut self, _d: &Dictation, _when: NaiveDateTime) -> io::Result<Option<Entry>> {
        todo!()
    }
    /// Apply a new history_size right away (0 deletes the file).
    pub fn resize(&mut self, _size: usize) -> io::Result<()> {
        todo!()
    }
    /// Remove one entry (the newest matching time and text). True if found.
    pub fn delete(&mut self, _entry: &Entry) -> io::Result<bool> {
        todo!()
    }
    /// Replace one entry (the newest matching time and text) in place. True if found.
    pub fn replace(&mut self, _old: &Entry, _new: &Entry) -> io::Result<bool> {
        todo!()
    }
    pub fn clear(&mut self) -> io::Result<()> {
        todo!()
    }
}

/// Median and p95 per stage, per model and provider, and how often cleanup fell back.
pub fn stats(_entries: &[Entry]) -> String {
    todo!()
}
