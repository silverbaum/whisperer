//! Chunk transcription pipeline: one worker thread, diarized STT per chunk.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use super::chunker::Chunk;
use super::speakers::words;
use super::store::{self, ChunkStatus, Meeting};
use super::{Chunks, Side, channels};
use crate::openrouter::{DiarizeRequest, Remote, Segment, Usage, usage_cost};
use crate::util::{guarded, lock};

/// The meeting while several threads work on it.
pub type SharedMeeting = Arc<Mutex<Meeting>>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub done: usize,
    pub pending: usize,
    pub failed: usize,
    /// The last segment of the latest transcribed chunk.
    pub last_text: Option<String>,
    pub last_age_s: Option<f64>,
    /// The end of the latest transcribed chunk, on one line.
    pub excerpt: Option<String>,
    /// Chunks that could not even be saved (their audio is gone).
    pub lost: usize,
    /// Why the last of them couldn't.
    pub lost_error: Option<String>,
    /// The latest failure to save anything, whether or not it was made good since.
    pub error: Option<String>,
    /// How many there have been: a higher count is a new failure, also with the same text.
    pub errors: u64,
    pub keyterms_refused: bool,
}

/// The last words of `text`, on one line.
fn end(text: &str, limit: usize) -> String {
    let text = words(text).collect::<Vec<_>>().join(" ");
    let len = text.chars().count();
    if len <= limit {
        return text;
    }
    // The cut may be in the middle of a word: drop the first one.
    let tail: String = text.chars().skip(len - limit).collect();
    tail.split_once(' ').map_or_else(|| tail.clone(), |(_, rest)| rest.to_owned())
}

enum Outcome {
    Done { segments: Vec<Segment>, usage: Usage, sides: BTreeMap<i64, Side> },
    Failed(String),
}

/// What the status shows. Locked after the meeting where both are needed.
struct State {
    /// Also what the next chunk is sent with: refused key terms are taken out of it.
    request: DiarizeRequest,
    keyterms_refused: bool,
    segments: Chunks,
    last_text: Option<String>,
    excerpt: Option<String>,
    last_done: Option<Instant>,
    lost: usize,
    lost_error: Option<String>,
    error: Option<String>,
    errors: u64,
    /// Why the open chunk can't be saved, while that is so.
    checkpoint_error: Option<String>,
}

impl State {
    fn fail(&mut self, error: String) {
        self.errors += 1;
        self.error = Some(error);
    }
}

struct Shared {
    meeting: SharedMeeting,
    remote: Arc<dyn Remote>,
    state: Mutex<State>,
    /// One chunk is saved at a time; holds the newest chunk that was submitted. Taken before the
    /// meeting's lock.
    newest: Mutex<i64>,
    /// The meeting is being discarded: nothing is written any more. Changed and read under the
    /// meeting's lock.
    abandoned: AtomicBool,
}

impl Shared {
    fn run(&self, queue: mpsc::Receiver<i64>) {
        for index in queue {
            if self.abandoned.load(Ordering::SeqCst) {
                return;
            }
            // Never let one chunk kill the worker.
            let outcome =
                guarded(|| self.process(index)).unwrap_or_else(|panic| Outcome::Failed(format!("panic: {panic}")));
            // Only once: when the bookkeeping fails (disk full, folder gone) the result, which is
            // paid for, is still in memory, and the next save writes it.
            let error = match guarded(|| self.finish(index, outcome)) {
                Ok(Ok(())) => continue,
                Ok(Err(e)) => format!("I/O error: {e}"),
                Err(panic) => format!("panic: {panic}"),
            };
            lock(&self.state).fail(error);
        }
    }

