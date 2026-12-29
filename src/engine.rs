//! The dictation engine: hotkey → record → transcribe → optional cleanup → insert.
//!
//! It has no terminal or UI code. Everything that happens is reported as an [`Event`] to a single
//! callback, so the plain log mode, the dashboard and a future menu bar app can all drive the same
//! engine. Settings are read at the start of each dictation, so a UI can change them (e.g. toggle
//! cleanup) while it runs. Everything the engine does to the outside world goes through [`World`]
//! and [`Mic`], which tests replace.
//!
//! Callbacks run on the engine's threads (audio thread, worker, timers). A UI must hand events
//! over to its own thread.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use crate::cleanup::{CleanupRequest, CleanupResult, DEFAULT_GUIDE};
use crate::config::{Config, ConfigError};
use crate::devices::InputDevice;
use crate::openrouter::{ApiError, SttRequest, Transcript, stt_timeout, usage_cost};
use crate::sounds::Sound;
use crate::util::{Timer, guarded, lock, make_dirs, write_private};

pub const MIN_SECONDS: f64 = 0.3;
/// Safety net if a microphone call into CoreAudio ever hangs. Starting gets longer: waking a
/// Bluetooth headset's mic can take seconds.
const START_DEADLINE: Duration = Duration::from_secs(10);
const STOP_DEADLINE: Duration = Duration::from_secs(4);
pub const STUCK_AGAIN: &str =
    "Recording is unavailable because macOS audio is stuck. Restart whisperer to dictate again.";

/// Save a recording as <timestamp>.wav (0600, in a 0700 directory). Never overwrites: two clips
/// in the same millisecond get -2, -3, … suffixes.
pub fn save_clip(directory: &Path, wav: &[u8]) -> io::Result<PathBuf> {
    make_dirs(directory, 0o700)?;
    let stem = chrono::Local::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    for n in 1..100 {
        let name = if n == 1 { format!("{stem}.wav") } else { format!("{stem}-{n}.wav") };
        let path = directory.join(name);
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut f) => return f.write_all(wav).map(|()| path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("no free file name for {stem}.wav in {}", directory.display()),
    ))
}

// ---------------------------------------------------------------- settings

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub model: String,
    pub language: Option<String>,
    pub keyterms: Vec<String>,
    pub use_keyterms: bool,
    pub prompt: Option<String>,
    pub data_policy: String,
    /// Upload format: wav | flac | opus | vorbis
    pub audio_format: String,
    pub trim_silence: bool,
    pub cleanup: bool,
    pub cleanup_model: String,
    pub cleanup_reasoning: String,
    pub cleanup_routing: String,
    pub cleanup_instructions: Option<String>,
    pub cleanup_guide: bool,
    /// None = built-in guide
    pub cleanup_guide_text: Option<String>,
    /// "paste" or "type"
    pub insert: String,
    pub trailing_space: bool,
    pub sounds: bool,
    pub save_dir: Option<PathBuf>,
    /// Name, UID or id; resolved at each recording.
    pub device: Option<String>,
    pub hotkey: String,
    /// "toggle" or "hold"
    pub mode: String,
    /// Used by the front ends, not the engine.
    pub history_size: usize,
    /// 0 = no limit
    pub max_record_seconds: u64,
}

impl Settings {
    /// Effective settings from the environment, config.toml and the defaults.
    pub fn load(config: &Config) -> Result<Self, ConfigError> {
        let home = config.env.home();
        Ok(Settings {
            model: config.str("model")?.unwrap_or_default(),
            language: config.str("language")?,
            keyterms: config.keyterms()?,
            use_keyterms: config.bool("use_keyterms")?,
            prompt: config.str("prompt")?,
            data_policy: config.str("data_policy")?.unwrap_or_default(),
            audio_format: config.str("audio_format")?.unwrap_or_default(),
            trim_silence: config.bool("trim_silence")?,
            cleanup: config.bool("cleanup")?,
            cleanup_model: config.str("cleanup_model")?.unwrap_or_default(),
            cleanup_reasoning: config.str("cleanup_reasoning")?.unwrap_or_default(),
            cleanup_routing: config.str("cleanup_routing")?.unwrap_or_default(),
            cleanup_instructions: config.str("cleanup_instructions")?,
            cleanup_guide: config.bool("cleanup_guide")?,
            cleanup_guide_text: config.str("cleanup_guide_text")?,
            insert: config.str("insert")?.unwrap_or_default(),
            trailing_space: config.bool("trailing_space")?,
            sounds: config.bool("sounds")?,
            save_dir: config.str("save_dir")?.filter(|d| !d.is_empty()).map(|d| expand_user(&d, &home)),
            device: config.str("device")?,
            hotkey: config.str("hotkey")?.unwrap_or_default(),
            mode: config.str("mode")?.unwrap_or_default(),
            history_size: config.int("history_size")?.max(0) as usize,
            max_record_seconds: config.int("max_record_seconds")?.max(0) as u64,
        })
    }

    pub fn active_keyterms(&self) -> Vec<String> {
        if self.use_keyterms { self.keyterms.clone() } else { vec![] }
    }

    /// The guide text sent with cleanup, or None when switched off.
    pub fn guide(&self) -> Option<String> {
        if !self.cleanup_guide {
            return None;
        }
        let own = self.cleanup_guide_text.clone().filter(|t| !t.is_empty());
        Some(own.unwrap_or_else(|| DEFAULT_GUIDE.to_string()))
    }

    pub fn cleanup_request(&self) -> CleanupRequest {
        CleanupRequest {
            model: self.cleanup_model.clone(),
            keyterms: self.active_keyterms(),
            instructions: self.cleanup_instructions.clone(),
            guide: self.guide(),
            reasoning: self.cleanup_reasoning.clone(),
            routing: self.cleanup_routing.clone(),
            data_policy: self.data_policy.clone(),
            timeout: 6.0,
        }
    }
}

/// `~` and `~/x` relative to `home`.
pub fn expand_user(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(path),
    }
}

pub type SharedSettings = Arc<Mutex<Settings>>;

// ---------------------------------------------------------------- events

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Transcribing,
    Cleaning,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Transcribing => "transcribing",
            Phase::Cleaning => "cleaning up",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    RecordingStarted,
    /// `accepted` is false when it was too short and discarded.
    RecordingStopped {
        seconds: f64,
        accepted: bool,
    },
    PhaseChanged {
        phase: Phase,
        /// The model doing the work, for display.
        model: Option<String>,
        /// Additional recordings waiting behind the current one.
        queued: usize,
    },
    Dictation(Box<Dictation>),
    Notice {
        message: String,
        level: Severity,
        /// A failed clip is saved and can be retried (e.g. dashboard Shift+R).
        retryable: bool,
    },
}

impl Event {
    fn notice(level: Severity, message: impl Into<String>) -> Event {
        Event::Notice { message: message.into(), level, retryable: false }
    }
    fn idle() -> Event {
        Event::PhaseChanged { phase: Phase::Idle, model: None, queued: 0 }
    }
}

/// One finished dictation. `text` is what was (or would be) inserted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Dictation {
    pub raw: String,
    pub text: String,
    pub seconds: f64,
    pub model: String,
    /// None when cleanup was off.
    pub cleanup_model: Option<String>,
    pub stt_cost: Option<f64>,
    pub cleanup_cost: Option<f64>,
    pub inserted: bool,
    // Seconds per stage (None when the stage didn't run) and where time went.
    /// Waiting behind an earlier dictation.
    pub queue_s: Option<f64>,
    pub stt_s: Option<f64>,
    pub cleanup_s: Option<f64>,
    pub insert_s: Option<f64>,
    /// From the end of recording until the text was pasted.
    pub total_s: Option<f64>,
    /// "changed", "unchanged", "fallback: <reason>"; None = off
    pub cleanup_outcome: Option<String>,
    pub stt_provider: Option<String>,
    pub cleanup_provider: Option<String>,
}

/// The sum of the known costs, None when neither is known.
pub fn total_cost(stt: Option<f64>, cleanup: Option<f64>) -> Option<f64> {
    match (stt, cleanup) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
    }
}

impl Dictation {
    pub fn cost(&self) -> Option<f64> {
        total_cost(self.stt_cost, self.cleanup_cost)
    }
    pub fn timing_text(&self) -> String {
        timing_text(self.total_s, self.queue_s, self.stt_s, self.cleanup_s, self.insert_s)
    }
}

/// "1.42 s (transcribe 0.91 · cleanup 0.38 · paste 0.13)", or "" when nothing was measured.
pub fn timing_text(
    total: Option<f64>,
    queue: Option<f64>,
    stt: Option<f64>,
    cleanup: Option<f64>,
    insert: Option<f64>,
) -> String {
    let Some(total) = total else { return String::new() };
    let parts: Vec<String> =
        [("queue", queue.filter(|q| *q >= 0.05)), ("transcribe", stt), ("cleanup", cleanup), ("paste", insert)]
            .into_iter()
            .filter_map(|(label, v)| v.map(|v| format!("{label} {v:.2}")))
            .collect();
    if parts.is_empty() { format!("{total:.2} s") } else { format!("{total:.2} s ({})", parts.join(" · ")) }
}

// ---------------------------------------------------------------- the outside world

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InsertError {
    /// Skipped because a permission is missing; the text is on the clipboard.
    NeedsPermission(String),
    Failed(String),
}

pub type Callback = Arc<dyn Fn() + Send + Sync>;

/// A running global hotkey listener. Dropping it stops it as well.
pub trait Listener: Send {
    fn stop(&self);
    /// False if it could not hook into the keyboard (no permission) or has stopped.
    fn alive(&self) -> bool {
        true
    }
}

pub trait World: Send + Sync {
    fn transcribe(&self, audio: &[u8], req: &SttRequest) -> Result<Transcript, ApiError>;
    fn cleanup(&self, text: &str, req: &CleanupRequest) -> CleanupResult;
    /// Put text into the focused field; `method` is "paste" or "type".
    fn insert(&self, text: &str, method: &str) -> Result<(), InsertError>;
    fn copy(&self, text: &str) -> Result<(), String>;
    /// None for the system default, or when the device isn't there.
    fn resolve_device(&self, spec: Option<&str>) -> Option<InputDevice>;
    /// Err when the hotkey can't be parsed.
    fn listen(
        &self,
        hotkey: &str,
        on_activate: Callback,
        on_deactivate: Option<Callback>,
    ) -> Result<Box<dyn Listener>, String>;
    fn play(&self, sound: Sound);
    /// The app macOS asks permissions for.
    fn host_app(&self) -> String;
}

/// A microphone recorder. `start` and `stop` run on the engine's audio thread only; the rest may be
/// called from any thread, also while one of those hangs.
pub trait Mic: Send + Sync {
    fn start(&self, device: Option<&InputDevice>) -> Result<(), String>;
    /// (WAV bytes, seconds)
    fn stop(&self) -> Result<(Vec<u8>, f64), String>;
    fn recording(&self) -> bool;
    /// Loudness of the latest audio, 0..1.
    fn level(&self) -> f32;
    /// Loudest sample of this recording; stays 0 if macOS feeds silence.
    fn peak(&self) -> u32;
    /// Give up on a stream after a call into CoreAudio never returned.
    fn abandon(&self);
}

// ---------------------------------------------------------------- engine

struct Job {
    audio: Vec<u8>,
    seconds: f64,
    epoch: u64,
    queued_at: Instant,
    insert: bool,
    /// Retries copy to the clipboard instead of inserting into the focused dashboard.
    copy_only: bool,
    /// Existing failed clip being retried (reused instead of duplicated).
    source_clip: Option<PathBuf>,
}

