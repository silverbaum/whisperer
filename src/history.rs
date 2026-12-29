//! Dictation history: one JSON object per line in ~/.local/share/whisperer/history.jsonl, oldest
//! first, trimmed to the `history_size` setting.
//!
//! This is the only place dictated text is stored on disk. history_size = 0 keeps nothing (and
//! deletes the file). The file format is shared with the Python version, both ways.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{NaiveDate, NaiveDateTime};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::Dictation;
use crate::util::{make_dirs, resolve_links, write_atomic};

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

/// A timing as it is stored: rounded to milliseconds the way Python's `round(v, 3)` does (the
/// exact value, ties to even), which formatting does and a multiplication would not.
fn round3(v: f64) -> f64 {
    format!("{v:.3}").parse().unwrap_or(v)
}

static ISO: LazyLock<Regex> = LazyLock::new(|| {
    let date = r"(\d{4})(?:-(\d\d)-(\d\d)|(\d\d)(\d\d))";
    let time = r"(\d\d)(?::?(\d\d)(?::?(\d\d)(?:[.,](\d{1,6})\d*)?)?)?";
    let zone = r"Z|[+-](?:[01]\d|2[0-3])(?::?[0-5]\d(?::?[0-5]\d(?:\.\d+)?)?)?";
    Regex::new(&format!("^{date}(?:[Tt ]{time}(?:{zone})?)?$").replace(r"\d", "[0-9]")).expect("valid regex")
});

/// What Python's `datetime.fromisoformat` reads of the formats whisperer writes or a person
/// might type: a date, optionally a time, and a zone, which is ignored.
fn parse_time(time: &str) -> Option<NaiveDateTime> {
    let found = ISO.captures(time)?;
    let part = |i: usize| found.get(i).and_then(|m| m.as_str().parse::<u32>().ok());
    let date = NaiveDate::from_ymd_opt(part(1)? as i32, part(2).or(part(4))?, part(3).or(part(5))?)?;
    let micros = found.get(9).map_or(0, |m| format!("{:0<6}", m.as_str()).parse().unwrap_or(0));
    date.and_hms_micro_opt(part(6).unwrap_or(0), part(7).unwrap_or(0), part(8).unwrap_or(0), micros)
}

impl Entry {
    pub fn from_dictation(d: &Dictation, when: NaiveDateTime) -> Self {
        Entry {
            time: when.format("%Y-%m-%dT%H:%M:%S").to_string(),
            text: d.text.clone(),
            raw: d.raw.clone(),
            seconds: d.seconds,
            model: d.model.clone(),
            cleanup_model: d.cleanup_model.clone(),
            stt_cost: d.stt_cost,
            cleanup_cost: d.cleanup_cost,
            inserted: d.inserted,
            queue_s: d.queue_s.map(round3),
            stt_s: d.stt_s.map(round3),
            cleanup_s: d.cleanup_s.map(round3),
            insert_s: d.insert_s.map(round3),
            total_s: d.total_s.map(round3),
            cleanup_outcome: d.cleanup_outcome.clone(),
            stt_provider: d.stt_provider.clone(),
            cleanup_provider: d.cleanup_provider.clone(),
        }
    }
    /// The timestamp; entries with an invalid one are never loaded.
    pub fn when(&self) -> NaiveDateTime {
        parse_time(&self.time).unwrap_or_default()
    }
    pub fn cost(&self) -> Option<f64> {
        crate::engine::total_cost(self.stt_cost, self.cleanup_cost)
    }
    pub fn cleaned(&self) -> bool {
        self.cleanup_model.as_deref().is_some_and(|m| !m.is_empty()) && self.text != self.raw
    }
}

/// One line of the file. Like Python, anything that isn't an object with a valid `time` and a
/// string `text` and `raw` is skipped, and a hand-edited or garbled number reads as missing.
fn parse_line(line: &[u8]) -> Option<Entry> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let o = value.as_object()?;
    let string = |k: &str| o.get(k).and_then(Value::as_str).map(String::from);
    let number = |k: &str| o.get(k).and_then(Value::as_f64);
    let time = string("time").filter(|t| parse_time(t).is_some())?;
    Some(Entry {
        time,
        text: string("text")?,
        raw: string("raw")?,
        // Python would load an entry without these; here they have to be something.
        seconds: number("seconds").unwrap_or(0.0),
        model: string("model").unwrap_or_default(),
        cleanup_model: string("cleanup_model"),
        stt_cost: number("stt_cost"),
        cleanup_cost: number("cleanup_cost"),
        inserted: o.get("inserted").and_then(Value::as_bool).unwrap_or(false),
        queue_s: number("queue_s"),
        stt_s: number("stt_s"),
        cleanup_s: number("cleanup_s"),
        insert_s: number("insert_s"),
        total_s: number("total_s"),
        cleanup_outcome: string("cleanup_outcome"),
        stt_provider: string("stt_provider"),
        cleanup_provider: string("cleanup_provider"),
    })
}