    /// Transcribe the chunk's part; `finish` records what came of it.
    fn process(&self, index: i64) -> Outcome {
        // The files are read without the lock: capture threads need it for `submit`.
        let (audio, levels, expected) = {
            let meeting = lock(&self.meeting);
            let expected =
                meeting.chunks.iter().find(|c| c.index == index && c.status != ChunkStatus::Open).map(|c| c.duration_s);
            (meeting.chunk_path(index), meeting.levels_path(index), expected)
        };
        let Some(audio) = store::read_audio(&audio) else {
            return Outcome::Failed("chunk audio missing or unreadable".into());
        };
        // An atomic replacement can fail after meta.json has recorded the final duration.
        // Keep the shorter checkpoint for recovery, but never submit it as the full chunk.
        if let Some(seconds) = expected
            && let Ok(reader) = claxon::FlacReader::new(audio.as_slice())
            && let Some(samples) = reader.streaminfo().samples
            && samples < (seconds * f64::from(reader.streaminfo().sample_rate)).round() as u64
        {
            return Outcome::Failed("saved audio is shorter than the recorded chunk".into());
        }
        let request = lock(&self.state).request.clone();
        let result = match self.remote.transcribe_diarized(&audio, &request) {
            Ok(result) => result,
            Err(e) => return Outcome::Failed(e.to_string()),
        };
        if result.keyterms_dropped {
            // Don't pay for a refused request with every chunk.
            let mut state = lock(&self.state);
            state.request.keyterms.clear();
            state.keyterms_refused = true;
        }
        let levels = store::read_levels(&levels);
        let (segments, sides) = channels::attribute(result.segments, levels.as_ref());
        Outcome::Done { segments, usage: result.usage, sides }
    }

    /// Record the result in the meeting (and its raw transcript), then in meta.json.
    fn finish(&self, index: i64, outcome: Outcome) -> io::Result<()> {
        let mut meeting = lock(&self.meeting);
        if self.abandoned.load(Ordering::SeqCst) {
            return Ok(()); // writing would bring the folder back
        }
        let mut state = lock(&self.state);
        let line = match outcome {
            Outcome::Failed(error) => {
                if let Some(meta) = meeting.chunks.iter_mut().find(|c| c.index == index) {
                    meta.status = ChunkStatus::Failed;
                    meta.segments.clear();
                    meta.sides.clear();
                    meta.error = Some(error.clone());
                }
                format!("[c{index} GAP] {error}\n")
            }
            Outcome::Done { segments, usage, sides } => {
                if let Some(meta) = meeting.chunks.iter_mut().find(|c| c.index == index) {
                    meta.status = ChunkStatus::Done;
                    meta.error = None;
                    meta.segments = segments.clone();
                    meta.sides = sides;
                }
                if let Some(cost) = usage_cost(&usage) {
                    meeting.cost_stt += cost;
                }
                state.last_text = segments.last().map(|s| s.text.clone());
                if !segments.is_empty() {
                    let all = segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ");
                    state.excerpt = Some(end(&all, 240));
                }
                state.last_done = Some(Instant::now());
                let line = segments.iter().map(|s| format!("[c{index} sp{}] {}\n", s.speaker, s.text)).collect();
                state.segments.insert(index, segments);
                line
            }
        };
        let mut raw =
            std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(meeting.raw_transcript_path())?;
        raw.write_all(line.as_bytes())?;
        store::save_meta(&meeting)
    }
}