type AudioFn = Box<dyn FnOnce(&Arc<Inner>, u64) + Send>;
type Overdue = Box<dyn FnOnce(&str) + Send>;

struct AudioCommand {
    run: AudioFn,
    ticket: Arc<Ticket>,
}

/// What others may know about a posted audio command.
struct Ticket {
    id: u64,
    /// The epoch when it was posted: a later cancel() discards what the command records.
    epoch: u64,
    done: Mutex<bool>,
    finished: Condvar,
    /// Told if a watched microphone call misses its deadline.
    on_overdue: Mutex<Option<Overdue>>,
}

impl Ticket {
    fn finish(&self) {
        *lock(&self.done) = true;
        self.finished.notify_all();
    }
    fn wait(&self) {
        let guard = lock(&self.done);
        drop(self.finished.wait_while(guard, |done| !*done));
    }
}

struct Current {
    ticket: Arc<Ticket>,
    /// "starting" / "stopping" while inside a watched microphone call.
    doing: Option<&'static str>,
}

#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    /// Bumped by cancel(): work queued or recorded under an older epoch is dropped.
    epoch: u64,
    /// Bumped when cancel() abandons a running job: a worker of an older generation drops its
    /// result and exits.
    generation: u64,
    worker_running: bool,
    // Tests join the retired worker before checking for late effects of cancellation.
    #[cfg(test)]
    worker_handle: Option<std::thread::JoinHandle<()>>,
    /// The worker is processing a recording.
    busy: bool,
    phase: Option<(Phase, Option<String>)>,
    recording: bool,
    /// True while Mic::start() is running.
    starting: bool,
    /// True while stop_recording() is finishing up (sound/event) before deciding to enqueue.
    stopping: bool,
    record_seq: u64,
    cap_timer: Option<Timer>,
    last_failed: Option<(PathBuf, f64)>,
    session_cost: f64,
    /// Models that refused a compressed upload this session.
    wav_only: HashSet<String>,

    audio_queue: VecDeque<AudioCommand>,
    audio_thread: Option<ThreadId>,
    audio_started: bool,
    audio_current: Option<Current>,
    audio_stuck: bool,
    next_ticket: u64,
}

struct Inner {
    settings: SharedSettings,
    on_event: Box<dyn Fn(Event) + Send + Sync>,
    world: Arc<dyn World>,
    mic: Arc<dyn Mic>,
    failed_dir: PathBuf,
    state: Mutex<State>,
    jobs_changed: Condvar,
    audio_changed: Condvar,
    start_deadline: Duration,
    stop_deadline: Duration,
}

/// Owns the recorder, the hotkey listener and a worker thread that processes recordings one at a
/// time, in order.
///
/// Every microphone call runs on one audio thread, fed by a command queue. The hotkey and
/// cancel() only post commands, and the engine lock is never held across a call into CoreAudio, so
/// a stuck audio call can't freeze the hotkey or the UI. A call that misses its deadline is
/// reported, and recording stays off until restart: a thread stuck in CoreAudio can't be freed.
pub struct Engine {
    inner: Arc<Inner>,
    listener: Mutex<Option<Box<dyn Listener>>>,
}

/// Work done for one worker generation; None on the caller's own thread, where nothing is stale.
#[derive(Clone, Copy)]
struct Gen(Option<u64>);

pub struct ProcessOptions {
    pub seconds: f64,
    /// The API's name for the format of `audio`.
    pub audio_format: String,
    pub insert: bool,
}

impl Engine {
    pub fn new(
        settings: SharedSettings,
        world: Arc<dyn World>,
        mic: Arc<dyn Mic>,
        failed_dir: PathBuf,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> Self {
        Self::with_deadlines(settings, world, mic, failed_dir, on_event, START_DEADLINE, STOP_DEADLINE)
    }

    fn with_deadlines(
        settings: SharedSettings,
        world: Arc<dyn World>,
        mic: Arc<dyn Mic>,
        failed_dir: PathBuf,
        on_event: impl Fn(Event) + Send + Sync + 'static,
        start_deadline: Duration,
        stop_deadline: Duration,
    ) -> Self {
        let inner = Inner {
            settings,
            on_event: Box::new(on_event),
            world,
            mic,
            failed_dir,
            state: Mutex::default(),
            jobs_changed: Condvar::new(),
            audio_changed: Condvar::new(),
            start_deadline,
            stop_deadline,
        };
        Engine { inner: Arc::new(inner), listener: Mutex::new(None) }
    }

    // ------------------------------------------------------------ lifecycle

    /// Start the worker and the global hotkey listener. Err when the hotkey can't be parsed.
    pub fn start(&self) -> Result<(), String> {
        self.inner.start_worker(&mut lock(&self.inner.state));
        self.restart_listener()
    }

    /// Apply a changed `hotkey` / `mode`. On an error the old listener keeps running.
    pub fn restart_listener(&self) -> Result<(), String> {
        let (hotkey, mode) = {
            let s = lock(&self.inner.settings);
            (s.hotkey.clone(), s.mode.clone())
        };
        // The hotkey only posts: the event tap must never wait for CoreAudio.
        let post = |f: fn(&Arc<Inner>, u64)| -> Callback {
            let inner = Arc::downgrade(&self.inner);
            Arc::new(move || {
                if let Some(inner) = inner.upgrade() {
                    inner.post_recording(f);
                }
            })
        };
        let new = if mode == "hold" {
            self.inner.world.listen(&hotkey, post(Inner::start_recording), Some(post(Inner::stop_recording)))?
        } else {
            self.inner.world.listen(&hotkey, post(Inner::toggle), None)?
        };
        if let Some(old) = lock(&self.listener).replace(new) {
            old.stop();
        }
        Ok(())
    }

    pub fn listener_alive(&self) -> bool {
        lock(&self.listener).as_ref().is_some_and(|l| l.alive())
    }

    /// Stop everything in flight: discard the recording, queued recordings and the result of a
    /// running transcription or cleanup (the request may still finish in the background, but
    /// nothing is inserted or saved). True if there was something to stop.
    pub fn cancel(&self) -> bool {
        let stopped = self.inner.abandon();
        if stopped {
            self.inner.play(Sound::Stop);
            self.inner.emit(Event::notice(Severity::Info, "stopped; nothing inserted"));
            self.inner.emit(Event::idle());
        }
        stopped
    }

    /// Stop listening and drop work in flight, so nothing is pasted after the front end has gone.
    pub fn shutdown(&self) {
        if let Some(l) = lock(&self.listener).take() {
            l.stop();
        }
        self.inner.abandon();
        self.inner.call(|_, _| {}); // let any in-flight discard finish cleanly before exit
    }

    // ------------------------------------------------------------ state

    /// True after a microphone call hung; recording is off until restart.
    pub fn audio_stuck(&self) -> bool {
        lock(&self.inner.state).audio_stuck
    }

    /// True while recording, starting/stopping the mic, processing, or with queued work.
    pub fn active(&self) -> bool {
        let st = lock(&self.inner.state);
        st.recording || st.starting || st.stopping || st.busy || !st.jobs.is_empty()
    }

    pub fn recording(&self) -> bool {
        lock(&self.inner.state).recording
    }

    /// Current microphone loudness, 0..1, for level meters.
    pub fn level(&self) -> f32 {
        self.inner.mic.level()
    }

    pub fn session_cost(&self) -> f64 {
        lock(&self.inner.state).session_cost
    }

    // ------------------------------------------------------------ mic test

    /// Open the mic on the audio thread for a live level check. Does not emit recording events or
    /// queue audio for transcription. `on_done` gets None, or what went wrong.
    pub fn start_mic_test(&self, device: Option<String>, on_done: impl Fn(Option<String>) + Send + Sync + 'static) {
        if self.audio_stuck() {
            return on_done(Some(STUCK_AGAIN.into()));
        }
        let on_done = Arc::new(on_done);
        let late = on_done.clone();
        self.inner.post(
            Box::new(move |inner, _| {
                let mut was_recording = false;
                let result = (|| {
                    {
                        let mut st = lock(&inner.state);
                        if st.recording {
                            st.recording = false;
                            cancel_cap(&mut st);
                            was_recording = true;
                        }
                    }
                    if inner.mic.recording() {
                        inner.watch("stopping", inner.stop_deadline, || inner.mic.stop())?;
                    }
                    inner.watch("starting", inner.start_deadline, || {
                        inner.mic.start(inner.world.resolve_device(device.as_deref()).as_ref())
                    })
                })();
                if was_recording && !lock(&inner.state).audio_stuck {
                    inner.restore_phase();
                }
                if !lock(&inner.state).audio_stuck {
                    on_done(result.err());
                }
            }),
            Some(Box::new(move |doing| {
                late(Some(format!("macOS audio stopped responding while {doing} the mic test.")))
            })),
        );
    }

    /// Stop an active mic test. `on_done` gets the peak level (None if nothing was running) and
    /// what went wrong.
    pub fn stop_mic_test(&self, on_done: impl Fn(Option<u32>, Option<String>) + Send + Sync + 'static) {
        if self.audio_stuck() {
            return on_done(None, Some(STUCK_AGAIN.into()));
        }
        let on_done = Arc::new(on_done);
        let late = on_done.clone();
        self.inner.post(
            Box::new(move |inner, _| {
                let result = if inner.mic.recording() {
                    inner.watch("stopping", inner.stop_deadline, || inner.mic.stop()).map(|_| Some(inner.mic.peak()))
                } else {
                    Ok(None)
                };
                if !lock(&inner.state).audio_stuck {
                    match result {
                        Ok(peak) => on_done(peak, None),
                        Err(e) => on_done(None, Some(e)),
                    }
                }
            }),
            Some(Box::new(move |doing| {
                late(None, Some(format!("macOS audio stopped responding while {doing} the mic test.")))
            })),
        );
    }

    // ------------------------------------------------------------ processing

    /// Re-queue the audio of the most recent failed transcription with the current settings.
    /// The result goes to the clipboard rather than being inserted (so triggering it from the
    /// dashboard never pastes into whisperer itself), and the clip stays the last failed one until
    /// it succeeds.
    pub fn retry_last_failed(&self) -> bool {
        let Some((path, seconds)) = lock(&self.inner.state).last_failed.clone() else { return false };
        match fs::read(&path) {
            Ok(wav) => {
                self.inner.enqueue(wav, seconds, false, true, Some(path), None);
                true
            }
            Err(e) => {
                self.inner
                    .emit(Event::notice(Severity::Error, format!("could not read saved clip {}: {e}", path.display())));
                let mut st = lock(&self.inner.state);
                if st.last_failed.as_ref().is_some_and(|(p, _)| *p == path) {
                    st.last_failed = None;
                }
                false
            }
        }
    }

    /// Transcribe (and maybe clean up and insert) one recording on this thread.
    /// None if nothing usable came back.
    pub fn process(&self, audio: &[u8], opts: &ProcessOptions) -> Option<Dictation> {
        let job = Job {
            audio: audio.to_vec(),
            seconds: opts.seconds,
            epoch: 0,
            queued_at: Instant::now(),
            insert: opts.insert,
            copy_only: false,
            source_clip: None,
        };
        self.inner.process(Gen(None), &job, &opts.audio_format, None)
    }
}

impl Inner {
    // ------------------------------------------------------------ events

    fn stale(&self, st: &State, g: Gen) -> bool {
        g.0.is_some_and(|g| g != st.generation)
    }