/// Python's separators (`, ` and `: `), so that the file looks the same whichever version wrote it.
struct PythonSpacing;

impl serde_json::ser::Formatter for PythonSpacing {
    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
}

/// The entry as one line, written the way Python's `json.dumps(ensure_ascii=False)` does. The
/// separators U+0085, U+2028 and U+2029 are escaped as well: Python's `splitlines` would cut
/// the line there when it reads the file back.
fn to_line(entry: &Entry) -> io::Result<String> {
    let mut out = Vec::new();
    entry.serialize(&mut serde_json::Serializer::with_formatter(&mut out, PythonSpacing)).map_err(io::Error::other)?;
    let line = String::from_utf8(out).map_err(io::Error::other)?;
    Ok(line.replace('\u{85}', "\\u0085").replace('\u{2028}', "\\u2028").replace('\u{2029}', "\\u2029"))
}

/// The file's lines as written, including blank and unreadable ones.
fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

/// Modification time (ns) and size: changes when anyone else writes the file.
type Stat = (i64, i64, u64);

/// Used from one thread at a time; wrap it in a Mutex to share it.
pub struct History {
    path: PathBuf,
    size: usize,
    /// The number of lines the file had when we last wrote it, and how it looked then, so that
    /// `add` needn't read the whole file on every append while it is under `size`.
    known: Option<(Stat, usize)>,
}