pub struct Pipeline {
    shared: Arc<Shared>,
    /// None once joined.
    queue: Mutex<Option<mpsc::Sender<i64>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Pipeline {
    /// `request` has the model, language, key terms and data policy for every chunk.
    pub fn new(meeting: SharedMeeting, remote: Arc<dyn Remote>, request: DiarizeRequest) -> Self {
        let state = State {
            request,
            keyterms_refused: false,
            segments: Chunks::new(),
            last_text: None,
            excerpt: None,
            last_done: None,
            lost: 0,
            lost_error: None,
            error: None,
            errors: 0,
            checkpoint_error: None,
        };
        let shared = Arc::new(Shared {
            meeting,
            remote,
            state: Mutex::new(state),
            newest: Mutex::new(0),
            abandoned: AtomicBool::new(false),
        });
        let (sender, receiver) = mpsc::channel();
        let worker = shared.clone();
        let spawned =
            std::thread::Builder::new().name("whisperer-meeting-stt".into()).spawn(move || worker.run(receiver));
        match spawned {
            Ok(handle) => Pipeline { shared, queue: Mutex::new(Some(sender)), worker: Mutex::new(Some(handle)) },
            Err(e) => {
                lock(&shared.state).fail(format!("could not start the transcription thread: {e}"));
                Pipeline { shared, queue: Mutex::new(None), worker: Mutex::new(None) }
            }
        }
    }

    /// Save the chunk and queue it. Failures are counted for `status()`; the only error is a
    /// submit after `join`. It runs inside the capture callback, where an error would desync the
    /// chunker.
    pub fn submit(&self, chunk: Chunk) -> Result<(), String> {
        // Holding a sender keeps the worker alive until this chunk is queued, even if `join` runs now.
        let Some(queue) = lock(&self.queue).clone() else { return Err("pipeline is closed".into()) };
        let saved = {
            let mut newest = lock(&self.shared.newest);
            if self.shared.abandoned.load(Ordering::SeqCst) {
                return Err("pipeline is closed".into());
            }
            *newest = (*newest).max(chunk.index);
            store::save_chunk(&self.shared.meeting, &chunk, ChunkStatus::Pending) // encode and IO outside the meeting's lock
        };
        match saved {
            Ok(()) => {
                let _ = queue.send(chunk.index);
            }
            Err(e) => {
                let mut state = lock(&self.shared.state);
                state.lost += 1;
                let error = format!("chunk {} not saved: {e}", chunk.index);
                state.lost_error = Some(error.clone());
                state.fail(error);
            }
        }
        Ok(())
    }

    /// Save the chunk still being recorded, without transcribing it, so that a crash loses seconds
    /// instead of minutes; `submit` replaces it. A snapshot older than the submitted chunk is ignored.
    pub fn checkpoint(&self, chunk: Chunk) {
        let saved = {
            let newest = lock(&self.shared.newest);
            if chunk.index <= *newest || self.shared.abandoned.load(Ordering::SeqCst) {
                return;
            }
            store::save_chunk(&self.shared.meeting, &chunk, ChunkStatus::Open)
        };
        // Nothing is lost yet: the audio is still in memory. Trying again and again is one failure.
        let error = saved.err().map(|e| format!("chunk {} not saved yet: {e}", chunk.index));
        let mut state = lock(&self.shared.state);
        if state.checkpoint_error != error {
            state.checkpoint_error = error.clone();
            if let Some(error) = error {
                state.fail(error);
            }
        }
    }

    /// Transcribe the chunk's part already on disk again (no re-save: that would overwrite the
    /// audio). A missing or unreadable part ends up failed.
    pub fn retry(&self, index: i64) {
        if let Some(queue) = lock(&self.queue).as_ref() {
            let _ = queue.send(index);
        }
    }

    /// Wait until everything queued is transcribed. Calling it again does nothing.
    pub fn join(&self) {
        let mut worker = lock(&self.worker); // a second caller waits here for the first
        lock(&self.queue).take(); // closes the queue once the submits in flight are through
        if let Some(handle) = worker.take() {
            let _ = handle.join();
        }
    }

    /// Give up on everything without waiting for the request that is under way; once this returns
    /// nothing touches the meeting's folder any more, so it can be deleted.
    pub fn abandon(&self) {
        lock(&self.queue).take();
        let _saving = lock(&self.shared.newest);
        let _finishing = lock(&self.shared.meeting);
        self.shared.abandoned.store(true, Ordering::SeqCst);
    }

    pub fn status(&self) -> Status {
        let meeting = lock(&self.shared.meeting);
        let state = lock(&self.shared.state);
        let count = |status| meeting.chunks.iter().filter(|c| c.status == status).count();
        Status {
            done: count(ChunkStatus::Done),
            pending: count(ChunkStatus::Pending),
            failed: count(ChunkStatus::Failed),
            last_text: state.last_text.clone(),
            last_age_s: state.last_done.map(|t| t.elapsed().as_secs_f64()),
            excerpt: state.excerpt.clone(),
            lost: state.lost,
            lost_error: state.lost_error.clone(),
            error: state.error.clone(),
            errors: state.errors,
            keyterms_refused: state.keyterms_refused,
        }
    }

    pub fn segments(&self) -> Chunks {
        lock(&self.shared.state).segments.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use chrono::NaiveDate;

    use super::*;
    use crate::config::Config;
    use crate::meeting::channels::Levels;
    use crate::meeting::store::{self, ChunkMeta};
    use crate::openrouter::{ApiError, Diarized};

    type Answer = Box<dyn Fn(&[u8], &DiarizeRequest) -> Result<Diarized, ApiError> + Send + Sync>;

    /// Answers every chunk with `answer` and records what it was sent.
    struct Stt {
        answer: Answer,
        seen: Mutex<Vec<(Vec<u8>, DiarizeRequest)>>,
    }

    impl Remote for Stt {
        fn transcribe_diarized(&self, audio: &[u8], req: &DiarizeRequest) -> Result<Diarized, ApiError> {
            self.seen.lock().unwrap().push((audio.to_vec(), req.clone()));
            (self.answer)(audio, req)
        }
    }

    fn stt(answer: impl Fn(&[u8], &DiarizeRequest) -> Result<Diarized, ApiError> + Send + Sync + 'static) -> Arc<Stt> {
        Arc::new(Stt { answer: Box::new(answer), seen: Mutex::new(vec![]) })
    }

    fn seg(start: f64, end: f64, speaker: i64, text: &str) -> Segment {
        Segment { start, end, speaker, text: text.into() }
    }

    fn says(segments: Vec<Segment>) -> Arc<Stt> {
        stt(move |_, _| Ok(Diarized { segments: segments.clone(), ..Diarized::default() }))
    }

    fn request() -> DiarizeRequest {
        DiarizeRequest::new("m", "zdr")
    }

    fn shared(dir: &tempfile::TempDir) -> SharedMeeting {
        let paths = Config::for_test(dir.path()).paths;
        let at = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap().and_hms_opt(10, 0, 0).unwrap();
        Arc::new(Mutex::new(store::create(&paths, at, None, "m", "s").unwrap()))
    }

    fn chunk(index: i64, offset_s: f64) -> Chunk {
        Chunk { index, offset_s, samples: vec![0.1; 16000], sample_rate: 16000, levels: None }
    }

    fn reload(meeting: &SharedMeeting) -> Meeting {
        store::load_meta(&lock(meeting).path).unwrap()
    }

    fn raw(meeting: &SharedMeeting) -> String {
        fs::read_to_string(lock(meeting).raw_transcript_path()).unwrap_or_default()
    }

    /// A chunk that is listed as pending and has a part on disk, without going through the encoder.
    fn put_part(meeting: &SharedMeeting, index: i64, part: Option<&[u8]>) {
        let mut m = lock(meeting);
        m.chunks.push(ChunkMeta {
            index,
            offset_s: 0.0,
            duration_s: 1.0,
            status: ChunkStatus::Pending,
            error: None,
            segments: vec![],
            sides: BTreeMap::new(),
        });
        store::save_meta(&m).unwrap();
        if let Some(part) = part {
            fs::write(m.chunk_path(index), part).unwrap();
        }
    }

    #[test]
    fn a_new_pipeline_has_nothing_to_report() {
        let dir = tempfile::tempdir().unwrap();
        let p = Pipeline::new(shared(&dir), says(vec![]), request());
        assert_eq!(p.status(), Status::default());
        assert!(p.segments().is_empty());
        p.join();
    }

    #[test]
    fn join_is_repeatable_and_submit_after_it_is_the_one_error() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let p = Pipeline::new(meeting.clone(), says(vec![]), request());
        p.join();
        p.join();
        assert_eq!(p.submit(chunk(1, 0.0)), Err("pipeline is closed".to_string()));
        p.retry(1); // nobody is left to work on it, and that is not an error
        assert!(reload(&meeting).chunks.is_empty());
    }

    #[test]
    fn a_late_answer_does_not_bring_an_abandoned_meeting_back() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        for index in [1, 2] {
            put_part(&meeting, index, Some(b"fLaC"));
        }
        let (asked, was_asked) = mpsc::channel();
        let (answer, may_answer) = mpsc::channel::<()>();
        let may_answer = Mutex::new(may_answer);
        let remote = stt(move |_, _| {
            asked.send(()).unwrap();
            let _ = may_answer.lock().unwrap().recv();
            Ok(Diarized { segments: vec![seg(0.0, 1.0, 0, "late")], ..Diarized::default() })
        });
        let p = Pipeline::new(meeting.clone(), remote.clone(), request());
        p.retry(1);
        p.retry(2);
        was_asked.recv().unwrap();
        p.abandon(); // does not wait for the answer
        let path = lock(&meeting).path.clone();
        fs::remove_dir_all(&path).unwrap();
        drop(answer);
        p.checkpoint(chunk(3, 0.0));
        assert!(p.submit(chunk(3, 0.0)).is_err());
        p.join();
        assert!(!path.exists());
        assert_eq!(remote.seen.lock().unwrap().len(), 1, "what was queued is not sent");
    }