    fn is_stale(&self, g: Gen) -> bool {
        self.stale(&lock(&self.state), g)
    }

    fn emit(&self, event: Event) {
        (self.on_event)(event);
    }

    fn emit_for(&self, g: Gen, event: Event) {
        if !self.is_stale(g) {
            self.emit(event);
        }
    }

    fn play(&self, sound: Sound) {
        if lock(&self.settings).sounds {
            self.world.play(sound);
        }
    }

    fn set_phase(&self, g: Gen, phase: Phase, model: Option<&str>) {
        let queued = {
            let mut st = lock(&self.state);
            if self.stale(&st, g) {
                return;
            }
            st.phase = Some((phase, model.map(String::from)));
            st.jobs.len()
        };
        self.emit_for(g, Event::PhaseChanged { phase, model: model.map(String::from), queued });
    }

    /// Restore the UI's phase after recording ends without enqueueing: Idle if no worker job is
    /// busy or queued, otherwise re-emit the in-flight worker phase so the UI leaves "recording".
    fn restore_phase(&self) {
        let event = {
            let mut st = lock(&self.state);
            if !st.busy && st.jobs.is_empty() {
                st.phase = Some((Phase::Idle, None));
                Some(Event::idle())
            } else {
                match &st.phase {
                    Some((phase, model)) if *phase != Phase::Idle => {
                        Some(Event::PhaseChanged { phase: *phase, model: model.clone(), queued: st.jobs.len() })
                    }
                    _ => None,
                }
            }
        };
        if let Some(event) = event {
            self.emit(event);
        }
    }

    // ------------------------------------------------------------ cancelling

    /// Drop the recording, queued jobs and the running job's result.
    fn abandon(self: &Arc<Self>) -> bool {
        let mut st = lock(&self.state);
        let mut stopped = false;
        cancel_cap(&mut st);
        if st.recording || st.starting || st.stopping {
            st.recording = false;
            st.stopping = false;
            stopped = true;
        }
        if st.audio_started && !st.audio_stuck {
            self.post_locked(&mut st, Box::new(|inner, _| inner.discard()), None); // also drops a start that is still queued
        }
        st.epoch += 1;
        if !st.jobs.is_empty() {
            st.jobs.clear();
            stopped = true;
        }
        if st.busy {
            stopped = true;
            st.generation += 1; // the old worker exits after its request returns
            st.busy = false;
            st.phase = None;
            if st.worker_running {
                st.worker_running = false;
                self.start_worker(&mut st);
            }
        }
        self.jobs_changed.notify_all();
        stopped
    }

    // ------------------------------------------------------------ audio thread

    fn post_locked(self: &Arc<Self>, st: &mut State, run: AudioFn, on_overdue: Option<Overdue>) -> Arc<Ticket> {
        st.next_ticket += 1;
        let ticket = Arc::new(Ticket {
            id: st.next_ticket,
            epoch: st.epoch,
            done: Mutex::new(st.audio_stuck),
            finished: Condvar::new(),
            on_overdue: Mutex::new(on_overdue),
        });
        if st.audio_stuck {
            return ticket;
        }
        if !st.audio_started {
            st.audio_started = true;
            let inner = self.clone();
            let _ = std::thread::Builder::new().name("whisperer-audio".into()).spawn(move || inner.audio_loop());
        }
        st.audio_queue.push_back(AudioCommand { run, ticket: ticket.clone() });
        self.audio_changed.notify_all();
        ticket
    }

    /// Queue a microphone command and return at once.
    fn post(self: &Arc<Self>, run: AudioFn, on_overdue: Option<Overdue>) -> Arc<Ticket> {
        self.post_locked(&mut lock(&self.state), run, on_overdue)
    }

    /// Queue one of toggle / start_recording / stop_recording for the hotkey.
    fn post_recording(self: &Arc<Self>, f: fn(&Arc<Self>, u64)) {
        let stuck = {
            let mut st = lock(&self.state);
            self.post_locked(&mut st, Box::new(f), None);
            st.audio_stuck
        };
        if stuck {
            self.emit(Event::notice(Severity::Error, STUCK_AGAIN));
            self.play(Sound::Error);
        }
    }

    /// Run a microphone command and wait for it (or for it to be declared stuck).
    fn call(self: &Arc<Self>, f: impl FnOnce(&Arc<Self>, u64) + Send + 'static) {
        let ticket = {
            let mut st = lock(&self.state);
            if st.audio_thread == Some(std::thread::current().id()) {
                return; // waiting for ourselves would never end
            }
            self.post_locked(&mut st, Box::new(f), None)
        };
        ticket.wait();
    }

