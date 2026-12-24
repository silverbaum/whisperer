//! Compare STT models on your own recordings: latency, word error rate, cost.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::openrouter::{Remote, SttRequest};
use crate::util::lock;

const RETRIES: u32 = 3;
const AUDIO_EXTS: [&str; 7] = ["wav", "mp3", "m4a", "flac", "ogg", "webm", "aac"];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Sound-event annotations like "[pause]" or "[typing sound]".
/// Look-behind `(?<!\w)` is checked in `strip_event_tags` since `regex` has no look-around.
static EVENT_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[a-z][a-z _-]{1,40}\]").expect("valid regex"));
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+(?:'\w+)*").expect("valid regex"));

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

impl Run {
    fn label(&self) -> String {
        let mut label =
            if self.audio.is_empty() { self.model.clone() } else { format!("{} [{}]", self.model, self.audio) };
        if self.keyterms {
            label.push_str(if self.keyterms_rejected { " +kt(rejected)" } else { " +kt" });
        }
        label
    }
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

fn strip_event_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for m in EVENT_TAG.find_iter(text) {
        let preceded_by_word = text[..m.start()].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
        if preceded_by_word {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        out.push(' ');
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

/// Lowercased words, ignoring punctuation and [sound-event] tags.
pub fn words(text: &str) -> Vec<String> {
    let lowered = strip_event_tags(text).to_lowercase();
    WORD.find_iter(&lowered).map(|m| m.as_str().to_string()).collect()
}

/// Word error rate: word-level edit distance / reference length.
pub fn wer(reference: &str, hypothesis: &str) -> f64 {
    let (ref_words, hyp_words) = (words(reference), words(hypothesis));
    if ref_words.is_empty() {
        return if hyp_words.is_empty() { 0.0 } else { 1.0 };
    }
    let mut prev: Vec<usize> = (0..=hyp_words.len()).collect();
    let mut cur = vec![0; hyp_words.len() + 1];
    for (i, r) in ref_words.iter().enumerate() {
        cur[0] = i + 1;
        for (j, h) in hyp_words.iter().enumerate() {
            let sub = prev[j] + usize::from(r != h);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(sub);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[hyp_words.len()] as f64 / ref_words.len() as f64
}

pub fn collect_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            let Ok(entries) = fs::read_dir(p) else { continue };
            let mut dir_files: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|f| {
                    f.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| AUDIO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
                })
                .collect();
            dir_files.sort();
            out.extend(dir_files);
        } else if p.exists() {
            out.push(p.clone());
        }
    }
    out
}

/// Every file with every model and variant, in that order. `sleep` waits between retries.
pub fn run_bench(
    remote: &dyn Remote,
    files: &[PathBuf],
    models: &[String],
    opts: &BenchOptions,
    sleep: &(dyn Fn(Duration) + Sync),
) -> std::io::Result<Vec<Run>> {
    let hinted = !opts.keyterms.is_empty() || opts.prompt.as_deref().is_some_and(|p| !p.is_empty());
    let default_shape = [("wav".to_string(), false)];
    let shapes: &[(String, bool)] = if opts.audio_variants.is_empty() { &default_shape } else { &opts.audio_variants };
    let hint_modes: &[bool] = if opts.keyterms_ab && hinted { &[false, true] } else { &[hinted] };
    let multi_variants = !opts.audio_variants.is_empty() && shapes.len() > 1;

    let mut tasks = Vec::with_capacity(files.len() * models.len() * hint_modes.len() * shapes.len());
    for file in files {
        for model in models {
            for &use_hints in hint_modes {
                for (fmt, trim) in shapes {
                    tasks.push((file.as_path(), model.as_str(), use_hints, (fmt.as_str(), *trim)));
                }
            }
        }
    }
    if tasks.is_empty() {
        return Ok(Vec::new());
    }

    let workers = opts.workers.max(1).min(tasks.len());
    if workers == 1 {
        return tasks
            .into_iter()
            .map(|(file, model, use_hints, shape)| {
                run_one(remote, file, model, use_hints, shape, multi_variants, opts, sleep)
            })
            .collect();
    }

    let next = AtomicUsize::new(0);
    let slots: Mutex<Vec<Option<io::Result<Run>>>> = Mutex::new((0..tasks.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            let tasks = &tasks;
            let slots = &slots;
            scope.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(file, model, use_hints, shape)) = tasks.get(i) else { break };
                    let res = run_one(remote, file, model, use_hints, shape, multi_variants, opts, sleep);
                    lock(slots)[i] = Some(res);
                }
            });
        }
    });

    lock(&slots)
        .drain(..)
        .map(|slot| slot.unwrap_or_else(|| Err(io::Error::other("bench worker did not produce a result"))))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn run_one(
    remote: &dyn Remote,
    file: &Path,
    model: &str,
    use_hints: bool,
    shape: (&str, bool),
    multi_variants: bool,
    opts: &BenchOptions,
    sleep: &(dyn Fn(Duration) + Sync),
) -> io::Result<Run> {
    let mut audio = fs::read(file)?;
    let mut audio_format = file.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let mut name = String::new();
    if audio_format == "wav" && (multi_variants || shape != ("wav", false)) {
        let prepared = crate::audio::prepare(&audio, shape.0, shape.1)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        audio = prepared.data;
        audio_format = prepared.format.to_string();
        name = if shape.1 { format!("{}+trim", shape.0) } else { shape.0.to_string() };
    }

    let req = SttRequest {
        model: model.to_string(),
        audio_format,
        language: opts.language.clone(),
        keyterms: if use_hints { opts.keyterms.clone() } else { Vec::new() },
        prompt: if use_hints { opts.prompt.clone() } else { None },
        data_policy: opts.data_policy.clone(),
        timeout: REQUEST_TIMEOUT,
    };

    let upload_kb = Some(audio.len() as f64 / 1024.0);
    let mut elapsed = 0.0; // request time over all attempts (our own backoff sleeps excluded)
    let mut attempt = 0;
    let res = loop {
        let t0 = Instant::now();
        match remote.transcribe(&audio, &req) {
            Ok(transcript) => {
                elapsed += t0.elapsed().as_secs_f64();
                break transcript;
            }
            Err(e) => {
                elapsed += t0.elapsed().as_secs_f64();
                // 402 = credit reservation for in-flight requests, 429 = rate limit
                if matches!(e.status, Some(402 | 429)) && attempt < RETRIES {
                    sleep(Duration::from_secs(2u64 << attempt));
                    attempt += 1;
                    continue;
                }
                return Ok(Run {
                    file: file.to_path_buf(),
                    model: model.to_string(),
                    keyterms: use_hints,
                    seconds: elapsed,
                    error: e.to_string(),
                    audio: name,
                    upload_kb,
                    ..Run::default()
                });
            }
        }
    };

    let ref_path = reference_path(file);
    let run_wer = match fs::read_to_string(&ref_path) {
        Ok(ref_text) => Some(wer(&ref_text, &res.text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let cost = if res.usage.is_empty() { None } else { res.cost() };
    Ok(Run {
        file: file.to_path_buf(),
        model: model.to_string(),
        keyterms: use_hints,
        seconds: elapsed,
        text: res.text,
        error: String::new(),
        wer: run_wer,
        cost,
        keyterms_rejected: res.keyterms_dropped,
        audio: name,
        upload_kb,
    })
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 { sorted[mid] } else { (sorted[mid - 1] + sorted[mid]) / 2.0 }
}

fn fmt_pct(x: f64) -> String {
    format!("{:.1}%", x * 100.0)
}

pub fn report(runs: &[Run]) -> String {
    let mut lines = Vec::new();
    let mut files: Vec<&Path> = Vec::new();
    for r in runs {
        if !files.contains(&r.file.as_path()) {
            files.push(&r.file);
        }
    }
    for file in files {
        let name = file.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        lines.push(format!("\n## {name}"));
        if let Ok(ref_text) = fs::read_to_string(reference_path(file)) {
            lines.push(format!("   reference: {}", ref_text.trim()));
        }
        for r in runs.iter().filter(|r| r.file == file) {
            let mut stats = format!("{:5.2}s", r.seconds);
            if let Some(w) = r.wer {
                let pct = fmt_pct(w);
                stats.push_str(&format!("  WER {pct:>6}"));
            }
            lines.push(format!("   {:<44} {stats}", r.label()));
            if r.error.is_empty() {
                lines.push(format!("      {}", r.text));
            } else {
                lines.push(format!("      ERROR: {}", r.error));
            }
        }
    }

    lines.push("\n## Summary".to_string());
    let header = format!(
        "   {:<44} {:>5} {:>9} {:>9} {:>10} {:>10}",
        "model", "ok", "median s", "mean WER", "cost $", "upload KB"
    );
    let rule = format!("   {}", "-".repeat(header.chars().count() - 3));
    lines.push(header);
    lines.push(rule);

    let mut labels: Vec<String> = Vec::new();
    for r in runs {
        let key = r.label().replace(" +kt(rejected)", " +kt");
        if !labels.contains(&key) {
            labels.push(key);
        }
    }
    for label in labels {
        let group: Vec<&Run> = runs.iter().filter(|r| r.label().replace(" +kt(rejected)", " +kt") == label).collect();
        let ok: Vec<&Run> = group.iter().copied().filter(|r| r.error.is_empty()).collect();
        let med = if ok.is_empty() {
            "-".to_string()
        } else {
            let secs: Vec<f64> = ok.iter().map(|r| r.seconds).collect();
            format!("{:.2}", median(&secs))
        };
        let wers: Vec<f64> = ok.iter().filter_map(|r| r.wer).collect();
        let mw = if wers.is_empty() { "-".to_string() } else { fmt_pct(wers.iter().sum::<f64>() / wers.len() as f64) };
        let costs: Vec<f64> = ok.iter().filter_map(|r| r.cost).collect();
        let cost = if costs.is_empty() { "-".to_string() } else { format!("{:.5}", costs.iter().sum::<f64>()) };
        let kbs: Vec<f64> = group.iter().filter_map(|r| r.upload_kb).collect();
        let size = if kbs.is_empty() { "-".to_string() } else { format!("{:.0}", kbs.iter().sum::<f64>()) };
        lines.push(format!("   {label:<44} {:>2}/{:<2} {med:>9} {mw:>9} {cost:>10} {size:>10}", ok.len(), group.len()));
    }

    if runs.iter().any(|r| r.keyterms_rejected) {
        lines.push("\n   +kt(rejected): provider refused keyterms/prompt, result is without them.".to_string());
    }
    if !runs.iter().any(|r| r.wer.is_some()) {
        lines.push("\n   No WER: add a reference transcript next to each clip (clip.wav -> clip.txt).".to_string());
    }
    lines.join("\n")
}

/// clip.wav -> clip.txt
pub fn reference_path(clip: &Path) -> PathBuf {
    clip.with_extension("txt")
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Barrier;

    use crate::openrouter::{ApiError, Transcript, Usage};

    use super::*;

    fn base_opts() -> BenchOptions {
        BenchOptions {
            language: None,
            keyterms: Vec::new(),
            prompt: None,
            keyterms_ab: false,
            data_policy: "zdr".into(),
            workers: 1,
            audio_variants: Vec::new(),
        }
    }

    struct FakeRemote<F>(F);

    impl<F> FakeRemote<F>
    where
        F: Fn(&[u8], &SttRequest) -> Result<Transcript, ApiError> + Send + Sync,
    {
        fn new(f: F) -> Self {
            FakeRemote(f)
        }
    }

    impl<F> Remote for FakeRemote<F>
    where
        F: Fn(&[u8], &SttRequest) -> Result<Transcript, ApiError> + Send + Sync,
    {
        fn transcribe(&self, audio: &[u8], req: &SttRequest) -> Result<Transcript, ApiError> {
            (self.0)(audio, req)
        }
    }

    #[test]
    fn words_normalises_punctuation_contractions_utf8_and_event_tags() {
        assert_eq!(words("Hello, world!"), vec!["hello", "world"]);
        assert_eq!(words("Don't stop [pause] now [typing sound]."), vec!["don't", "stop", "now"]);
        let long_ok = format!("[a{}]", "b".repeat(40));
        let long_too_big = format!("[a{}]", "b".repeat(41));
        assert_eq!(
            words(&format!("foo[pause] bar[cough][sigh] [a] [Pause] {long_ok} {long_too_big}")),
            vec!["foo", "pause", "bar", "cough", "a", "pause", &format!("a{}", "b".repeat(41))]
        );
        assert_eq!(words("Ääni [pause] öljy_123 O'Connor's"), vec!["ääni", "öljy_123", "o'connor's"]);
        assert_eq!(words("([pause]) _[pause] 1[pause] ä[pause]"), vec!["_", "pause", "1", "pause", "ä", "pause"]);
        assert!(words("").is_empty());
    }

    #[test]
    fn wer_cases() {
        assert_eq!(wer("", ""), 0.0);
        assert_eq!(wer("", "hi"), 1.0);
        assert_eq!(wer("hi", ""), 1.0);
        assert_eq!(wer("Hello, world!", "hello [pause] world"), 0.0);
        assert!((wer("one two three", "one four three") - 1.0 / 3.0).abs() < 1e-12);
        assert_eq!(wer("one", "two three"), 2.0);
        assert!((wer("Ääni kuuluu hyvin", "ääni kuuluu") - 1.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn collect_files_filters_sorts_and_preserves_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["b.mp3", "a.WAV", "c.flac", "d.ogg", "e.m4a", "f.webm", "g.aac", "notes.txt", ".wav"] {
            fs::write(dir.path().join(name), b"x").expect("write");
        }
        let extra = dir.path().join("explicit.custom");
        fs::write(&extra, b"x").expect("write");
        let missing = dir.path().join("does-not-exist.wav");

        let collected = collect_files(&[extra.clone(), missing, dir.path().to_path_buf()]);
        let names: Vec<String> =
            collected.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["explicit.custom", "a.WAV", "b.mp3", "c.flac", "d.ogg", "e.m4a", "f.webm", "g.aac"]);
    }

    #[test]
    fn run_bench_records_request_fields_wer_and_upload_kb() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clip1 = dir.path().join("one.wav");
        let clip2 = dir.path().join("two.mp3");
        fs::write(&clip1, vec![0u8; 2048]).expect("write");
        fs::write(reference_path(&clip1), "Ääni kuuluu hyvin\n").expect("write");
        fs::write(&clip2, vec![0u8; 512]).expect("write");

        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let remote = FakeRemote::new(move |_audio, req| {
            lock(&seen_clone).push(req.clone());
            Ok(Transcript {
                text: if req.audio_format == "wav" { "ääni kuuluu".into() } else { "second".into() },
                usage: Usage::new(),
                keyterms_dropped: req.model == "m2",
                provider: None,
            })
        });
        let mut opts = base_opts();
        opts.language = Some("fi".into());
        opts.keyterms = vec!["Whisperer".into()];
        opts.prompt = Some("Finnish".into());

        let runs = run_bench(&remote, &[clip1.clone(), clip2.clone()], &["m1".into(), "m2".into()], &opts, &|_| {
            panic!("unexpected sleep")
        })
        .expect("run_bench");

        assert_eq!(runs.len(), 4);
        assert_eq!(runs[0].file, clip1);
        assert_eq!(runs[0].model, "m1");
        assert!(runs[0].keyterms);
        assert!(!runs[0].keyterms_rejected);
        assert_eq!(runs[0].upload_kb, Some(2.0));
        assert!((runs[0].wer.unwrap() - 1.0 / 3.0).abs() < 1e-12);
        assert_eq!(runs[0].audio, "");

        assert_eq!(runs[1].model, "m2");
        assert!(runs[1].keyterms_rejected);

        assert_eq!(runs[2].file, clip2);
        assert_eq!(runs[2].wer, None);
        assert_eq!(runs[2].upload_kb, Some(0.5));

        let reqs = lock(&seen).clone();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[0].audio_format, "wav");
        assert_eq!(reqs[0].language.as_deref(), Some("fi"));
        assert_eq!(reqs[0].keyterms, vec!["Whisperer"]);
        assert_eq!(reqs[0].prompt.as_deref(), Some("Finnish"));
        assert_eq!(reqs[0].data_policy, "zdr");
        assert_eq!(reqs[0].timeout, REQUEST_TIMEOUT);
        assert_eq!(reqs[2].audio_format, "mp3");
    }

    #[test]
    fn run_bench_keyterms_ab_and_empty_hints() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clip = dir.path().join("clip.wav");
        fs::write(&clip, b"data").expect("write");

        let reqs: Mutex<Vec<SttRequest>> = Mutex::new(Vec::new());
        let seen = std::sync::Arc::new(reqs);
        let seen_clone = seen.clone();
        let remote = FakeRemote::new(move |_audio, req| {
            lock(&seen_clone).push(req.clone());
            Ok(Transcript { text: "ok".into(), ..Transcript::default() })
        });

        let mut opts = base_opts();
        opts.keyterms = vec!["Term".into()];
        opts.prompt = Some("Hint".into());
        opts.keyterms_ab = true;
        let runs = run_bench(&remote, std::slice::from_ref(&clip), &["m1".into()], &opts, &|_| {}).expect("run_bench");
        assert_eq!(runs.len(), 2);
        assert!(!runs[0].keyterms);
        assert!(runs[1].keyterms);
        let captured = lock(&seen).clone();
        assert!(captured[0].keyterms.is_empty() && captured[0].prompt.is_none());
        assert_eq!(captured[1].keyterms, vec!["Term"]);
        assert_eq!(captured[1].prompt.as_deref(), Some("Hint"));
        assert_eq!(captured[1].timeout, REQUEST_TIMEOUT);

        // keyterms_ab with no hints (or empty prompt) runs once with keyterms=false.
        opts.keyterms.clear();
        opts.prompt = Some(String::new());
        let runs = run_bench(&remote, &[clip], &["m1".into()], &opts, &|_| {}).expect("run_bench");
        assert_eq!(runs.len(), 1);
        assert!(!runs[0].keyterms);
    }

    #[test]
    fn run_bench_retries_402_and_429_and_excludes_backoff_from_latency() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clip = dir.path().join("clip.wav");
        fs::write(&clip, vec![0u8; 1024]).expect("write");

        let replies = Mutex::new(VecDeque::from([
            Err(ApiError::http(402, "HTTP 402: credit reserved")),
            Err(ApiError::http(429, "HTTP 429: rate limit")),
            Err(ApiError::http(402, "HTTP 402: credit reserved")),
            Ok(Transcript { text: "finally".into(), ..Transcript::default() }),
        ]));
        let remote = FakeRemote::new(move |_, _| lock(&replies).pop_front().expect("reply"));
        let sleeps = Mutex::new(Vec::new());
        let runs = run_bench(&remote, std::slice::from_ref(&clip), &["m1".into()], &base_opts(), &|d| {
            lock(&sleeps).push(d);
            std::thread::sleep(Duration::from_millis(20));
        })
        .expect("run_bench");

        assert_eq!(runs[0].text, "finally");
        assert!(runs[0].error.is_empty());
        assert_eq!(*lock(&sleeps), vec![Duration::from_secs(2), Duration::from_secs(4), Duration::from_secs(8)]);
        // Three 20 ms backoff sleeps (60 ms total) must not appear in request latency.
        assert!(runs[0].seconds < 0.05, "elapsed {} included backoff sleep", runs[0].seconds);

        // Exhausting all 3 retries returns the last error after 4 attempts.
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let always_429 = FakeRemote::new(move |_, _| {
            calls_clone.fetch_add(1, Ordering::Relaxed);
            Err(ApiError::http(429, "HTTP 429: still busy"))
        });
        let sleeps = Mutex::new(Vec::new());
        let runs = run_bench(&always_429, std::slice::from_ref(&clip), &["m1".into()], &base_opts(), &|d| {
            lock(&sleeps).push(d)
        })
        .expect("run_bench");
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        assert_eq!(runs[0].error, "HTTP 429: still busy");
        assert_eq!(runs[0].upload_kb, Some(1.0));
        assert_eq!(*lock(&sleeps), vec![Duration::from_secs(2), Duration::from_secs(4), Duration::from_secs(8)]);

        // Non-retryable HTTP and transport errors do not sleep or retry.
        for err in [ApiError::http(500, "HTTP 500: server error"), ApiError::new("request failed: timed out")] {
            let attempts = std::sync::Arc::new(AtomicUsize::new(0));
            let attempts_clone = attempts.clone();
            let err_msg = err.message.clone();
            let remote = FakeRemote::new(move |_, _| {
                attempts_clone.fetch_add(1, Ordering::Relaxed);
                Err(err.clone())
            });
            let runs = run_bench(&remote, std::slice::from_ref(&clip), &["m1".into()], &base_opts(), &|_| {
                panic!("should not retry")
            })
            .expect("run_bench");
            assert_eq!(attempts.load(Ordering::Relaxed), 1);
            assert_eq!(runs[0].error, err_msg);
        }
    }

    #[test]
    fn run_bench_preserves_order_with_multiple_workers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let f1 = dir.path().join("a.wav");
        let f2 = dir.path().join("b.wav");
        fs::write(&f1, b"1").expect("write");
        fs::write(&f2, b"2").expect("write");

        // Barrier proves at least two workers run in parallel, and reversing completion order
        // proves output still follows (file, model) order.
        let barrier = Barrier::new(2);
        let entered = AtomicUsize::new(0);
        let remote = FakeRemote::new(move |audio, req| {
            if entered.fetch_add(1, Ordering::SeqCst) < 2 {
                barrier.wait();
            }
            if req.model == "m1" {
                std::thread::sleep(Duration::from_millis(15));
            }
            Ok(Transcript {
                text: format!("{}:{}", String::from_utf8_lossy(audio), req.model),
                ..Transcript::default()
            })
        });

        let mut opts = base_opts();
        opts.workers = 3;
        let models = vec!["m1".into(), "m2".into(), "m3".into()];
        let runs = run_bench(&remote, &[f1.clone(), f2.clone()], &models, &opts, &|_| {}).expect("run_bench");
        let got: Vec<(&Path, &str, &str)> =
            runs.iter().map(|r| (r.file.as_path(), r.model.as_str(), r.text.as_str())).collect();
        assert_eq!(
            got,
            vec![
                (f1.as_path(), "m1", "1:m1"),
                (f1.as_path(), "m2", "1:m2"),
                (f1.as_path(), "m3", "1:m3"),
                (f2.as_path(), "m1", "2:m1"),
                (f2.as_path(), "m2", "2:m2"),
                (f2.as_path(), "m3", "2:m3"),
            ]
        );
    }

    #[test]
    fn run_bench_non_wav_and_default_wav_variant_skip_audio_prepare() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mp3 = dir.path().join("clip.mp3");
        let wav = dir.path().join("clip.wav");
        fs::write(&mp3, b"mp3bytes").expect("write");
        fs::write(&wav, b"raw-wav-bytes").expect("write");

        let remote = FakeRemote::new(|audio, req| {
            let expected: &[u8] = if req.audio_format == "mp3" { b"mp3bytes" } else { b"raw-wav-bytes" };
            assert_eq!(audio, expected);
            Ok(Transcript { text: req.audio_format.clone(), ..Transcript::default() })
        });
        let mut opts = base_opts();
        opts.audio_variants = vec![("flac".into(), true)];
        let runs = run_bench(&remote, &[mp3], &["m1".into()], &opts, &|_| {}).expect("run_bench");
        assert_eq!(runs[0].audio, "");
        assert_eq!(runs[0].text, "mp3");

        // A single default ("wav", false) variant also uploads WAV untouched.
        opts.audio_variants = vec![("wav".into(), false)];
        opts.workers = 0; // clamped to 1
        let runs = run_bench(&remote, &[wav], &["m1".into()], &opts, &|_| {}).expect("run_bench");
        assert_eq!(runs[0].audio, "");
        assert_eq!(runs[0].text, "wav");

        // Empty inputs succeed; missing file returns io::Error.
        assert!(run_bench(&remote, &[], &["m1".into()], &opts, &|_| {}).expect("empty files").is_empty());
        let missing = dir.path().join("missing.wav");
        assert!(run_bench(&remote, &[missing], &["m1".into()], &opts, &|_| {}).is_err());
    }

    #[test]
    #[ignore = "needs audio"]
    fn run_bench_audio_variants_use_prepare() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clip = dir.path().join("clip.wav");
        // Minimal 16-bit mono 16 kHz WAV with 1600 samples of silence.
        let data_len: u32 = 3200;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&32000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(44 + data_len as usize, 0);
        fs::write(&clip, &wav).expect("write");

        let remote =
            FakeRemote::new(|_, req| Ok(Transcript { text: req.audio_format.clone(), ..Transcript::default() }));
        let mut opts = base_opts();
        opts.audio_variants = vec![("wav".into(), false), ("flac".into(), true)];
        let runs = run_bench(&remote, &[clip], &["m1".into()], &opts, &|_| {}).expect("run_bench");
        assert_eq!(runs[0].audio, "wav");
        assert_eq!(runs[0].text, "wav");
        assert_eq!(runs[1].audio, "flac+trim");
        assert_eq!(runs[1].text, "flac");
    }

    #[test]
    #[ignore = "needs openrouter"]
    fn run_bench_populates_cost_from_usage() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clip = dir.path().join("clip.wav");
        fs::write(&clip, b"wav").expect("write");

        let remote = FakeRemote::new(|_, _| {
            let mut usage = Usage::new();
            usage.insert("cost".into(), serde_json::json!(0.00123));
            Ok(Transcript { text: "ok".into(), usage, ..Transcript::default() })
        });
        let runs = run_bench(&remote, &[clip], &["m1".into()], &base_opts(), &|_| {}).expect("run_bench");
        assert_eq!(runs[0].cost, Some(0.00123));
    }

    #[test]
    fn report_matches_python_layout_exact() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clip1 = dir.path().join("clip1.wav");
        let clip2 = dir.path().join("clip2.wav");
        fs::write(reference_path(&clip1), "  hello world \n").expect("write");

        let runs = vec![
            Run {
                file: clip1.clone(),
                model: "microsoft/mai-transcribe-2.5".into(),
                keyterms: true,
                seconds: 1.234,
                text: "hello world".into(),
                error: String::new(),
                wer: Some(0.0),
                cost: Some(0.00123),
                keyterms_rejected: false,
                audio: "flac".into(),
                upload_kb: Some(12.5),
            },
            Run {
                file: clip1,
                model: "openai/whisper-large-v3-turbo".into(),
                keyterms: true,
                seconds: 0.85,
                text: "hello word".into(),
                error: String::new(),
                wer: Some(0.5),
                cost: Some(0.0005),
                keyterms_rejected: true,
                audio: "flac".into(),
                upload_kb: Some(13.5),
            },
            Run {
                file: clip2.clone(),
                model: "microsoft/mai-transcribe-2.5".into(),
                keyterms: true,
                seconds: 2.0,
                text: String::new(),
                error: "HTTP 500: boom".into(),
                wer: None,
                cost: None,
                keyterms_rejected: false,
                audio: "flac".into(),
                upload_kb: Some(10.0),
            },
            Run {
                file: clip2,
                model: "openai/whisper-large-v3-turbo".into(),
                keyterms: true,
                seconds: 1.15,
                text: "hi".into(),
                error: String::new(),
                wer: Some(0.25),
                cost: Some(0.0005),
                keyterms_rejected: false,
                audio: "flac".into(),
                upload_kb: Some(10.0),
            },
        ];

        let expected = "\n## clip1.wav\n   reference: hello world\n   microsoft/mai-transcribe-2.5 [flac] +kt       1.23s  WER   0.0%\n      hello world\n   openai/whisper-large-v3-turbo [flac] +kt(rejected)  0.85s  WER  50.0%\n      hello word\n\n## clip2.wav\n   microsoft/mai-transcribe-2.5 [flac] +kt       2.00s\n      ERROR: HTTP 500: boom\n   openai/whisper-large-v3-turbo [flac] +kt      1.15s  WER  25.0%\n      hi\n\n## Summary\n   model                                           ok  median s  mean WER     cost $  upload KB\n   --------------------------------------------------------------------------------------------\n   microsoft/mai-transcribe-2.5 [flac] +kt       1/2       1.23      0.0%    0.00123         22\n   openai/whisper-large-v3-turbo [flac] +kt      2/2       1.00     37.5%    0.00100         24\n\n   +kt(rejected): provider refused keyterms/prompt, result is without them.";
        assert_eq!(report(&runs), expected);
    }

    #[test]
    fn report_empty_all_failed_and_unicode_alignment() {
        let empty_expected = "\n## Summary\n   model                                           ok  median s  mean WER     cost $  upload KB\n   --------------------------------------------------------------------------------------------\n\n   No WER: add a reference transcript next to each clip (clip.wav -> clip.txt).";
        assert_eq!(report(&[]), empty_expected);

        let dir = tempfile::tempdir().expect("tempdir");
        let clip = dir.path().join("c.wav");
        let runs = vec![Run {
            file: clip,
            model: "malli/ääkkönen".into(),
            keyterms: false,
            seconds: 0.5,
            error: "timeout".into(),
            upload_kb: Some(4.2),
            ..Run::default()
        }];
        let out = report(&runs);
        // Python aligns by character count (len), not byte length.
        let summary_row = out.lines().find(|l| l.contains("malli/ääkkönen") && l.contains("0/1")).expect("summary row");
        assert_eq!(summary_row.chars().count(), 95);
        assert!(out.contains(" 0/1          -         -          -          4"));
        assert!(out.contains("No WER: add a reference transcript next to each clip (clip.wav -> clip.txt)."));

        // Zero cost / zero KB render as numbers (not "-"), and odd-count median picks the middle value.
        let zero_runs = vec![
            Run {
                file: dir.path().join("a.wav"),
                model: "free/model".into(),
                seconds: 3.0,
                text: "a".into(),
                cost: Some(0.0),
                upload_kb: Some(0.0),
                ..Run::default()
            },
            Run {
                file: dir.path().join("b.wav"),
                model: "free/model".into(),
                seconds: 1.0,
                text: "b".into(),
                cost: Some(0.0),
                upload_kb: Some(0.0),
                ..Run::default()
            },
            Run {
                file: dir.path().join("c.wav"),
                model: "free/model".into(),
                seconds: 2.0,
                text: "c".into(),
                cost: Some(0.0),
                upload_kb: Some(0.0),
                ..Run::default()
            },
        ];
        let zero_out = report(&zero_runs);
        assert!(zero_out.contains(" 3/3       2.00         -    0.00000          0"));
    }
}