impl History {
    pub fn new(path: PathBuf, size: usize) -> Self {
        History { path, size, known: None }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn size(&self) -> usize {
        self.size
    }

    fn stat(&self) -> Option<Stat> {
        let m = fs::metadata(&self.path).ok()?;
        Some((m.mtime(), m.mtime_nsec(), m.len()))
    }

    fn remember(&mut self, lines: usize) {
        self.known = self.stat().map(|s| (s, lines));
    }

    /// The newest `size` entries, oldest first. Unreadable lines are skipped.
    pub fn load(&self) -> Vec<Entry> {
        let mut entries = self.load_all();
        entries.drain(..entries.len().saturating_sub(self.size));
        entries
    }

    /// Every readable entry in the file, oldest first. A missing file has none; one that cannot
    /// be read is an error, so that callers don't mistake it for an empty history.
    fn read_all(&self) -> io::Result<Vec<Entry>> {
        let data = match fs::read(&self.path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        Ok(split_lines(&data).into_iter().filter_map(parse_line).collect())
    }

    /// Every readable entry in the file, oldest first; an unreadable file shows as empty.
    fn load_all(&self) -> Vec<Entry> {
        self.read_all().unwrap_or_default()
    }

    pub fn cost_on(&self, day: NaiveDate) -> f64 {
        // Not `sum()`: that is -0.0 for an empty day, and prints as such.
        self.load().iter().filter(|e| e.when().date() == day).filter_map(Entry::cost).fold(0.0, |a, b| a + b)
    }

    /// Append a dictation (Ok(None) when size is 0) and trim the file.
    pub fn add(&mut self, d: &Dictation, when: NaiveDateTime) -> io::Result<Option<Entry>> {
        if self.size == 0 {
            return Ok(None);
        }
        let entry = Entry::from_dictation(d, when);
        let line = to_line(&entry)? + "\n";
        if let Some(dir) = self.path.parent() {
            make_dirs(dir, 0o755)?;
        }
        let before = self.stat();
        let known = match (before, self.known) {
            (Some(b), Some((s, n))) if b == s => Some(n),
            (None, _) => Some(0),
            _ => None,
        };
        // 0600: dictated text is private, readable by this user only. `mode` only applies when
        // the file is created, so also tighten an existing file.
        let mut file = OpenOptions::new().read(true).append(true).create(true).mode(0o600).open(&self.path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        // An interrupted write may have left a line without its newline: start a fresh line so
        // that the new entry doesn't get glued onto the broken one and lost on reload.
        let mut data = Vec::with_capacity(line.len() + 1);
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                data.push(b'\n');
            }
        }
        data.extend_from_slice(line.as_bytes());
        file.write_all(&data)?;
        match known {
            Some(n) if n < self.size => self.remember(n + 1),
            _ => self.trim()?,
        }
        Ok(Some(entry))
    }

    /// Apply a new history_size right away (0 deletes the file).
    pub fn resize(&mut self, size: usize) -> io::Result<()> {
        self.size = size;
        if size == 0 { self.clear() } else { self.trim() }
    }

    /// Remove one entry (the newest matching time and text), leaving every other readable
    /// line alone. True if found.
    pub fn delete(&mut self, entry: &Entry) -> io::Result<bool> {
        self.edit(entry, |entries, i| {
            entries.remove(i);
        })
    }

    /// Replace one entry (the newest matching time and text) in place. True if found.
    pub fn replace(&mut self, old: &Entry, new: &Entry) -> io::Result<bool> {
        self.edit(old, |entries, i| entries[i] = new.clone())
    }

    fn edit(&mut self, target: &Entry, change: impl FnOnce(&mut Vec<Entry>, usize)) -> io::Result<bool> {
        let mut entries = self.read_all()?;
        let Some(i) = entries.iter().rposition(|e| e.time == target.time && e.text == target.text) else {
            return Ok(false);
        };
        change(&mut entries, i);
        let lines = entries.iter().map(to_line).collect::<io::Result<Vec<_>>>()?;
        self.write_lines(lines.iter().map(|l| l.as_bytes()).collect())?;
        Ok(true)
    }

    pub fn clear(&mut self) -> io::Result<()> {
        self.known = None;
        match fs::remove_file(resolve_links(&self.path)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn trim(&mut self) -> io::Result<()> {
        let Ok(data) = fs::read(&self.path) else {
            self.known = None;
            return Ok(());
        };
        let lines = split_lines(&data);
        if lines.len() > self.size {
            self.write_lines(lines[lines.len() - self.size..].to_vec())
        } else {
            self.remember(lines.len());
            Ok(())
        }
    }

    fn write_lines(&mut self, lines: Vec<&[u8]>) -> io::Result<()> {
        if lines.is_empty() {
            return self.clear();
        }
        let mut data = lines.join(&b'\n');
        data.push(b'\n');
        write_atomic(&self.path, &data)?; // never leaves a half-written history
        self.remember(lines.len());
        Ok(())
    }
}

// ---------------------------------------------------------------- statistics

fn percentile(sorted: &[f64], q: f64) -> f64 {
    sorted[((q * (sorted.len() - 1) as f64).round_ties_even() as usize).min(sorted.len() - 1)]
}

/// Median and p95 per stage, per model and provider, and how often cleanup fell back to the
/// raw text. Only entries with timings count.
pub fn stats(entries: &[Entry]) -> String {
    let timed: Vec<&Entry> = entries.iter().filter(|e| e.total_s.is_some()).collect();
    if timed.is_empty() {
        return "No timings yet: they are recorded for dictations made from now on.".into();
    }
    let mut lines = vec![
        format!("{} timed dictation{}  (median / p95 seconds)", timed.len(), if timed.len() == 1 { "" } else { "s" }),
        String::new(),
    ];
    let row = |lines: &mut Vec<String>, label: &str, mut values: Vec<f64>| {
        if values.is_empty() {
            return;
        }
        values.sort_by(f64::total_cmp);
        let mid = values.len() / 2;
        let median = if values.len() % 2 == 1 { values[mid] } else { (values[mid - 1] + values[mid]) / 2.0 };
        lines.push(format!("  {label:<44} {median:6.2} {:6.2}   n={}", percentile(&values, 0.95), values.len()));
    };
    type Stage = fn(&Entry) -> Option<f64>;
    let stages: [(&str, Stage); 5] = [
        ("total, end of recording to paste", |e| e.total_s),
        ("waiting in queue", |e| e.queue_s),
        ("transcription", |e| e.stt_s),
        ("cleanup", |e| e.cleanup_s),
        ("paste", |e| e.insert_s),
    ];
    for (label, stage) in stages {
        row(&mut lines, label, timed.iter().filter_map(|e| stage(e)).collect());
    }
    let at = |provider: &Option<String>| {
        provider.as_deref().filter(|p| !p.is_empty()).map_or(String::new(), |p| format!(" @{p}"))
    };
    let mut groups: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for e in &timed {
        if let Some(s) = e.stt_s {
            groups.entry(format!("transcription · {}{}", e.model, at(&e.stt_provider))).or_default().push(s);
        }
        if let (Some(s), Some(model)) = (e.cleanup_s, e.cleanup_model.as_deref().filter(|m| !m.is_empty())) {
            groups.entry(format!("cleanup · {model}{}", at(&e.cleanup_provider))).or_default().push(s);
        }
    }
    if !groups.is_empty() {
        lines.push(String::new());
        for (label, values) in groups {
            row(&mut lines, &label, values);
        }
    }
    let cleaned: Vec<&&Entry> =
        timed.iter().filter(|e| e.cleanup_outcome.as_deref().is_some_and(|o| !o.is_empty())).collect();
    if !cleaned.is_empty() {
        let fell =
            cleaned.iter().filter(|e| e.cleanup_outcome.as_deref().is_some_and(|o| o.starts_with("fallback"))).count();
        lines.push(String::new());
        lines.push(format!(
            "  cleanup fell back to the raw text in {fell} of {} ({:.0}%)",
            cleaned.len(),
            100.0 * fell as f64 / cleaned.len() as f64
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Local};
    use std::os::unix::fs::PermissionsExt;

    fn d(text: &str, raw: &str, stt: Option<f64>, cleanup: Option<f64>, cleanup_model: Option<&str>) -> Dictation {
        Dictation {
            raw: raw.into(),
            text: text.into(),
            seconds: 1.0,
            model: "m".into(),
            cleanup_model: cleanup_model.map(String::from),
            stt_cost: stt,
            cleanup_cost: cleanup,
            inserted: true,
            ..Default::default()
        }
    }

    fn dict(text: &str) -> Dictation {
        d(text, "um hi", Some(0.001), Some(0.0002), Some("c"))
    }

    fn history(dir: &tempfile::TempDir, size: usize) -> History {
        History::new(dir.path().join("data").join("history.jsonl"), size)
    }

    fn at(day: u32, sec: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, day).unwrap().and_hms_opt(12, 0, sec).unwrap()
    }

    fn texts(h: &History) -> Vec<String> {
        h.load().into_iter().map(|e| e.text).collect()
    }

    fn file_lines(h: &History) -> usize {
        fs::read_to_string(h.path()).unwrap().lines().count()
    }

    #[test]
    fn add_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        let now = Local::now().naive_local();
        let e = h
            .add(&d("Hyvää huomenta.", "öö hyvää huomenta", Some(0.001), Some(0.0002), Some("c")), now)
            .unwrap()
            .unwrap();
        let loaded = h.load();
        assert_eq!(loaded, [e]);
        assert!(loaded[0].cleaned());
        assert!((loaded[0].cost().unwrap() - 0.0012).abs() < 1e-12);
        assert_eq!(loaded[0].when(), now.with_nanosecond_zero());
    }

    trait Whole {
        fn with_nanosecond_zero(self) -> Self;
    }
    impl Whole for NaiveDateTime {
        fn with_nanosecond_zero(self) -> Self {
            use chrono::Timelike;
            self.with_nanosecond(0).unwrap()
        }
    }

    #[test]
    fn file_is_private_also_after_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        h.add(&dict("a"), at(1, 0)).unwrap();
        let mode = |h: &History| fs::metadata(h.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&h), 0o600);
        h.add(&dict("b"), at(1, 1)).unwrap();
        h.resize(1).unwrap();
        assert_eq!(mode(&h), 0o600);
        assert_eq!(texts(&h), ["b"]);
    }

    #[test]
    fn appending_tightens_an_existing_files_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        h.add(&dict("a"), at(1, 0)).unwrap();
        fs::set_permissions(h.path(), fs::Permissions::from_mode(0o644)).unwrap();
        h.add(&dict("b"), at(1, 1)).unwrap();
        let mode = fs::metadata(h.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(texts(&h), ["a", "b"]);
    }

    #[test]
    fn appending_after_an_unterminated_line_keeps_the_new_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        h.add(&dict("a"), at(1, 0)).unwrap();
        let mut f = OpenOptions::new().append(true).open(h.path()).unwrap();
        f.write_all(br#"{"time": "2026-12-01T10:00:00", "text": "cut"#).unwrap();
        h.add(&dict("b"), at(1, 1)).unwrap();
        assert_eq!(texts(&h), ["a", "b"]);
    }

    #[test]
    fn an_unreadable_file_is_an_error_when_deleting() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        let a = h.add(&dict("a"), at(1, 0)).unwrap().unwrap();
        fs::set_permissions(h.path(), fs::Permissions::from_mode(0o000)).unwrap();
        let result = h.delete(&a);
        fs::set_permissions(h.path(), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(result.is_err());
        assert_eq!(texts(&h), ["a"]);
    }

    #[test]
    fn trims_to_size_keeping_newest() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 3);
        for i in 0..5 {
            h.add(&dict(&format!("t{i}")), at(1, i)).unwrap();
        }
        assert_eq!(texts(&h), ["t2", "t3", "t4"]);
        assert_eq!(file_lines(&h), 3);
    }

    #[test]
    fn size_zero_saves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 0);
        assert_eq!(h.add(&dict("x"), at(1, 0)).unwrap(), None);
        assert!(!h.path().exists());
        assert!(h.load().is_empty());
    }

    #[test]
    fn resize_down_trims_and_zero_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        for i in 0..4 {
            h.add(&dict(&format!("t{i}")), at(1, i)).unwrap();
        }
        h.resize(2).unwrap();
        assert_eq!(texts(&h), ["t2", "t3"]);
        assert_eq!(file_lines(&h), 2);
        h.resize(0).unwrap();
        assert!(!h.path().exists());
        h.resize(0).unwrap(); // nothing to delete is fine
    }

    #[test]
    fn delete_one_entry_and_the_last_one_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        let a = h.add(&dict("keep"), at(1, 0)).unwrap().unwrap();
        let b = h.add(&dict("drop"), at(1, 1)).unwrap().unwrap();
        assert!(h.delete(&b).unwrap());
        assert_eq!(h.load(), std::slice::from_ref(&a));
        assert!(!h.delete(&b).unwrap());
        assert!(h.delete(&a).unwrap());
        assert!(!h.path().exists());
    }

    #[test]
    fn delete_and_replace_take_the_newest_match_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        let first = h.add(&dict("same"), at(1, 0)).unwrap().unwrap();
        h.add(&dict("other"), at(1, 1)).unwrap();
        let again = h.add(&dict("same"), at(1, 0)).unwrap().unwrap(); // same time and text
        assert_eq!(first, again);
        let edited = Entry { text: "fixed".into(), ..again.clone() };
        assert!(h.replace(&again, &edited).unwrap());
        assert_eq!(texts(&h), ["same", "other", "fixed"]);
        assert!(h.delete(&again).unwrap());
        assert_eq!(texts(&h), ["other", "fixed"]);
    }

    #[test]
    fn delete_leaves_entries_outside_the_visible_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut big = history(&dir, 10);
        for i in 0..6 {
            big.add(&dict(&format!("t{i}")), at(1, i)).unwrap();
        }
        let small = History::new(big.path().to_path_buf(), 3); // history_size lowered: newest 3 shown
        let shown = small.load();
        assert_eq!(texts(&small), ["t3", "t4", "t5"]);
        let mut small = small;
        assert!(small.delete(&shown[0]).unwrap());
        assert_eq!(texts(&big), ["t0", "t1", "t2", "t4", "t5"]);
    }

    #[test]
    fn corrupt_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        h.add(&dict("good"), at(1, 0)).unwrap();
        let mut f = OpenOptions::new().append(true).open(h.path()).unwrap();
        f.write_all(b"not json\n{\"text\": \"missing fields\"}\n[1, 2]\n\n\xff\xfe broken utf-8\n").unwrap();
        f.write_all(br#"{"time": "yesterday", "text": "t", "raw": "r"}"#).unwrap();
        f.write_all(b"\n").unwrap();
        f.write_all(br#"{"time": "2026-12-01T10:00:00", "text": 5, "raw": "r"}"#).unwrap();
        f.write_all(b"\n").unwrap();
        h.add(&dict("also good"), at(1, 1)).unwrap();
        assert_eq!(texts(&h), ["good", "also good"]);
        assert!(h.cost_on(at(1, 0).date()) > 0.0);
    }

    #[test]
    fn cost_on_counts_only_that_day() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        let today = Local::now().naive_local();
        let yesterday = today - Duration::days(1);
        h.add(&d("a", "a", Some(0.5), None, None), yesterday).unwrap();
        h.add(&dict("b"), today).unwrap();
        h.add(&d("c", "c", None, None, None), today).unwrap();
        assert!((h.cost_on(today.date()) - 0.0012).abs() < 1e-12);
        assert!((h.cost_on(yesterday.date()) - 0.5).abs() < 1e-12);
    }

    #[test]
    fn entry_without_cleanup_is_not_marked_cleaned() {
        let e = Entry::from_dictation(&d("um hi", "um hi", Some(0.001), None, None), at(1, 0));
        assert!(!e.cleaned());
        assert_eq!(e.cost(), Some(0.001));
        let same_text = Entry::from_dictation(&d("um hi", "um hi", Some(0.001), None, Some("c")), at(1, 0));
        assert!(!same_text.cleaned(), "cleanup that changed nothing is not 'cleaned'");
    }

    /// What Python's `json.dumps(asdict(entry), ensure_ascii=False)` wrote for this dictation, but
    /// for U+2028 in the text, which it leaves as it is and this port escapes.
    const PYTHON_LINE: &str = r#"{"time": "2026-12-24T09:05:07", "text": "Hyvää huomenta.\u2028", "raw": "öö hyvää \"huomenta\"\n", "seconds": 3.0, "model": "m/x", "cleanup_model": "c/y", "stt_cost": 0.0012, "cleanup_cost": null, "inserted": true, "queue_s": 0.0, "stt_s": 0.912, "cleanup_s": 0.38, "insert_s": 0.13, "total_s": 1.5, "cleanup_outcome": "changed", "stt_provider": null, "cleanup_provider": "Groq"}"#;

    fn python_dictation() -> Dictation {
        Dictation {
            raw: "öö hyvää \"huomenta\"\n".into(),
            text: "Hyvää huomenta.\u{2028}".into(),
            seconds: 3.0,
            model: "m/x".into(),
            cleanup_model: Some("c/y".into()),
            stt_cost: Some(0.0012),
            inserted: true,
            queue_s: Some(0.0),
            stt_s: Some(0.91234),
            cleanup_s: Some(0.38),
            insert_s: Some(0.13),
            total_s: Some(1.5),
            cleanup_outcome: Some("changed".into()),
            cleanup_provider: Some("Groq".into()),
            ..Default::default()
        }
    }

    #[test]
    fn lines_match_what_python_writes_key_for_key() {
        let when = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap().and_hms_micro_opt(9, 5, 7, 123_456).unwrap();
        let line = to_line(&Entry::from_dictation(&python_dictation(), when)).unwrap();
        assert_eq!(line, PYTHON_LINE);
        // Python's own line (U+2028 unescaped) reads back to the same entry.
        let python_raw = PYTHON_LINE.replace("\\u2028", "\u{2028}");
        assert_eq!(parse_line(python_raw.as_bytes()), parse_line(line.as_bytes()));
        assert_eq!(parse_line(line.as_bytes()).unwrap().stt_s, Some(0.912));
    }

    #[test]
    fn separators_python_splits_lines_on_survive_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        let text = "a\u{2028}b\u{2029}c\u{85}d";
        h.add(&dict(text), at(1, 0)).unwrap();
        h.add(&dict("next"), at(1, 1)).unwrap();
        let file = fs::read_to_string(h.path()).unwrap();
        assert!(!file.contains(['\u{2028}', '\u{2029}', '\u{85}']), "Python's splitlines would cut here");
        assert_eq!(texts(&h), [text, "next"]);
        h.resize(2).unwrap();
        assert_eq!(texts(&h), [text, "next"]);
    }

    #[test]
    fn timings_round_trip_and_old_entries_load_without_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 10);
        let timed = Dictation {
            total_s: Some(1.23456),
            stt_s: Some(0.9),
            cleanup_s: Some(0.2),
            cleanup_outcome: Some("changed".into()),
            cleanup_provider: Some("Groq".into()),
            ..dict("new")
        };
        h.add(&timed, at(1, 0)).unwrap();
        let mut f = OpenOptions::new().append(true).open(h.path()).unwrap();
        f.write_all(br#"{"time": "2026-12-01T10:00:00", "text": "old", "raw": "old", "seconds": 1.0, "model": "m", "cleanup_model": null, "stt_cost": null, "cleanup_cost": null, "inserted": true}"#).unwrap();
        f.write_all(b"\n").unwrap();
        f.write_all(br#"{"time": "2026-12-01T10:00:01", "text": "odd", "raw": "odd", "seconds": 1.0, "model": "m", "cleanup_model": null, "stt_cost": "oops", "cleanup_cost": true, "inserted": true, "total_s": "x", "stt_s": 2, "extra": [1]}"#).unwrap();
        f.write_all(b"\n").unwrap();
        let entries = h.load();
        let [new, old, odd] = &entries[..] else { panic!("{entries:?}") };
        assert_eq!(
            (new.total_s, new.cleanup_outcome.as_deref(), new.cleanup_provider.as_deref()),
            (Some(1.235), Some("changed"), Some("Groq"))
        );
        assert_eq!((old.total_s, old.stt_s, old.cleanup_outcome.clone()), (None, None, None));
        assert_eq!((odd.stt_cost, odd.cleanup_cost, odd.total_s, odd.stt_s), (None, None, None, Some(2.0)));
    }

    #[test]
    fn timings_round_like_python() {
        assert_eq!(round3(1.23456), 1.235);
        assert_eq!(round3(0.0625), 0.062); // an exact tie goes to the even digit
        assert_eq!(round3(2.0005), 2.001); // the double is just above the tie
        assert_eq!(round3(1.0015), 1.002);
        assert_eq!(round3(3.0), 3.0);
    }

    #[test]
    fn timestamps_python_accepts() {
        let t = |s: &str| parse_time(s).map(|t| t.to_string());
        assert_eq!(t("2026-12-24T09:05:07").as_deref(), Some("2026-12-24 09:05:07"));
        assert_eq!(t("2026-12-24T09:05:07.250").as_deref(), Some("2026-12-24 09:05:07.250"));
        assert_eq!(t("2026-12-24 09:05").as_deref(), Some("2026-12-24 09:05:00"));
        assert_eq!(t("2026-12-24T09:05:07+02:00").as_deref(), Some("2026-12-24 09:05:07"));
        assert_eq!(t("2026-12-24T09:05:07Z").as_deref(), Some("2026-12-24 09:05:07"));
        assert_eq!(t("2026-12-24").as_deref(), Some("2026-12-24 00:00:00"));
        assert_eq!(t("20261224t0905").as_deref(), Some("2026-12-24 09:05:00"));
        assert_eq!(t("2026-12-24T09").as_deref(), Some("2026-12-24 09:00:00"));
        for bad in ["yesterday", "", "2026-13-01T00:00:00", "2026-12-24Z", "2026-12-24T09:05:07+garbage"] {
            assert_eq!(t(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_edited_file_is_noticed_on_the_next_add() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 4);
        for t in ["one", "two", "three"] {
            h.add(&dict(t), at(1, 0)).unwrap();
        }
        // Someone else appends two lines; the stat no longer matches, so the next add trims.
        let last = fs::read_to_string(h.path()).unwrap().lines().last().unwrap().to_string();
        let mut f = OpenOptions::new().append(true).open(h.path()).unwrap();
        writeln!(f, "{last}\n{last}").unwrap();
        h.add(&dict("four"), at(1, 1)).unwrap();
        assert_eq!(file_lines(&h), 4);
        assert_eq!(h.load().last().unwrap().text, "four");
    }

    #[test]
    fn a_file_deleted_behind_our_back_starts_a_new_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 2);
        h.add(&dict("a"), at(1, 0)).unwrap();
        h.add(&dict("b"), at(1, 1)).unwrap();
        fs::remove_file(h.path()).unwrap();
        h.add(&dict("c"), at(1, 2)).unwrap();
        h.add(&dict("d"), at(1, 3)).unwrap();
        assert_eq!(texts(&h), ["c", "d"]);
        assert_eq!(file_lines(&h), 2);
    }

    #[test]
    fn a_symlinked_history_stays_a_symlink_when_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("elsewhere.jsonl");
        let link = dir.path().join("history.jsonl");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut h = History::new(link.clone(), 2);
        for t in ["a", "b", "c"] {
            h.add(&dict(t), at(1, 0)).unwrap();
        }
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap().lines().count(), 2);
    }

    #[test]
    fn clear_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = history(&dir, 5);
        h.add(&dict("a"), at(1, 0)).unwrap();
        h.clear().unwrap();
        assert!(!h.path().exists());
        h.clear().unwrap();
        h.add(&dict("b"), at(1, 1)).unwrap();
        assert_eq!(texts(&h), ["b"]);
    }

    #[test]
    fn clear_and_resize_zero_delete_symlink_target_and_keep_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("elsewhere.jsonl");
        let link = dir.path().join("history.jsonl");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut h = History::new(link.clone(), 5);
        h.add(&dict("secret"), at(1, 0)).unwrap();
        assert!(real.exists());
        h.clear().unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(!real.exists(), "target file must be deleted");
        h.clear().unwrap(); // calling again on dangling symlink is ok

        // Re-adding recreates the target through the preserved symlink; resize(0) removes it too.
        h.add(&dict("secret2"), at(1, 1)).unwrap();
        assert!(real.exists());
        h.resize(0).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(!real.exists(), "resize(0) must delete target file");
    }

    fn timed(text: &str, total: f64, stt: f64, cleanup: Option<f64>, outcome: Option<&str>) -> Entry {
        Entry::from_dictation(
            &Dictation {
                model: "stt/a".into(),
                cleanup_model: cleanup.map(|_| "chat/b".into()),
                stt_s: Some(stt),
                cleanup_s: cleanup,
                insert_s: Some(0.1),
                total_s: Some(total),
                cleanup_outcome: outcome.map(String::from),
                cleanup_provider: cleanup.map(|_| "Groq".into()),
                ..d(text, text, Some(0.001), None, None)
            },
            at(1, 0),
        )
    }

    #[test]
    fn stats_reports_stages_models_and_fallback_rate() {
        let entries: Vec<Entry> = (0..4)
            .map(|i| {
                timed(
                    &format!("t{i}"),
                    1.0 + i as f64 / 10.0,
                    0.8,
                    Some(0.3),
                    Some(if i == 0 { "fallback: x" } else { "changed" }),
                )
            })
            .collect();
        let out = stats(&entries);
        assert_eq!(
            out,
            "4 timed dictations  (median / p95 seconds)\n\
             \n\
             \x20 total, end of recording to paste               1.15   1.30   n=4\n\
             \x20 transcription                                  0.80   0.80   n=4\n\
             \x20 cleanup                                        0.30   0.30   n=4\n\
             \x20 paste                                          0.10   0.10   n=4\n\
             \n\
             \x20 cleanup · chat/b @Groq                         0.30   0.30   n=4\n\
             \x20 transcription · stt/a                          0.80   0.80   n=4\n\
             \n\
             \x20 cleanup fell back to the raw text in 1 of 4 (25%)"
        );
    }

    #[test]
    fn stats_without_timings_or_cleanup() {
        assert!(stats(&[]).starts_with("No timings yet"));
        let untimed = Entry::from_dictation(&dict("x"), at(1, 0));
        assert!(stats(std::slice::from_ref(&untimed)).starts_with("No timings yet"));
        let one = timed("a", 2.0, 1.0, None, None);
        let out = stats(&[untimed, one]);
        assert!(out.starts_with("1 timed dictation  (median"));
        assert!(!out.contains("fell back"));
    }

    #[test]
    fn stats_percentages_round_half_to_even_like_python() {
        // 1 of 8 is 12.5%: Python prints 12.
        let entries: Vec<Entry> = (0..8)
            .map(|i| timed("t", 1.0, 0.5, Some(0.2), Some(if i == 0 { "fallback: x" } else { "changed" })))
            .collect();
        assert!(stats(&entries).ends_with("1 of 8 (12%)"));
    }

    #[test]
    fn median_and_p95_pick_the_same_elements_as_python() {
        // n = 11: index round(0.95 * 10) = 10 (the maximum); n = 21: round(19.0) = 19.
        let entries: Vec<Entry> = (1..=11).map(|i| timed("t", i as f64, 0.5, None, None)).collect();
        assert!(stats(&entries).contains("   6.00  11.00   n=11"));
        let entries: Vec<Entry> = (1..=21).map(|i| timed("t", i as f64, 0.5, None, None)).collect();
        assert!(stats(&entries).contains("  11.00  20.00   n=21"));
    }
}