    fn audio_loop(self: Arc<Self>) {
        lock(&self.state).audio_thread = Some(std::thread::current().id());
        loop {
            let cmd = {
                let mut st = lock(&self.state);
                loop {
                    if let Some(cmd) = st.audio_queue.pop_front() {
                        st.audio_current = Some(Current { ticket: cmd.ticket.clone(), doing: None });
                        break cmd;
                    }
                    st = self.audio_changed.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            };
            // Never let one bad command kill the audio thread.
            if let Err(e) = guarded(|| (cmd.run)(&self, cmd.ticket.epoch)) {
                self.emit(Event::notice(Severity::Error, format!("microphone error: {e}")));
                self.play(Sound::Error);
            }
            lock(&self.state).audio_current = None;
            cmd.ticket.finish();
        }
    }

    /// Run a microphone call on the audio thread; declare that thread stuck if it takes longer
    /// than `limit`.
    fn watch<T>(self: &Arc<Self>, doing: &'static str, limit: Duration, call: impl FnOnce() -> T) -> T {
        let id = {
            let mut st = lock(&self.state);
            st.audio_current.as_mut().map(|c| {
                c.doing = Some(doing);
                c.ticket.id
            })
        };
        let timer = id.map(|id| {
            let inner = self.clone();
            Timer::after(limit, "whisperer-audio-watch", move || inner.overdue(id, doing))
        });
        let result = catch_unwind(AssertUnwindSafe(call));
        if let Some(c) = lock(&self.state).audio_current.as_mut() {
            c.doing = None;
        }
        if let Some(t) = timer {
            t.cancel();
        }
        result.unwrap_or_else(|e| std::panic::resume_unwind(e))
    }

    fn overdue(&self, id: u64, doing: &'static str) {
        let tickets = {
            let mut st = lock(&self.state);
            let current = match &st.audio_current {
                Some(c) if c.ticket.id == id && c.doing == Some(doing) && !st.audio_stuck => c.ticket.clone(),
                _ => return, // finished just in time
            };
            cancel_cap(&mut st);
            st.audio_stuck = true;
            st.recording = false;
            st.starting = false;
            st.stopping = false;
            let mut tickets = vec![current];
            tickets.extend(st.audio_queue.drain(..).map(|c| c.ticket));
            tickets
        };
        self.mic.abandon();
        self.emit(Event::notice(
            Severity::Error,
            format!(
                "The microphone stopped responding: macOS audio got stuck while {doing} the recording, and only a \
                 restart frees it. This recording is lost. Restart whisperer to dictate again."
            ),
        ));
        self.play(Sound::Error);
        self.restore_phase();
        for t in tickets {
            // release anyone waiting on them
            if let Some(f) = lock(&t.on_overdue).take() {
                f(doing);
            }
            t.finish();
        }
    }

    // ------------------------------------------------------------ recording
    // These run on the audio thread, the only one that starts or stops the recorder.

    fn toggle(self: &Arc<Self>, epoch: u64) {
        if lock(&self.state).recording { self.stop_recording(epoch) } else { self.start_recording(epoch) }
    }

    fn discard(self: &Arc<Self>) {
        cancel_cap(&mut lock(&self.state));
        if self.mic.recording() {
            let _ = self.watch("stopping", self.stop_deadline, || self.mic.stop());
        }
        let idle = {
            let mut st = lock(&self.state);
            st.recording = false;
            let idle = !st.busy && st.jobs.is_empty();
            if idle {
                st.phase = Some((Phase::Idle, None));
            }
            idle
        };
        if idle {
            self.emit(Event::idle());
        }
    }

    fn auto_stop(self: &Arc<Self>, seq: u64, limit: u64) {
        self.post(
            Box::new(move |inner, epoch| {
                {
                    let st = lock(&inner.state);
                    if st.record_seq != seq || !st.recording {
                        return;
                    }
                }
                let span = if limit >= 60 && limit.is_multiple_of(60) {
                    format!("{}m", limit / 60)
                } else {
                    format!("{limit}s")
                };
                inner.emit(Event::notice(
                    Severity::Warn,
                    format!("Reached {span} recording limit; stopping and transcribing."),
                ));
                inner.stop_recording(epoch);
            }),
            None,
        );
    }

    fn start_recording(self: &Arc<Self>, epoch: u64) {
        {
            let st = lock(&self.state);
            if st.recording || st.epoch != epoch {
                return;
            }
        }
        if self.mic.recording() {
            return;
        }
        let (spec, limit) = {
            let s = lock(&self.settings);
            (s.device.clone(), s.max_record_seconds)
        };
        lock(&self.state).starting = true;
        let started = self.watch("starting", self.start_deadline, || {
            // Resolve per recording so an unplugged/re-plugged mic is handled.
            let dev = self.world.resolve_device(spec.as_deref());
            if let (Some(spec), None) =
                (spec.as_deref().filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default")), &dev)
            {
                self.emit(Event::notice(Severity::Warn, format!("input '{spec}' not found, using system default")));
            }
            self.mic.start(dev.as_ref())
        });
        if let Err(e) = started {
            // mic unavailable / permission denied
            let stuck = {
                let mut st = lock(&self.state);
                st.starting = false;
                st.audio_stuck
            };
            if !stuck {
                self.emit(Event::notice(Severity::Error, format!("could not start recording: {e}")));
                self.play(Sound::Error);
            }
            return;
        }
        let cancelled = {
            let mut st = lock(&self.state);
            st.starting = false;
            if st.audio_stuck {
                return; // finished after its deadline: too late
            }
            if st.epoch != epoch {
                true // cancelled while start() was running
            } else {
                st.recording = true;
                st.record_seq += 1;
                cancel_cap(&mut st);
                if limit > 0 {
                    let (inner, seq) = (Arc::downgrade(self), st.record_seq);
                    st.cap_timer = Some(Timer::after(Duration::from_secs(limit), "whisperer-limit", move || {
                        if let Some(inner) = inner.upgrade() {
                            inner.auto_stop(seq, limit);
                        }
                    }));
                }
                false
            }
        };
        if cancelled {
            self.discard();
            return;
        }
        self.play(Sound::Start);
        self.emit(Event::RecordingStarted);
    }

    fn stop_recording(self: &Arc<Self>, epoch: u64) {
        {
            let mut st = lock(&self.state);
            cancel_cap(&mut st);
            if !st.recording {
                return;
            }
        }
        let stopped = self.watch("stopping", self.stop_deadline, || self.mic.stop());
        let (wav, seconds, accepted) = {
            let mut st = lock(&self.state);
            if st.audio_stuck {
                return;
            }
            match stopped {
                Ok(_) if st.epoch != epoch => {
                    st.recording = false;
                    return; // cancelled while stopping
                }
                Ok((wav, seconds)) => {
                    let accepted = seconds >= MIN_SECONDS;
                    st.recording = false;
                    st.stopping = accepted;
                    (wav, seconds, accepted)
                }
                Err(e) => {
                    st.recording = false;
                    drop(st);
                    self.emit(Event::notice(Severity::Error, format!("could not stop the recording: {e}")));
                    self.play(Sound::Error);
                    self.restore_phase();
                    return;
                }
            }
        };
        let _clear_stopping = ClearStopping(&self.state);
        self.play(Sound::Stop);
        self.emit(Event::RecordingStopped { seconds, accepted });
        if !accepted {
            // If an earlier dictation is still processing, re-emit its phase so UIs don't stick on idle.
            let busy = {
                let st = lock(&self.state);
                st.busy || !st.jobs.is_empty()
            };
            if busy {
                self.restore_phase();
            }
            return;
        }
        if self.mic.peak() == 0 {
            {
                let mut st = lock(&self.state);
                st.stopping = false;
                if st.epoch != epoch {
                    return;
                }
            }
            // Exactly zero signal: macOS hands out silence when the microphone permission is
            // missing (or the input is muted). Don't pay for it.
            self.emit(Event::notice(
                Severity::Warn,
                format!(
                    "The microphone recorded pure silence. If it keeps happening, check that {} has Microphone \
                     permission and the input isn't muted.",
                    self.world.host_app()
                ),
            ));
            self.play(Sound::Error);
            self.restore_phase();
            return;
        }
        self.enqueue(wav, seconds, true, false, None, Some(epoch));
    }

    fn enqueue(
        &self,
        audio: Vec<u8>,
        seconds: f64,
        insert: bool,
        copy_only: bool,
        source_clip: Option<PathBuf>,
        expected_epoch: Option<u64>,
    ) {
        let again = {
            let mut st = lock(&self.state);
            if expected_epoch.is_some() {
                st.stopping = false;
            }
            if expected_epoch.is_some_and(|e| st.epoch != e) {
                return;
            }
            let epoch = st.epoch;
            st.jobs.push_back(Job { audio, seconds, epoch, queued_at: Instant::now(), insert, copy_only, source_clip });
            self.jobs_changed.notify_all();
            match &st.phase {
                Some((phase, model)) if st.busy && *phase != Phase::Idle => {
                    Some(Event::PhaseChanged { phase: *phase, model: model.clone(), queued: st.jobs.len() })
                }
                _ => None,
            }
        };
        if let Some(event) = again {
            self.emit(event);
        }
    }

    // ------------------------------------------------------------ worker

    fn start_worker(self: &Arc<Self>, st: &mut State) {
        if st.worker_running {
            return;
        }
        st.worker_running = true;
        let (inner, generation) = (self.clone(), st.generation);
        let _worker = std::thread::Builder::new().name("whisperer-worker".into()).spawn(move || inner.work(generation));
        #[cfg(test)]
        {
            st.worker_handle = Some(_worker.unwrap());
        }
    }

    fn work(self: Arc<Self>, generation: u64) {
        let g = Gen(Some(generation));
        loop {
            let job = {
                let mut st = lock(&self.state);
                loop {
                    if self.stale(&st, g) {
                        return;
                    }
                    if let Some(job) = st.jobs.pop_front() {
                        if job.epoch != st.epoch {
                            continue; // cancelled after it was queued
                        }
                        st.busy = true;
                        break job;
                    }
                    st = self.jobs_changed.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            };
            // Never let one bad job kill the worker.
            if let Err(e) = guarded(|| self.process(g, &job, "wav", Some(job.queued_at))) {
                self.emit_for(g, Event::notice(Severity::Error, format!("unexpected error: {e}")));
                self.set_phase(g, Phase::Idle, None);
            }
            let mut st = lock(&self.state);
            if !self.stale(&st, g) {
                st.busy = false;
                self.jobs_changed.notify_all();
            }
        }
    }

    fn save(&self, g: Gen, directory: &Path, audio: &[u8]) -> Option<PathBuf> {
        save_clip(directory, audio)
            .map_err(|e| {
                let message = format!("could not save the recording in {}: {e}", directory.display());
                self.emit_for(g, Event::notice(Severity::Warn, message));
            })
            .ok()
    }

    /// The recording as it is uploaded: trimmed and/or compressed when the settings ask for it.
    /// None: send the original. Any problem means that too.
    fn shrink(&self, g: Gen, s: &Settings, audio: &[u8], audio_format: &str) -> Option<(Vec<u8>, String)> {
        let wav_only = lock(&self.state).wav_only.contains(&s.model);
        let fmt = if wav_only { "wav" } else { s.audio_format.as_str() };
        if audio_format != "wav" || (fmt == "wav" && !s.trim_silence) {
            return None;
        }
        match crate::audio::prepare(audio, fmt, s.trim_silence) {
            Ok(p) => Some((p.data, p.format.to_string())),
            Err(crate::audio::AudioError::NotARecording(_)) => None, // someone else's file: upload it untouched
            Err(e) => {
                self.emit_for(
                    g,
                    Event::notice(Severity::Warn, format!("could not shrink the recording ({e}); sending it as WAV")),
                );
                None
            }
        }
    }

    fn process(&self, g: Gen, job: &Job, audio_format: &str, queued_at: Option<Instant>) -> Option<Dictation> {
        // A frozen copy: changes made while this dictation runs apply from the next one.
        let s = lock(&self.settings).clone();
        let result = self.process_with(g, &s, job, audio_format, queued_at);
        self.set_phase(g, Phase::Idle, None);
        result
    }

    fn process_with(
        &self,
        g: Gen,
        s: &Settings,
        job: &Job,
        audio_format: &str,
        queued_at: Option<Instant>,
    ) -> Option<Dictation> {
        let audio = &job.audio;
        let warn = |message: String| self.emit_for(g, Event::notice(Severity::Warn, message));
        let started = Instant::now();
        let queue_s = queued_at.map(|t| (started - t).as_secs_f64());
        let mut clip = job.source_clip.clone();
        if let (None, Some(dir), "wav") = (&clip, &s.save_dir, audio_format) {
            clip = self.save(g, dir, audio); // keep every clip, also when transcription fails
        }
        self.set_phase(g, Phase::Transcribing, Some(&s.model));
        let t = Instant::now();
        let shrunk = self.shrink(g, s, audio, audio_format);
        let request = |format: &str| SttRequest {
            model: s.model.clone(),
            audio_format: format.to_string(),
            language: s.language.clone(),
            keyterms: s.active_keyterms(),
            prompt: s.prompt.clone(),
            data_policy: s.data_policy.clone(),
            timeout: stt_timeout(job.seconds),
        };
        let transcribed = match &shrunk {
            None => self.world.transcribe(audio, &request(audio_format)),
            Some((data, format)) => match self.world.transcribe(data, &request(format)) {
                // The provider may not take this format: the recording as recorded always works.
                Err(refused) if refused.status == Some(400) => {
                    if self.is_stale(g) {
                        return None; // cancelled while the request was in flight: don't upload again
                    }
                    self.world.transcribe(audio, &request(audio_format)).inspect(|_| {
                        let mut st = lock(&self.state);
                        if !self.stale(&st, g) {
                            // Only a live job can change the next upload's format.
                            st.wav_only.insert(s.model.clone());
                            drop(st);
                            warn(format!(
                                "{} rejected the {format} upload ({refused}); sent WAV, and will for this model until restart",
                                s.model
                            ));
                        }
                    })
                }
                other => other,
            },
        };
        let res = match transcribed {
            Ok(res) => res,
            Err(e) => {
                if self.is_stale(g) {
                    return None;
                }
                if clip.is_none() && job.insert && audio_format == "wav" {
                    clip = self.save(g, &self.failed_dir, audio);
                }
                let kept =
                    clip.as_ref().map(|c| format!("; the recording is saved at {}", c.display())).unwrap_or_default();
                let retryable = clip.is_some();
                if let Some(c) = clip {
                    lock(&self.state).last_failed = Some((c, job.seconds));
                }
                let message = format!("transcription failed: {e}{kept}");
                self.emit_for(g, Event::Notice { message, level: Severity::Error, retryable });
                self.play(Sound::Error);
                return None;
            }
        };
        let stt_s = t.elapsed().as_secs_f64();
        if self.is_stale(g) {
            return None;
        }
        if res.keyterms_dropped {
            warn(if s.active_keyterms().is_empty() {
                format!("{} doesn't accept the prompt hint; transcribed without it", s.model)
            } else {
                format!(
                    "{} doesn't accept key terms; transcribed without them. Turn key terms off (k) to skip the retry.",
                    s.model
                )
            });
        }
        if let (Some(clip), true) = (&clip, s.save_dir.is_some())
            && let Err(e) = write_private(&clip.with_extension("draft.txt"), format!("{}\n", res.text).as_bytes())
        {
            warn(format!("could not save the draft transcript: {e}"));
        }
        if res.text.is_empty() {
            warn("empty transcript".into());
            return None;
        }

        let mut d = Dictation {
            raw: res.text.clone(),
            text: res.text.clone(),
            seconds: job.seconds,
            model: s.model.clone(),
            stt_cost: res.cost(),
            queue_s,
            stt_s: Some(stt_s),
            stt_provider: res.provider.clone(),
            ..Dictation::default()
        };
        if s.cleanup {
            self.set_phase(g, Phase::Cleaning, Some(&s.cleanup_model));
            let t = Instant::now();
            // Cleanup is optional: never lose the transcript to it.
            let done =
                guarded(|| self.world.cleanup(&res.text, &s.cleanup_request())).unwrap_or_else(|e| CleanupResult {
                    text: res.text.clone(),
                    problem: Some(format!("failed unexpectedly ({e})")),
                    ..CleanupResult::default()
                });
            d.cleanup_s = Some(t.elapsed().as_secs_f64());
            d.cleanup_model = Some(s.cleanup_model.clone());
            d.cleanup_cost = usage_cost(&done.usage);
            d.cleanup_provider = done.provider;
            d.cleanup_outcome = Some(match &done.problem {
                Some(problem) => {
                    warn(format!("cleanup {problem}; using raw transcript"));
                    format!("fallback: {problem}")
                }
                None if done.text != res.text => "changed".into(),
                None => "unchanged".into(),
            });
            d.text = done.text;
        }

        {
            let mut st = lock(&self.state);
            if self.stale(&st, g) {
                return None;
            }
            if job.source_clip.is_some() && st.last_failed.as_ref().map(|(p, _)| p) == job.source_clip.as_ref() {
                st.last_failed = None;
            }
        }
        let t = Instant::now();
        if job.copy_only {
            match self.world.copy(&d.text) {
                Ok(()) => self
                    .emit_for(g, Event::notice(Severity::Info, "Retried clip copied to the clipboard. Paste with ⌘V.")),
                Err(e) => {
                    self.emit_for(g, Event::notice(Severity::Error, format!("could not copy retried transcript: {e}")));
                    self.play(Sound::Error);
                }
            }
            d.insert_s = Some(t.elapsed().as_secs_f64());
        } else if job.insert {
            let text = format!("{}{}", d.text, if s.trailing_space { " " } else { "" });
            match self.world.insert(&text, &s.insert) {
                Ok(()) => d.inserted = true,
                Err(InsertError::NeedsPermission(message)) => warn(message),
                Err(InsertError::Failed(e)) => {
                    self.emit_for(g, Event::notice(Severity::Error, format!("could not insert text: {e}")));
                    self.play(Sound::Error);
                }
            }
            d.insert_s = Some(t.elapsed().as_secs_f64());
        }
        d.total_s = Some(started.elapsed().as_secs_f64() + queue_s.unwrap_or(0.0));
        lock(&self.state).session_cost += d.cost().unwrap_or(0.0);
        self.emit_for(g, Event::Dictation(Box::new(d.clone())));
        Some(d)
    }
}

fn cancel_cap(st: &mut State) {
    if let Some(t) = st.cap_timer.take() {
        t.cancel();
    }
}

struct ClearStopping<'a>(&'a Mutex<State>);

impl Drop for ClearStopping<'_> {
    fn drop(&mut self) {
        lock(self.0).stopping = false;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::openrouter::Usage;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;

    /// A 0.2 s tone, encoded like a recording.
    pub fn clip() -> Vec<u8> {
        let tone = |i| ((f64::from(i) * 440.0 * std::f64::consts::TAU / 16000.0).sin() * 8000.0) as i16;
        crate::audio::encode_wav(&(0..3200).map(tone).collect::<Vec<_>>(), 16000)
    }

    pub fn usage(cost: f64) -> Usage {
        serde_json::json!({ "cost": cost }).as_object().unwrap().clone()
    }

    pub type Transcribe = Box<dyn Fn(usize, &[u8], &SttRequest) -> Result<Transcript, ApiError> + Send + Sync>;
    pub type Cleanup = Box<dyn Fn(&str) -> CleanupResult + Send + Sync>;

    pub struct FakeWorld {
        pub transcribe: Transcribe,
        pub cleanup: Cleanup,
        pub insert_error: Option<InsertError>,
        pub on_play: Option<Box<dyn Fn(Sound) + Send + Sync>>,
        pub requests: Mutex<Vec<(SttRequest, Vec<u8>)>>,
        pub cleanups: Mutex<Vec<CleanupRequest>>,
        pub inserted: Mutex<Vec<(String, String)>>,
        pub copied: Mutex<Vec<String>>,
        pub sounds: Mutex<Vec<Sound>>,
        pub hotkey: Mutex<Option<(String, Callback, Option<Callback>)>>,
    }

    impl Default for FakeWorld {
        fn default() -> Self {
            FakeWorld {
                transcribe: says("um hello world"),
                cleanup: Box::new(|_| CleanupResult {
                    text: "Hello world.".into(),
                    usage: usage(0.0002),
                    provider: Some("DeepInfra".into()),
                    ..CleanupResult::default()
                }),
                insert_error: None,
                on_play: None,
                requests: Mutex::default(),
                cleanups: Mutex::default(),
                inserted: Mutex::default(),
                copied: Mutex::default(),
                sounds: Mutex::default(),
                hotkey: Mutex::default(),
            }
        }
    }

    pub fn heard(text: &str) -> Result<Transcript, ApiError> {
        Ok(Transcript { text: text.into(), usage: usage(0.001), ..Transcript::default() })
    }
    pub fn says(text: &'static str) -> Transcribe {
        Box::new(move |_, _, _| heard(text))
    }
    pub fn fails() -> Transcribe {
        Box::new(|_, _, _| Err(ApiError::http(503, "HTTP 503: down")))
    }

    struct NoListener;
    impl Listener for NoListener {
        fn stop(&self) {}
    }

    impl World for FakeWorld {
        fn transcribe(&self, audio: &[u8], req: &SttRequest) -> Result<Transcript, ApiError> {
            let n = {
                let mut requests = lock(&self.requests);
                requests.push((req.clone(), audio.to_vec()));
                requests.len()
            };
            (self.transcribe)(n, audio, req)
        }
        fn cleanup(&self, text: &str, req: &CleanupRequest) -> CleanupResult {
            lock(&self.cleanups).push(req.clone());
            (self.cleanup)(text)
        }
        fn insert(&self, text: &str, method: &str) -> Result<(), InsertError> {
            if let Some(e) = &self.insert_error {
                return Err(e.clone());
            }
            lock(&self.inserted).push((text.into(), method.into()));
            Ok(())
        }
        fn copy(&self, text: &str) -> Result<(), String> {
            lock(&self.copied).push(text.into());
            Ok(())
        }
        fn resolve_device(&self, _spec: Option<&str>) -> Option<InputDevice> {
            None
        }
        fn listen(&self, hotkey: &str, on: Callback, off: Option<Callback>) -> Result<Box<dyn Listener>, String> {
            if hotkey == "bad" {
                return Err("invalid hotkey 'bad'".into());
            }
            *lock(&self.hotkey) = Some((hotkey.into(), on, off));
            Ok(Box::new(NoListener))
        }
        fn play(&self, sound: Sound) {
            lock(&self.sounds).push(sound);
            if let Some(hook) = &self.on_play {
                hook(sound);
            }
        }
        fn host_app(&self) -> String {
            "TestTerm".into()
        }
    }

    pub type Hook = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

    pub struct FakeMic {
        pub recording: AtomicBool,
        pub seconds: f64,
        pub peak: u32,
        pub on_start: Hook,
        pub on_stop: Hook,
        pub stops: AtomicUsize,
        pub abandoned: AtomicBool,
    }
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    impl Default for FakeMic {
        fn default() -> Self {
            FakeMic {
                recording: AtomicBool::new(false),
                seconds: 1.5,
                peak: 3, // room noise is not a permission problem
                on_start: Box::new(|| Ok(())),
                on_stop: Box::new(|| Ok(())),
                stops: AtomicUsize::new(0),
                abandoned: AtomicBool::new(false),
            }
        }
    }

    impl Mic for FakeMic {
        fn start(&self, _: Option<&InputDevice>) -> Result<(), String> {
            (self.on_start)()?;
            self.recording.store(true, SeqCst);
            Ok(())
        }
        fn stop(&self) -> Result<(Vec<u8>, f64), String> {
            self.stops.fetch_add(1, SeqCst);
            let result = (self.on_stop)();
            self.recording.store(false, SeqCst);
            result.map(|()| (clip(), self.seconds))
        }
        fn recording(&self) -> bool {
            self.recording.load(SeqCst)
        }
        fn level(&self) -> f32 {
            0.1
        }
        fn peak(&self) -> u32 {
            self.peak
        }
        fn abandon(&self) {
            self.abandoned.store(true, SeqCst);
        }
    }

    struct Rig {
        engine: Engine,
        world: Arc<FakeWorld>,
        mic: Arc<FakeMic>,
        events: Arc<Mutex<Vec<Event>>>,
        dir: tempfile::TempDir,
    }

    fn rig(world: FakeWorld, mic: FakeMic, change: impl FnOnce(&mut Settings)) -> Rig {
        rig_with(world, mic, change, Duration::from_secs(5))
    }

    fn rig_with(world: FakeWorld, mic: FakeMic, change: impl FnOnce(&mut Settings), stop_deadline: Duration) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = Settings::load(&Config::for_test(dir.path())).unwrap();
        settings.model = "stt/model".into();
        settings.cleanup_model = "chat/model".into();
        settings.cleanup = false;
        change(&mut settings);
        let (world, mic, events) = (Arc::new(world), Arc::new(mic), Arc::new(Mutex::new(vec![])));
        let sink = events.clone();
        let engine = Engine::with_deadlines(
            Arc::new(Mutex::new(settings)),
            world.clone(),
            mic.clone(),
            dir.path().join("failed"),
            move |e| lock(&sink).push(e),
            Duration::from_secs(5),
            stop_deadline,
        );
        engine.start().unwrap();
        Rig { engine, world, mic, events, dir }
    }

    fn plain() -> Rig {
        rig(FakeWorld::default(), FakeMic::default(), |_| {})
    }

    impl Rig {
        fn press(&self) {
            self.engine.inner.call(Inner::toggle);
        }
        fn dictate(&self) {
            self.press();
            self.press();
        }
        fn enqueue(&self) {
            self.engine.inner.enqueue(clip(), 1.0, true, false, None, None);
        }
        fn worker_handle(&self) -> std::thread::JoinHandle<()> {
            lock(&self.engine.inner.state).worker_handle.take().unwrap()
        }
        fn wait_idle(&self) {
            self.engine.inner.call(|_, _| {});
            let until = Instant::now() + Duration::from_secs(5);
            while {
                let st = lock(&self.engine.inner.state);
                st.busy || !st.jobs.is_empty()
            } {
                assert!(Instant::now() < until, "the worker never finished");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        fn process(&self) -> Option<Dictation> {
            self.engine.process(&clip(), &ProcessOptions { seconds: 1.0, audio_format: "wav".into(), insert: true })
        }
        fn events(&self) -> Vec<Event> {
            lock(&self.events).clone()
        }
        fn phases(&self) -> Vec<Phase> {
            self.events()
                .iter()
                .filter_map(|e| if let Event::PhaseChanged { phase, .. } = e { Some(*phase) } else { None })
                .collect()
        }
        fn notices(&self, wanted: Severity) -> Vec<String> {
            self.events()
                .into_iter()
                .filter_map(|e| match e {
                    Event::Notice { message, level, .. } if level == wanted => Some(message),
                    _ => None,
                })
                .collect()
        }
        fn dictations(&self) -> Vec<Dictation> {
            self.events()
                .into_iter()
                .filter_map(|e| if let Event::Dictation(d) = e { Some(*d) } else { None })
                .collect()
        }
        fn inserted(&self) -> Vec<String> {
            lock(&self.world.inserted).iter().map(|(t, _)| t.clone()).collect()
        }
        fn requests(&self) -> Vec<SttRequest> {
            lock(&self.world.requests).iter().map(|(r, _)| r.clone()).collect()
        }
        fn last_failed(&self) -> Option<PathBuf> {
            lock(&self.engine.inner.state).last_failed.as_ref().map(|(p, _)| p.clone())
        }
        fn failed_clips(&self) -> usize {
            fs::read_dir(self.dir.path().join("failed")).map_or(0, |d| d.count())
        }
    }

    /// Blocks until released (at the latest after 5 s) and tells when it is reached.
    fn gate() -> (impl Fn() + Send + Sync + 'static, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (reached, reached_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let block = move || {
            let _ = reached.send(());
            let _ = lock(&release_rx).recv_timeout(Duration::from_secs(5));
        };
        (block, reached_rx, release)
    }

    const SOON: Duration = Duration::from_secs(5);

    // ------------------------------------------------------------ one dictation

    #[test]
    fn a_dictation_without_cleanup_inserts_the_raw_text() {
        let r = plain();
        let d = r.process().unwrap();
        assert_eq!((d.text.as_str(), d.inserted, &d.cleanup_model), ("um hello world", true, &None));
        assert_eq!(*lock(&r.world.inserted), [("um hello world".to_string(), "paste".to_string())]);
        assert_eq!(r.phases(), [Phase::Transcribing, Phase::Idle]);
        assert_eq!(d.cost(), Some(0.001));
        assert!(d.cleanup_s.is_none() && d.cleanup_outcome.is_none() && d.queue_s.is_none());
        assert_eq!(r.requests()[0].timeout, stt_timeout(1.0));
        assert!(lock(&r.world.cleanups).is_empty());
    }

    #[test]
    fn cleanup_replaces_the_text_and_its_cost_is_added() {
        let r = rig(FakeWorld::default(), FakeMic::default(), |s| {
            s.cleanup = true;
            s.cleanup_reasoning = "low".into();
            s.keyterms = vec!["Unisport".into()];
            s.trailing_space = true;
            s.data_policy = "deny".into();
        });
        let d = r.process().unwrap();
        assert_eq!((d.raw.as_str(), d.text.as_str()), ("um hello world", "Hello world."));
        assert_eq!(r.inserted(), ["Hello world. "]);
        let c = lock(&r.world.cleanups)[0].clone();
        assert_eq!((c.model.as_str(), c.reasoning.as_str(), c.data_policy.as_str()), ("chat/model", "low", "deny"));
        assert_eq!((c.keyterms, c.guide.as_deref()), (vec!["Unisport".to_string()], Some(DEFAULT_GUIDE)));
        assert_eq!((r.requests()[0].keyterms.len(), r.requests()[0].data_policy.as_str()), (1, "deny"));
        assert_eq!(r.phases(), [Phase::Transcribing, Phase::Cleaning, Phase::Idle]);
        assert!((d.cost().unwrap() - 0.0012).abs() < 1e-9 && (r.engine.session_cost() - 0.0012).abs() < 1e-9);
        assert_eq!((d.cleanup_outcome.as_deref(), d.cleanup_provider.as_deref()), (Some("changed"), Some("DeepInfra")));
    }

    #[test]
    fn switched_off_guide_and_key_terms_are_not_sent() {
        let r = rig(FakeWorld::default(), FakeMic::default(), |s| {
            s.cleanup = true;
            s.cleanup_guide = false;
            s.cleanup_guide_text = Some("my examples".into());
            s.keyterms = vec!["Kvasir".into()];
            s.use_keyterms = false;
        });
        r.process();
        assert!(r.requests()[0].keyterms.is_empty());
        let c = lock(&r.world.cleanups)[0].clone();
        assert!(c.keyterms.is_empty() && c.guide.is_none());
        lock(&r.engine.inner.settings).cleanup_guide = true;
        r.process();
        assert_eq!(
            lock(&r.world.cleanups)[1].guide.as_deref(),
            Some("my examples"),
            "and changes apply to the next one"
        );
    }

    #[test]
    fn a_cleanup_that_fails_or_panics_never_loses_the_transcript() {
        let problem = || CleanupResult {
            text: "um hello world".into(),
            problem: Some("timed out after 6s".into()),
            ..Default::default()
        };
        for (cleanup, outcome) in [
            (Box::new(move |_: &str| problem()) as Cleanup, "fallback: timed out after 6s"),
            (Box::new(|_: &str| panic!("boom")), "fallback: failed unexpectedly (boom)"),
            (Box::new(|t: &str| CleanupResult { text: t.into(), ..Default::default() }), "unchanged"),
        ] {
            let r = rig(FakeWorld { cleanup, ..Default::default() }, FakeMic::default(), |s| s.cleanup = true);
            let d = r.process().unwrap();
            assert_eq!(d.cleanup_outcome.as_deref(), Some(outcome));
            assert_eq!(r.inserted(), ["um hello world"]);
            assert_eq!(r.notices(Severity::Warn).len(), usize::from(outcome != "unchanged"));
        }
    }

    #[test]
    fn stage_timings_and_what_served_the_request_are_kept() {
        let transcribe: Transcribe =
            Box::new(|_, _, _| heard("hi").map(|t| Transcript { provider: Some("Azure".into()), ..t }));
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |s| s.cleanup = true);
        let job = Job { queued_at: Instant::now() - Duration::from_millis(500), ..job() };
        let d = r.engine.inner.process(Gen(None), &job, "wav", Some(job.queued_at)).unwrap();
        assert!(d.queue_s.unwrap() >= 0.5 && d.total_s.unwrap() >= d.queue_s.unwrap() + d.stt_s.unwrap());
        assert_eq!(d.stt_provider.as_deref(), Some("Azure"));
        assert!(d.timing_text().contains(" s (queue 0.5"), "{}", d.timing_text());
        assert_eq!(
            timing_text(Some(1.424), Some(0.01), Some(0.91), None, Some(0.126)),
            "1.42 s (transcribe 0.91 · paste 0.13)"
        );
        assert_eq!(timing_text(None, None, Some(1.0), None, None), "");
    }

    fn job() -> Job {
        Job {
            audio: clip(),
            seconds: 1.0,
            epoch: 0,
            queued_at: Instant::now(),
            insert: true,
            copy_only: false,
            source_clip: None,
        }
    }

    #[test]
    fn an_empty_transcript_is_not_inserted() {
        let r = rig(FakeWorld { transcribe: says(""), ..Default::default() }, FakeMic::default(), |_| {});
        assert_eq!(r.process(), None);
        assert!(r.inserted().is_empty() && r.notices(Severity::Warn) == ["empty transcript"]);
    }

    #[test]
    fn text_that_could_not_be_inserted_is_still_reported() {
        let world = |e| FakeWorld { insert_error: Some(e), ..Default::default() };
        let r = rig(world(InsertError::Failed("no focus".into())), FakeMic::default(), |_| {});
        assert!(!r.process().unwrap().inserted);
        assert_eq!(r.notices(Severity::Error), ["could not insert text: no focus"]);
        // A missing permission is a heads-up (the text is on the clipboard), not a failure.
        let r = rig(world(InsertError::NeedsPermission("Press ⌘V.".into())), FakeMic::default(), |_| {});
        assert!(!r.process().unwrap().inserted);
        assert_eq!(r.notices(Severity::Warn), ["Press ⌘V."]);
        assert!(!lock(&r.world.sounds).contains(&Sound::Error));
    }

    #[test]
    fn refused_key_terms_are_explained() {
        let transcribe: Transcribe =
            Box::new(|_, _, _| heard("hello").map(|t| Transcript { keyterms_dropped: true, ..t }));
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |s| {
            s.keyterms = vec!["Kvasir".into()]
        });
        r.process();
        assert!(r.notices(Severity::Warn)[0].contains("doesn't accept key terms"));
        lock(&r.engine.inner.settings).keyterms.clear();
        r.process();
        assert!(r.notices(Severity::Warn)[1].contains("doesn't accept the prompt hint"));
    }