    #[test]
    fn two_threads_may_join_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let (started, waiting) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let blocked = Mutex::new(blocked);
        let remote = stt(move |_, _| {
            started.send(()).unwrap();
            lock(&blocked).recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            Ok(Diarized::default())
        });
        let p = Pipeline::new(meeting, remote, request());
        p.submit(chunk(1, 0.0)).unwrap();
        waiting.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let ready = std::sync::Barrier::new(3);
        let (returned, results) = mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    ready.wait();
                    p.join();
                    returned.send(p.status().done).unwrap();
                });
            }
            ready.wait();
            let early = results.recv_timeout(std::time::Duration::from_millis(100));
            release.send(()).unwrap();
            assert_eq!(early, Err(mpsc::RecvTimeoutError::Timeout));
        });
        assert_eq!(results.try_iter().collect::<Vec<_>>(), [1, 1]);
    }

    #[test]
    fn a_missing_or_foreign_part_fails_the_chunk_with_a_gap_line() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        put_part(&meeting, 1, None);
        put_part(&meeting, 2, Some(b"RIFF not flac"));
        let remote = says(vec![]);
        let p = Pipeline::new(meeting.clone(), remote.clone(), request());
        p.retry(1);
        p.retry(2);
        p.join();
        let meta = reload(&meeting);
        assert!(meta.chunks.iter().all(|c| c.status == ChunkStatus::Failed));
        assert_eq!(meta.chunks[0].error.as_deref(), Some("chunk audio missing or unreadable"));
        assert_eq!(
            raw(&meeting),
            "[c1 GAP] chunk audio missing or unreadable\n[c2 GAP] chunk audio missing or unreadable\n"
        );
        assert!(remote.seen.lock().unwrap().is_empty());
        assert_eq!(p.status().failed, 2);
    }

    #[test]
    fn a_refused_request_is_kept_as_a_failed_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        put_part(&meeting, 1, Some(b"fLaC"));
        let p = Pipeline::new(meeting.clone(), stt(|_, _| Err(ApiError::http(402, "HTTP 402: no credit"))), request());
        p.retry(1);
        p.join();
        let meta = reload(&meeting);
        assert_eq!(
            (meta.chunks[0].status, meta.chunks[0].error.as_deref()),
            (ChunkStatus::Failed, Some("HTTP 402: no credit"))
        );
        assert_eq!(raw(&meeting), "[c1 GAP] HTTP 402: no credit\n");
        assert!(p.segments().is_empty() && p.status().last_age_s.is_none());
    }

    #[test]
    fn a_panic_in_one_chunk_does_not_stop_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        put_part(&meeting, 1, Some(b"fLaC"));
        put_part(&meeting, 2, Some(b"fLaC"));
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let remote = stt(move |_, _| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                panic!("boom");
            }
            Err(ApiError::new("second"))
        });
        let p = Pipeline::new(meeting.clone(), remote, request());
        p.retry(1);
        p.retry(2);
        p.join();
        let meta = reload(&meeting);
        assert_eq!(meta.chunks[0].error.as_deref(), Some("panic: boom"));
        assert_eq!(meta.chunks[1].error.as_deref(), Some("second"));
    }

    #[test]
    fn bookkeeping_that_fails_is_reported_and_the_worker_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        put_part(&meeting, 1, Some(b"fLaC"));
        put_part(&meeting, 2, None);
        let path = lock(&meeting).path.clone();
        let remote = stt(|_, _| Err(ApiError::new("x")));
        let p = Pipeline::new(meeting.clone(), remote, request());
        // meta.json can't be replaced: both the result and the failure of that are lost, and said so.
        fs::remove_file(path.join("meta.json")).unwrap();
        fs::create_dir_all(path.join("meta.json").join("not empty")).unwrap();
        p.retry(1);
        p.retry(2);
        p.join();
        assert!(p.status().error.is_some_and(|e| e.contains("I/O error")));
        assert_eq!(p.status().failed, 2); // the in-memory state still moved on
    }

    #[test]
    fn the_same_failure_with_another_chunk_is_counted_again() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let folder = lock(&meeting).path.clone();
        let p = Pipeline::new(meeting, says(vec![]), request());
        fs::remove_dir_all(folder).unwrap(); // nothing can be recorded in it
        let failed = |index| {
            p.retry(index);
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            while p.status().errors < index as u64 && Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            p.status()
        };
        let (first, second) = (failed(1), failed(2));
        p.join();
        assert!(first.error.as_deref().is_some_and(|e| e.starts_with("I/O error: ")), "{first:?}");
        assert_eq!(first.error, second.error);
        assert_eq!((first.errors, second.errors), (1, 2));
        assert_eq!((second.lost, second.lost_error), (0, None), "no audio is lost");
    }

    #[test]
    fn a_transcription_is_kept_when_meta_json_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        put_part(&meeting, 1, Some(b"fLaC"));
        let meta = lock(&meeting).path.join("meta.json");
        let theirs = meta.clone();
        let remote = stt(move |_, _| {
            // The disk fails while the request is under way.
            fs::remove_file(&theirs).unwrap();
            fs::create_dir_all(theirs.join("not empty")).unwrap();
            let usage = Usage::from_iter([("cost".to_string(), 0.5.into())]);
            Ok(Diarized { segments: vec![seg(0.0, 1.0, 0, "paid for")], usage, keyterms_dropped: false })
        });
        let p = Pipeline::new(meeting.clone(), remote, request());
        p.retry(1);
        p.join();
        let s = p.status();
        assert!(s.error.is_some_and(|e| e.starts_with("I/O error: ")));
        assert_eq!((s.done, s.failed), (1, 0));
        assert_eq!(raw(&meeting), "[c1 sp0] paid for\n"); // and no GAP line
        // The next save that works has it.
        fs::remove_dir_all(&meta).unwrap();
        store::save_meta(&lock(&meeting)).unwrap();
        let saved = reload(&meeting);
        assert_eq!((saved.chunks[0].status, saved.chunks[0].error.as_deref()), (ChunkStatus::Done, None));
        assert_eq!((&saved.chunks[0].segments[..], saved.cost_stt), (&[seg(0.0, 1.0, 0, "paid for")][..], 0.5));
    }

    // Everything below goes through the encoder and `channels::attribute`.

    #[test]
    fn a_chunk_is_transcribed_recorded_and_costed() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let remote = stt(|_, _| {
            let mut usage = Usage::new();
            usage.insert("cost".into(), 0.001.into());
            Ok(Diarized { segments: vec![seg(0.0, 1.0, 0, "hello")], usage, keyterms_dropped: false })
        });
        let p = Pipeline::new(meeting.clone(), remote.clone(), request());
        p.submit(chunk(1, 0.0)).unwrap();
        p.join();
        assert!(remote.seen.lock().unwrap()[0].0.starts_with(b"fLaC"));
        assert_eq!(raw(&meeting), "[c1 sp0] hello\n");
        let meta = reload(&meeting);
        assert_eq!((meta.chunks[0].status, meta.cost_stt), (ChunkStatus::Done, 0.001));
        let s = p.status();
        assert_eq!((s.done, s.pending, s.failed, s.last_text.as_deref()), (1, 0, 0, Some("hello")));
        assert!(s.last_age_s.is_some() && s.error.is_none());
        assert_eq!(p.segments()[&1][0].text, "hello");
    }

    #[test]
    fn chunks_are_recorded_in_order_and_an_empty_answer_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let p = Pipeline::new(meeting.clone(), says(vec![seg(0.0, 1.0, 1, "a"), seg(1.0, 2.0, 2, "b")]), request());
        p.submit(chunk(1, 0.0)).unwrap();
        p.submit(chunk(2, 1.0)).unwrap();
        p.join();
        assert_eq!(raw(&meeting), "[c1 sp1] a\n[c1 sp2] b\n[c2 sp1] a\n[c2 sp2] b\n");
        assert_eq!(p.segments().keys().copied().collect::<Vec<_>>(), [1, 2]);

        let empty_dir = tempfile::tempdir().unwrap();
        let quiet = shared(&empty_dir);
        let p = Pipeline::new(quiet.clone(), says(vec![]), request());
        p.submit(chunk(1, 0.0)).unwrap();
        p.join();
        assert_eq!(reload(&quiet).chunks[0].status, ChunkStatus::Done);
        assert_eq!(raw(&quiet), "");
        assert!(p.status().last_text.is_none() && p.status().last_age_s.is_some());
    }

    #[test]
    fn segments_are_stored_and_a_retry_keeps_the_audio() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let p = Pipeline::new(meeting.clone(), says(vec![seg(0.5, 1.0, 1, "hi")]), request());
        p.submit(chunk(1, 0.0)).unwrap();
        p.join();
        assert_eq!(reload(&meeting).chunks[0].segments, [seg(0.5, 1.0, 1, "hi")]);
        let before = store::read_audio(&lock(&meeting).chunk_path(1));
        lock(&meeting).chunks[0].status = ChunkStatus::Failed;
        let p = Pipeline::new(meeting.clone(), says(vec![seg(0.5, 1.0, 1, "hi")]), request());
        p.retry(1);
        p.join();
        assert_eq!(lock(&meeting).chunks[0].status, ChunkStatus::Done);
        assert_eq!(store::read_audio(&lock(&meeting).chunk_path(1)), before);
    }

    #[test]
    fn a_chunk_that_cannot_be_saved_is_counted_and_the_worker_lives() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let path = lock(&meeting).path.clone();
        let p = Pipeline::new(meeting.clone(), says(vec![]), request());
        fs::remove_file(path.join("meta.json")).unwrap();
        fs::create_dir_all(path.join("meta.json").join("not empty")).unwrap();
        assert_eq!(p.submit(chunk(1, 0.0)), Ok(())); // never fails
        let s = p.status();
        assert_eq!((s.lost, s.errors), (1, 1));
        assert!(s.error.as_deref().is_some_and(|e| e.starts_with("chunk 1 not saved:")));
        assert_eq!(s.lost_error, s.error);
        p.checkpoint(chunk(2, 1.0));
        let later = p.status();
        assert!(later.error.is_some_and(|e| e.starts_with("chunk 2 not saved yet:")));
        assert_eq!((later.errors, &later.lost_error), (2, &s.lost_error), "still why chunk 1 is lost");
        fs::remove_dir_all(path.join("meta.json")).unwrap();
        store::save_meta(&lock(&meeting)).unwrap();
        p.submit(chunk(2, 1.0)).unwrap();
        p.join();
        assert_eq!(reload(&meeting).chunks[0].status, ChunkStatus::Done);
        let end = p.status();
        assert_eq!((end.lost, end.lost_error), (1, s.lost_error), "known until the end");
    }

    #[test]
    fn a_checkpoint_saves_the_audio_without_transcribing_it_and_submit_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let remote = says(vec![]);
        let p = Pipeline::new(meeting.clone(), remote.clone(), request());
        let mut snapshot = chunk(1, 0.0);
        snapshot.samples.truncate(8000);
        p.checkpoint(snapshot.clone());
        let open = reload(&meeting);
        assert_eq!(open.chunks[0].status, ChunkStatus::Open);
        assert_eq!(store::chunk_samples(&open, 1).unwrap().len(), 8000);
        assert!(remote.seen.lock().unwrap().is_empty());
        assert_eq!(p.status().pending, 0);

        let mut complete = snapshot.clone();
        complete.samples.resize(16000, 0.3);
        p.submit(complete).unwrap();
        p.checkpoint(snapshot); // a late snapshot must not undo the cut
        p.join();
        let saved = reload(&meeting);
        assert_eq!(saved.chunks.iter().map(|c| c.status).collect::<Vec<_>>(), [ChunkStatus::Done]);
        let samples = store::chunk_samples(&saved, 1).unwrap();
        assert_eq!(samples.len(), 16000);
        assert!((samples[15999] - 0.3).abs() < 1e-3);
        let seen = remote.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, fs::read(saved.chunk_path(1)).unwrap());
    }

    #[test]
    fn a_failed_checkpoint_only_reports_and_once_until_one_works() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let path = lock(&meeting).path.clone();
        let p = Pipeline::new(meeting.clone(), says(vec![]), request());
        fs::remove_file(path.join("meta.json")).unwrap();
        fs::create_dir_all(path.join("meta.json").join("not empty")).unwrap();
        p.checkpoint(chunk(1, 0.0));
        p.checkpoint(chunk(1, 0.0));
        let s = p.status();
        assert!(s.error.as_deref().is_some_and(|e| e.starts_with("chunk 1 not saved yet:")));
        assert_eq!((s.errors, s.lost, &s.lost_error), (1, 0, &None));

        fs::remove_dir_all(path.join("meta.json")).unwrap();
        p.checkpoint(chunk(1, 0.0));
        assert_eq!(p.status().errors, 1);
        fs::remove_file(path.join("meta.json")).unwrap();
        fs::create_dir_all(path.join("meta.json").join("not empty")).unwrap();
        p.checkpoint(chunk(1, 0.0));
        p.join();
        assert_eq!((p.status().errors, p.status().error), (2, s.error), "failing again is new");
    }

    #[test]
    fn which_side_each_speaker_is_on_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let p = Pipeline::new(meeting.clone(), says(vec![seg(0.0, 1.7, 0, "me"), seg(2.1, 4.0, 1, "them")]), request());
        let levels =
            Levels { mic: [vec![-20; 20], vec![-40; 20]].concat(), system: [vec![-127; 20], vec![-20; 20]].concat() };
        p.submit(Chunk { levels: Some(levels), samples: vec![0.1; 64000], ..chunk(1, 0.0) }).unwrap();
        p.join();
        assert_eq!(reload(&meeting).chunks[0].sides, BTreeMap::from([(0, Side::Mic), (1, Side::Call)]));
    }

    #[test]
    fn refused_key_terms_are_not_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = shared(&dir);
        let remote = stt(|_, req| Ok(Diarized { keyterms_dropped: !req.keyterms.is_empty(), ..Diarized::default() }));
        let mut req = request();
        req.keyterms = vec!["Kovanen".into()];
        let p = Pipeline::new(meeting, remote.clone(), req);
        p.submit(chunk(1, 0.0)).unwrap();
        p.submit(chunk(2, 1.0)).unwrap();
        p.join();
        let sent: Vec<Vec<String>> = remote.seen.lock().unwrap().iter().map(|(_, r)| r.keyterms.clone()).collect();
        assert_eq!(sent, [vec!["Kovanen".to_string()], vec![]]);
        assert!(p.status().keyterms_refused);
    }

    #[test]
    fn the_excerpt_is_the_end_of_the_latest_chunk_on_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let p = Pipeline::new(
            shared(&dir),
            says(vec![seg(0.0, 1.0, 0, &"word ".repeat(100)), seg(1.0, 2.0, 1, "and that\nis it")]),
            request(),
        );
        p.submit(chunk(1, 0.0)).unwrap();
        p.join();
        let text = p.status().excerpt.unwrap();
        assert!(text.ends_with("word and that is it") && text.chars().count() <= 240 && text.starts_with("word "));
    }

    #[test]
    fn the_excerpt_cut_drops_the_partial_first_word_and_counts_characters() {
        assert_eq!(end("  a \n b ", 240), "a b");
        assert_eq!(end("ääää bbbb cccc", 9), "cccc"); // "ä bbbb cccc" would be a cut word
        assert_eq!(end(&"ä".repeat(300), 240), "ä".repeat(240)); // no space to cut at
    }
}