    // ------------------------------------------------------------ upload format

    #[test]
    fn recordings_go_as_flac_and_other_files_untouched() {
        let r = plain();
        r.process();
        assert_eq!(r.requests()[0].audio_format, "flac");
        for (audio, format) in [(&b"MP3"[..], "mp3"), (b"RIFFnot a recording", "wav")] {
            let opts = ProcessOptions { seconds: 0.0, audio_format: format.into(), insert: false };
            assert!(!r.engine.process(audio, &opts).unwrap().inserted);
            let (req, sent) = lock(&r.world.requests).last().cloned().unwrap();
            assert_eq!((req.audio_format.as_str(), sent.as_slice()), (format, audio));
        }
        assert!(r.notices(Severity::Warn).is_empty());
    }

    #[test]
    fn a_model_that_refuses_the_format_gets_wav_for_the_session() {
        let transcribe: Transcribe = Box::new(|_, _, req| match req.audio_format.as_str() {
            "wav" => heard("ok"),
            _ => Err(ApiError::http(400, "HTTP 400: bad audio")),
        });
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |_| {});
        assert_eq!(r.process().unwrap().text, "ok");
        assert!(r.notices(Severity::Warn)[0].contains("rejected the flac upload"));
        r.process();
        let formats: Vec<_> = r.requests().into_iter().map(|r| r.audio_format).collect();
        assert_eq!(formats, ["flac", "wav", "wav"]);
    }

    #[test]
    fn a_400_about_something_else_does_not_blame_the_format() {
        let transcribe: Transcribe = Box::new(|_, _, _| Err(ApiError::http(400, "HTTP 400: bad language")));
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |_| {});
        r.process();
        r.process();
        let formats: Vec<_> = r.requests().into_iter().map(|r| r.audio_format).collect();
        assert_eq!(formats, ["flac", "wav", "flac", "wav"]);
        assert!(r.notices(Severity::Warn).is_empty());
    }

    // ------------------------------------------------------------ failures and retries

    #[test]
    fn a_failed_transcription_keeps_the_audio_and_can_be_retried() {
        let transcribe: Transcribe = Box::new(|n, a, r| if n <= 3 { fails()(n, a, r) } else { heard("fix") });
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |_| {});
        assert_eq!(r.process(), None);
        let path = r.last_failed().unwrap();
        assert_eq!(fs::read(&path).unwrap(), clip());
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let failure = r.events().into_iter().find(|e| matches!(e, Event::Notice { level: Severity::Error, .. }));
        let Some(Event::Notice { message, retryable: true, .. }) = failure else { panic!("{failure:?}") };
        assert_eq!(
            message,
            format!("transcription failed: HTTP 503: down; the recording is saved at {}", path.display())
        );
        assert_eq!(r.phases().last(), Some(&Phase::Idle));

        for _ in 0..2 {
            assert!(r.engine.retry_last_failed());
            r.wait_idle();
            assert_eq!((r.last_failed(), r.failed_clips()), (Some(path.clone()), 1), "the same file again");
        }
        assert!(r.engine.retry_last_failed());
        r.wait_idle();
        // Copied, never pasted into the dashboard the retry was started from.
        assert_eq!((r.inserted().len(), lock(&r.world.copied).clone()), (0, vec!["fix".to_string()]));
        assert!(r.last_failed().is_none() && !r.engine.retry_last_failed());
    }

    #[test]
    fn the_failed_clip_survives_other_dictations_and_a_cancelled_retry() {
        let (block, reached, release) = gate();
        let transcribe: Transcribe = Box::new(move |n, a, r| match n {
            1 => fails()(n, a, r),
            3 => {
                block();
                heard("late")
            }
            _ => heard("ok"),
        });
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |_| {});
        r.process();
        let failed = r.last_failed();
        assert!(failed.is_some() && r.process().is_some());
        assert_eq!(r.last_failed(), failed);
        assert!(r.engine.retry_last_failed());
        reached.recv_timeout(SOON).unwrap();
        let old_worker = r.worker_handle();
        assert!(r.engine.cancel());
        release.send(()).unwrap();
        old_worker.join().unwrap();
        assert_eq!(r.last_failed(), failed);
        assert!(r.engine.retry_last_failed());
        r.wait_idle();
        assert_eq!(*lock(&r.world.copied), ["ok"]);
        assert_eq!(r.last_failed(), None);
    }

    #[test]
    fn save_dir_keeps_every_clip_and_a_draft_and_is_optional() {
        let dir = tempfile::tempdir().unwrap();
        let clips = dir.path().join("clips");
        let r = rig(FakeWorld::default(), FakeMic::default(), |s| s.save_dir = Some(clips.clone()));
        r.process();
        let mut names: Vec<_> = fs::read_dir(&clips).unwrap().map(|e| e.unwrap().path()).collect();
        names.sort();
        assert_eq!(names.len(), 2);
        assert_eq!(fs::read_to_string(&names[0]).unwrap(), "um hello world\n");
        assert!(names[0].to_str().unwrap().ends_with(".draft.txt") && names[1].extension().unwrap() == "wav");

        let r = rig(FakeWorld { transcribe: fails(), ..Default::default() }, FakeMic::default(), |s| {
            s.save_dir = Some(clips.clone())
        });
        r.process();
        assert_eq!((fs::read_dir(&clips).unwrap().count(), r.failed_clips()), (3, 0), "kept in save_dir already");

        fs::write(dir.path().join("file"), "x").unwrap();
        let r = rig(FakeWorld::default(), FakeMic::default(), |s| s.save_dir = Some(dir.path().join("file/clips")));
        r.process();
        assert_eq!(r.inserted(), ["um hello world"]);
        assert!(r.notices(Severity::Warn)[0].starts_with("could not save the recording in "));
    }

    #[test]
    fn saved_clips_are_private_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let clips = dir.path().join("c");
        let paths: HashSet<_> = [b"a", b"b", b"c"].iter().map(|d| save_clip(&clips, *d).unwrap()).collect();
        assert_eq!(paths.len(), 3);
        assert_eq!(fs::metadata(&clips).unwrap().permissions().mode() & 0o777, 0o700);
    }

    // ------------------------------------------------------------ recording

    #[test]
    fn a_press_records_and_the_next_one_transcribes() {
        let r = plain();
        r.press();
        assert!(r.engine.recording() && r.events()[0] == Event::RecordingStarted);
        r.press();
        r.wait_idle();
        assert!(!r.engine.recording());
        assert!(r.events().contains(&Event::RecordingStopped { seconds: 1.5, accepted: true }));
        assert_eq!(r.dictations()[0].seconds, 1.5);
        assert_eq!(*lock(&r.world.sounds), [Sound::Start, Sound::Stop]);
    }

    #[test]
    fn too_short_and_purely_silent_recordings_are_not_sent() {
        let r = rig(FakeWorld::default(), FakeMic { seconds: 0.1, ..Default::default() }, |_| {});
        r.dictate();
        r.wait_idle();
        assert!(r.events().contains(&Event::RecordingStopped { seconds: 0.1, accepted: false }));
        assert!(r.requests().is_empty());

        let r = rig(FakeWorld::default(), FakeMic { peak: 0, ..Default::default() }, |_| {});
        r.dictate();
        r.wait_idle();
        assert!(r.requests().is_empty());
        let warning = &r.notices(Severity::Warn)[0];
        assert!(warning.contains("pure silence") && warning.contains("TestTerm"));
        assert_eq!(r.phases(), [Phase::Idle]);
    }

    #[test]
    fn recordings_are_processed_in_order_and_the_queue_is_shown() {
        let (block, reached, release) = gate();
        let transcribe: Transcribe = Box::new(move |n, _, _| {
            if n == 1 {
                block();
            }
            heard(if n == 1 { "first" } else { "second" })
        });
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |_| {});
        r.dictate();
        reached.recv_timeout(SOON).unwrap();
        r.dictate();
        let queued = Event::PhaseChanged { phase: Phase::Transcribing, model: Some("stt/model".into()), queued: 1 };
        assert!(r.events().contains(&queued));
        release.send(()).unwrap();
        r.wait_idle();
        assert_eq!(r.inserted(), ["first", "second"]);
    }

    #[test]
    fn a_missing_device_is_mentioned_and_the_default_used() {
        let r = rig(FakeWorld::default(), FakeMic::default(), |s| s.device = Some("USB Mic".into()));
        r.press();
        assert!(r.engine.recording());
        assert_eq!(r.notices(Severity::Warn), ["input 'USB Mic' not found, using system default"]);
    }

    #[test]
    fn microphone_errors_are_reported_and_leave_the_engine_usable() {
        let broken = FakeMic { on_start: Box::new(|| Err("permission denied".into())), ..Default::default() };
        let r = rig(FakeWorld::default(), broken, |_| {});
        r.press();
        assert!(!r.engine.recording() && !r.events().contains(&Event::RecordingStarted));
        assert_eq!(r.notices(Severity::Error), ["could not start recording: permission denied"]);

        let first = AtomicBool::new(true);
        let on_stop: Hook =
            Box::new(move || if first.swap(false, SeqCst) { Err("device vanished".into()) } else { Ok(()) });
        let r = rig(FakeWorld::default(), FakeMic { on_stop, ..Default::default() }, |_| {});
        r.dictate();
        assert_eq!(r.notices(Severity::Error), ["could not stop the recording: device vanished"]);
        assert!(!r.engine.recording());
        r.dictate();
        r.wait_idle();
        assert_eq!(r.inserted().len(), 1);
    }

    #[test]
    fn a_panic_neither_kills_the_worker_nor_the_audio_thread() {
        let transcribe: Transcribe = Box::new(|n, _, _| if n == 1 { panic!("boom") } else { heard("ok") });
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |_| {});
        r.engine.inner.call(|_, _| panic!("bang"));
        r.dictate();
        r.dictate();
        r.wait_idle();
        assert_eq!(r.notices(Severity::Error), ["microphone error: bang", "unexpected error: boom"]);
        assert_eq!(r.inserted(), ["ok"]);
    }

    #[test]
    fn the_recording_limit_stops_and_transcribes() {
        let r = plain();
        r.press();
        let seq = lock(&r.engine.inner.state).record_seq;
        r.engine.inner.auto_stop(seq - 1, 600); // the timer of an earlier recording
        r.engine.inner.call(|_, _| {});
        assert!(r.engine.recording());
        r.engine.inner.auto_stop(seq, 600);
        r.wait_idle();
        assert_eq!(r.notices(Severity::Warn), ["Reached 10m recording limit; stopping and transcribing."]);
        assert_eq!(r.inserted().len(), 1);
    }

    #[test]
    fn the_recording_limit_can_be_switched_off_and_fires_by_itself() {
        for (limit, stops) in [(0, 0), (1, 1)] {
            let r = rig(FakeWorld::default(), FakeMic::default(), |s| s.max_record_seconds = limit);
            r.press();
            r.engine.inner.call(|_, _| {});
            assert_eq!(lock(&r.engine.inner.state).cap_timer.is_some(), limit > 0);
            let until = Instant::now() + SOON;
            while r.mic.stops.load(SeqCst) < stops {
                assert!(Instant::now() < until, "the limit never fired");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn settings_changed_during_a_dictation_apply_from_the_next_one() {
        let (block, reached, release) = gate();
        let transcribe: Transcribe = Box::new(move |n, _, _| {
            if n == 1 {
                block();
            }
            heard("hello")
        });
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |_| {});
        r.dictate();
        reached.recv_timeout(SOON).unwrap();
        {
            let mut s = lock(&r.engine.inner.settings);
            (s.cleanup, s.trailing_space, s.insert) = (true, true, "type".into());
        }
        release.send(()).unwrap();
        r.wait_idle();
        r.dictate();
        r.wait_idle();
        assert_eq!(
            *lock(&r.world.inserted),
            [("hello".into(), "paste".into()), ("Hello world. ".into(), "type".into())]
        );
    }

    #[test]
    fn a_failed_clip_that_is_gone_is_forgotten() {
        let r = rig(FakeWorld { transcribe: fails(), ..Default::default() }, FakeMic::default(), |_| {});
        r.enqueue();
        r.wait_idle();
        std::fs::remove_file(r.last_failed().unwrap()).unwrap();
        assert!(!r.engine.retry_last_failed());
        assert!(r.notices(Severity::Error).last().unwrap().starts_with("could not read saved clip "));
        assert_eq!(r.last_failed(), None);
    }

    #[test]
    fn hold_mode_records_while_the_hotkey_is_down() {
        let r = rig(FakeWorld::default(), FakeMic::default(), |s| {
            s.mode = "hold".into();
            s.hotkey = "<f13>".into();
        });
        let (spec, on, off) = lock(&r.world.hotkey).take().unwrap();
        assert_eq!(spec, "<f13>");
        on(); // only posts to the audio thread
        r.wait_idle();
        assert!(r.engine.recording());
        off.unwrap()();
        r.wait_idle();
        assert_eq!(r.dictations().len(), 1);
        lock(&r.engine.inner.settings).hotkey = "bad".into();
        assert_eq!(r.engine.restart_listener(), Err("invalid hotkey 'bad'".into()));
        assert!(r.engine.listener_alive(), "the old one stays");
    }

    #[test]
    fn a_mic_test_records_nothing() {
        let r = plain();
        let (tx, rx) = mpsc::channel();
        let started = tx.clone();
        r.engine.start_mic_test(None, move |e| started.send((None, e)).unwrap());
        assert_eq!(rx.recv_timeout(SOON).unwrap(), (None, None));
        assert!(r.mic.recording() && !r.engine.recording());
        r.engine.stop_mic_test(move |peak, e| tx.send((peak, e)).unwrap());
        assert_eq!(rx.recv_timeout(SOON).unwrap(), (Some(3), None));
        assert!(r.events().is_empty() && r.requests().is_empty());
    }

    // ------------------------------------------------------------ cancelling

    #[test]
    fn cancel_while_recording_discards_it() {
        let r = plain();
        r.press();
        assert!(r.engine.cancel());
        assert!(!r.engine.recording(), "at once, before the stream is actually stopped");
        r.wait_idle();
        assert!(!r.mic.recording() && r.requests().is_empty());
        assert_eq!(r.notices(Severity::Info), ["stopped; nothing inserted"]);
        assert!(!r.engine.cancel(), "nothing left to stop");
    }

    #[test]
    fn cancel_during_a_request_drops_its_result_and_frees_the_worker() {
        let (block, reached, release) = gate();
        let transcribe: Transcribe = Box::new(move |n, _, _| {
            if n == 1 {
                block();
                return heard("stale text");
            }
            heard("fresh text")
        });
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |_| {});
        r.enqueue();
        reached.recv_timeout(SOON).unwrap();
        let old_worker = r.worker_handle();
        assert!(r.engine.cancel());
        r.enqueue(); // runs at once on a new worker
        r.wait_idle();
        assert_eq!(r.inserted(), ["fresh text"]);
        release.send(()).unwrap();
        old_worker.join().unwrap();
        assert_eq!(r.inserted(), ["fresh text"]);
        assert_eq!(r.dictations().len(), 1);
    }

    #[test]
    fn cancellation_stops_format_fallback_and_keeps_the_next_upload_compressed() {
        for cancel_during in ["flac", "wav"] {
            let (block, reached, release) = gate();
            let blocked_request = if cancel_during == "flac" { 1 } else { 2 };
            let transcribe: Transcribe = Box::new(move |n, _, _| {
                if n == blocked_request {
                    block();
                }
                if n == 1 { Err(ApiError::http(400, "bad format")) } else { heard("ok") }
            });
            let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |_| {});
            r.enqueue();
            reached.recv_timeout(SOON).unwrap();
            let old_worker = r.worker_handle();
            assert!(r.engine.cancel());
            release.send(()).unwrap();
            old_worker.join().unwrap();

            let formats = || r.requests().into_iter().map(|req| req.audio_format).collect::<Vec<_>>();
            let expected: &[&str] = if cancel_during == "flac" { &["flac"] } else { &["flac", "wav"] };
            assert_eq!(formats(), expected, "cancel during {cancel_during}");
            assert!(r.inserted().is_empty() && r.dictations().is_empty());
            assert!(r.notices(Severity::Warn).is_empty());
            r.enqueue();
            r.wait_idle();
            assert_eq!(formats().last().unwrap(), "flac");
            assert_eq!(r.inserted(), ["ok"]);
        }
    }

    #[test]
    fn cancel_while_the_microphone_starts_or_stops() {
        let (block, reached, release) = gate();
        let on_start: Hook = Box::new(move || {
            block();
            Ok(())
        });
        let r = rig(FakeWorld::default(), FakeMic { on_start, ..Default::default() }, |_| {});
        r.engine.inner.post(Box::new(Inner::start_recording), None);
        reached.recv_timeout(SOON).unwrap();
        assert!(r.engine.cancel());
        release.send(()).unwrap();
        r.wait_idle();
        assert!(!r.mic.recording() && !r.engine.recording() && r.mic.stops.load(SeqCst) == 1);
        assert!(!r.events().contains(&Event::RecordingStarted));
        assert_eq!(r.phases().last(), Some(&Phase::Idle));

        let (block, reached, release) = gate();
        let on_stop: Hook = Box::new(move || {
            block();
            Ok(())
        });
        let r = rig(FakeWorld::default(), FakeMic { on_stop, ..Default::default() }, |_| {});
        r.press();
        let (_, hotkey, _) = lock(&r.world.hotkey).take().unwrap();
        let t = Instant::now();
        hotkey(); // hangs on the audio thread, not here
        reached.recv_timeout(SOON).unwrap();
        r.engine.cancel();
        assert!(t.elapsed() < Duration::from_secs(1), "neither waits for the microphone");
        release.send(()).unwrap();
        r.wait_idle();
        assert!(!r.engine.audio_stuck() && r.inserted().is_empty());
    }

    #[test]
    fn shutdown_drops_queued_work() {
        let (block, reached, release) = gate();
        let transcribe: Transcribe = Box::new(move |_, _, _| {
            block();
            heard("late")
        });
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic::default(), |_| {});
        r.enqueue();
        reached.recv_timeout(SOON).unwrap();
        r.enqueue();
        let old_worker = r.worker_handle();
        r.engine.shutdown();
        release.send(()).unwrap();
        old_worker.join().unwrap();
        assert!(r.inserted().is_empty() && r.requests().len() == 1 && !r.engine.active());
    }

    #[test]
    fn a_microphone_that_never_answers_is_reported_and_blocks_nobody() {
        let (block, _reached, release) = gate();
        let on_stop: Hook = Box::new(move || {
            block();
            Ok(())
        });
        let mic = FakeMic { on_stop, ..Default::default() };
        let r = rig_with(FakeWorld::default(), mic, |_| {}, Duration::from_millis(30));
        r.dictate(); // returns once the deadline passes
        assert!(r.engine.audio_stuck() && !r.engine.recording() && r.mic.abandoned.load(SeqCst));
        assert!(r.notices(Severity::Error)[0].contains("stuck while stopping"));
        assert_eq!(r.phases().last(), Some(&Phase::Idle));
        let (_, hotkey, _) = lock(&r.world.hotkey).take().unwrap();
        hotkey();
        assert_eq!(r.notices(Severity::Error).last().unwrap(), STUCK_AGAIN);
        let (tx, rx) = mpsc::channel();
        r.engine.start_mic_test(None, move |e| tx.send(e).unwrap());
        assert_eq!(rx.recv_timeout(SOON).unwrap().as_deref(), Some(STUCK_AGAIN));
        r.engine.shutdown();
        release.send(()).unwrap();
    }

    #[test]
    fn cancel_between_stop_and_enqueue_drops_the_clip() {
        // Window 1: cancel() while play(Sound::Stop) runs after mic.stop().
        let (block, reached, release) = gate();
        let once = AtomicBool::new(true);
        let on_play = Box::new(move |sound| {
            if sound == Sound::Stop && once.swap(false, SeqCst) {
                block();
            }
        });
        let r = rig(FakeWorld { on_play: Some(on_play), ..Default::default() }, FakeMic::default(), |_| {});
        r.press();
        let (_, hotkey, _) = lock(&r.world.hotkey).take().unwrap();
        hotkey();
        reached.recv_timeout(SOON).unwrap();
        assert!(r.engine.active());
        assert!(r.engine.cancel());
        release.send(()).unwrap();
        r.wait_idle();
        assert!(r.requests().is_empty() && r.inserted().is_empty());

        // Window 2: cancel() while emit(RecordingStopped) runs right before enqueue().
        let (block, reached, release) = gate();
        let dir = tempfile::tempdir().unwrap();
        let mut settings = Settings::load(&Config::for_test(dir.path())).unwrap();
        settings.model = "stt/model".into();
        settings.cleanup = false;
        let world = Arc::new(FakeWorld::default());
        let mic = Arc::new(FakeMic::default());
        let events = Arc::new(Mutex::new(vec![]));
        let sink = events.clone();
        let once = AtomicBool::new(true);
        let engine = Engine::with_deadlines(
            Arc::new(Mutex::new(settings)),
            world.clone(),
            mic.clone(),
            dir.path().join("failed"),
            move |e| {
                let hit = matches!(e, Event::RecordingStopped { accepted: true, .. });
                lock(&sink).push(e);
                if hit && once.swap(false, SeqCst) {
                    block();
                }
            },
            Duration::from_secs(5),
            Duration::from_secs(5),
        );
        engine.start().unwrap();
        engine.inner.call(Inner::toggle);
        let (_, hotkey, _) = lock(&world.hotkey).take().unwrap();
        hotkey();
        reached.recv_timeout(SOON).unwrap();
        assert!(engine.active());
        assert!(engine.cancel());
        release.send(()).unwrap();
        engine.inner.call(|_, _| {});
        assert!(!engine.active());
        assert!(lock(&world.requests).is_empty() && lock(&world.inserted).is_empty());
    }

    #[test]
    fn hotkey_during_mic_test_does_not_stop_or_transcribe() {
        // Toggle mode: pressing the hotkey must leave an active mic test alone.
        let r = plain();
        let (tx, rx) = mpsc::channel();
        let started = tx.clone();
        r.engine.start_mic_test(None, move |e| started.send((None, e)).unwrap());
        assert_eq!(rx.recv_timeout(SOON).unwrap(), (None, None));
        r.press();
        r.press();
        assert!(r.mic.recording() && !r.engine.recording());
        assert_eq!(r.mic.stops.load(SeqCst), 0);
        assert!(r.events().is_empty() && r.requests().is_empty() && r.inserted().is_empty());
        r.engine.stop_mic_test(move |peak, e| tx.send((peak, e)).unwrap());
        assert_eq!(rx.recv_timeout(SOON).unwrap(), (Some(3), None));

        // Hold mode: press and release must leave an active mic test alone.
        let r = rig(FakeWorld::default(), FakeMic::default(), |s| s.mode = "hold".into());
        let (_, on, off) = lock(&r.world.hotkey).take().unwrap();
        let (tx, rx) = mpsc::channel();
        let started = tx.clone();
        r.engine.start_mic_test(None, move |e| started.send((None, e)).unwrap());
        assert_eq!(rx.recv_timeout(SOON).unwrap(), (None, None));
        on();
        off.unwrap()();
        r.engine.inner.call(|_, _| {});
        assert!(r.mic.recording() && !r.engine.recording());
        assert_eq!(r.mic.stops.load(SeqCst), 0);
        assert!(r.events().is_empty() && r.requests().is_empty() && r.inserted().is_empty());
        r.engine.stop_mic_test(move |peak, e| tx.send((peak, e)).unwrap());
        assert_eq!(rx.recv_timeout(SOON).unwrap(), (Some(3), None));
    }

    #[test]
    fn start_mic_test_during_active_dictation_clears_recording_and_cap_timer() {
        let r = rig(FakeWorld::default(), FakeMic::default(), |s| s.max_record_seconds = 60);
        r.press();
        assert!(r.engine.recording());
        assert!(lock(&r.engine.inner.state).cap_timer.is_some());

        let (tx, rx) = mpsc::channel();
        r.engine.start_mic_test(None, move |e| tx.send(e).unwrap());
        assert_eq!(rx.recv_timeout(SOON).unwrap(), None);
        assert!(!r.engine.recording() && r.mic.recording());
        assert!(lock(&r.engine.inner.state).cap_timer.is_none());
        assert!(r.requests().is_empty() && r.inserted().is_empty());

        let (tx, rx) = mpsc::channel();
        r.engine.stop_mic_test(move |peak, e| tx.send((peak, e)).unwrap());
        assert_eq!(rx.recv_timeout(SOON).unwrap(), (Some(3), None));
        assert!(r.requests().is_empty() && r.inserted().is_empty());
    }

    #[test]
    fn busy_worker_phase_is_not_clobbered_by_silence_stop_error_or_overdue() {
        // Pure silence during an active worker job must restore the busy phase, not emit Idle.
        let (block, reached, release) = gate();
        let transcribe: Transcribe = Box::new(move |_, _, _| {
            block();
            heard("first")
        });
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic { peak: 0, ..Default::default() }, |_| {});
        r.enqueue();
        reached.recv_timeout(SOON).unwrap();
        r.dictate();
        assert!(r.notices(Severity::Warn).iter().any(|m| m.contains("pure silence")));
        assert_eq!(r.phases(), [Phase::Transcribing, Phase::Transcribing]);
        assert_eq!(lock(&r.engine.inner.state).phase, Some((Phase::Transcribing, Some("stt/model".into()))));
        release.send(()).unwrap();
        r.wait_idle();
        assert_eq!(r.phases(), [Phase::Transcribing, Phase::Transcribing, Phase::Idle]);
        assert_eq!(r.inserted(), ["first"]);

        // Stop error during an active worker job must restore the busy phase, not emit Idle.
        let (block, reached, release) = gate();
        let transcribe: Transcribe = Box::new(move |_, _, _| {
            block();
            heard("first")
        });
        let on_stop: Hook = Box::new(|| Err("device vanished".into()));
        let r = rig(FakeWorld { transcribe, ..Default::default() }, FakeMic { on_stop, ..Default::default() }, |_| {});
        r.enqueue();
        reached.recv_timeout(SOON).unwrap();
        r.dictate();
        assert!(r.notices(Severity::Error).iter().any(|m| m.contains("device vanished")));
        assert_eq!(r.phases(), [Phase::Transcribing, Phase::Transcribing]);
        assert_eq!(lock(&r.engine.inner.state).phase, Some((Phase::Transcribing, Some("stt/model".into()))));
        release.send(()).unwrap();
        r.wait_idle();
        assert_eq!(r.phases(), [Phase::Transcribing, Phase::Transcribing, Phase::Idle]);
        assert_eq!(r.inserted(), ["first"]);

        // Overdue mic call during an active worker job must restore the busy phase, not emit Idle.
        let (block_stt, reached_stt, release_stt) = gate();
        let (block_stop, _reached_stop, release_stop) = gate();
        let transcribe: Transcribe = Box::new(move |_, _, _| {
            block_stt();
            heard("first")
        });
        let on_stop: Hook = Box::new(move || {
            block_stop();
            Ok(())
        });
        let r = rig_with(
            FakeWorld { transcribe, ..Default::default() },
            FakeMic { on_stop, ..Default::default() },
            |_| {},
            Duration::from_millis(30),
        );
        r.enqueue();
        reached_stt.recv_timeout(SOON).unwrap();
        r.dictate();
        assert!(r.engine.audio_stuck());
        assert!(r.notices(Severity::Error).iter().any(|m| m.contains("stuck while stopping")));
        assert_eq!(r.phases(), [Phase::Transcribing, Phase::Transcribing]);
        assert_eq!(lock(&r.engine.inner.state).phase, Some((Phase::Transcribing, Some("stt/model".into()))));
        release_stt.send(()).unwrap();
        r.wait_idle();
        assert_eq!(r.phases(), [Phase::Transcribing, Phase::Transcribing, Phase::Idle]);
        assert_eq!(r.inserted(), ["first"]);
        r.engine.shutdown();
        release_stop.send(()).unwrap();
    }

    #[test]
    fn process_without_insert_does_not_save_failed_wav() {
        let r = rig(FakeWorld { transcribe: fails(), ..Default::default() }, FakeMic::default(), |_| {});
        let opts = ProcessOptions { seconds: 1.0, audio_format: "wav".into(), insert: false };
        assert_eq!(r.engine.process(&clip(), &opts), None);
        assert_eq!(r.failed_clips(), 0);
        assert_eq!(r.last_failed(), None);
        let failure = r.events().into_iter().find(|e| matches!(e, Event::Notice { level: Severity::Error, .. }));
        let Some(Event::Notice { message, retryable: false, .. }) = failure else { panic!("{failure:?}") };
        assert!(!message.contains("saved at"), "{message}");
    }
}
