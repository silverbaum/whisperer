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

use std::any::Any;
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
use crate::util::{Timer, lock, make_dirs, write_private};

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

/// A running global hotkey listener. Dropping it does not stop it.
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
    /// The worker is processing a recording.
    busy: bool,
    phase: Option<(Phase, Option<String>)>,
    recording: bool,
    /// True while Mic::start() is running.
    starting: bool,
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

    /// True while recording, starting the mic, processing, or with queued work.
    pub fn active(&self) -> bool {
        let st = lock(&self.inner.state);
        st.recording || st.starting || st.busy || !st.jobs.is_empty()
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
                let result = (|| {
                    if inner.mic.recording() {
                        inner.watch("stopping", inner.stop_deadline, || inner.mic.stop())?;
                    }
                    inner.watch("starting", inner.start_deadline, || {
                        inner.mic.start(inner.world.resolve_device(device.as_deref()).as_ref())
                    })
                })();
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
                self.inner.enqueue(wav, seconds, false, true, Some(path));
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

    // ------------------------------------------------------------ cancelling

    /// Drop the recording, queued jobs and the running job's result.
    fn abandon(self: &Arc<Self>) -> bool {
        let mut st = lock(&self.state);
        let mut stopped = false;
        cancel_cap(&mut st);
        if st.recording || st.starting {
            st.recording = false;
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
            if let Err(e) = catch_unwind(AssertUnwindSafe(|| (cmd.run)(&self, cmd.ticket.epoch))) {
                self.emit(Event::notice(Severity::Error, format!("microphone error: {}", panic_text(&*e))));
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
        self.emit(Event::idle());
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
        if self.mic.recording() { self.stop_recording(epoch) } else { self.start_recording(epoch) }
    }

    fn discard(self: &Arc<Self>) {
        cancel_cap(&mut lock(&self.state));
        if self.mic.recording() {
            let _ = self.watch("stopping", self.stop_deadline, || self.mic.stop());
        }
        let idle = {
            let mut st = lock(&self.state);
            st.recording = false;
            !st.busy && st.jobs.is_empty()
        };
        if idle {
            self.set_phase(Gen(None), Phase::Idle, None);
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
                let span =
                    if limit >= 60 && limit % 60 == 0 { format!("{}m", limit / 60) } else { format!("{limit}s") };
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
        cancel_cap(&mut lock(&self.state));
        if !self.mic.recording() {
            return;
        }
        let stopped = self.watch("stopping", self.stop_deadline, || self.mic.stop());
        let (wav, seconds) = {
            let mut st = lock(&self.state);
            if st.audio_stuck {
                return;
            }
            match stopped {
                Ok(_) if st.epoch != epoch => return, // cancelled while stopping
                Ok(clip) => {
                    st.recording = false;
                    clip
                }
                Err(e) => {
                    st.recording = false;
                    drop(st);
                    self.emit(Event::notice(Severity::Error, format!("could not stop the recording: {e}")));
                    self.play(Sound::Error);
                    self.emit(Event::idle());
                    return;
                }
            }
        };
        self.play(Sound::Stop);
        let accepted = seconds >= MIN_SECONDS;
        self.emit(Event::RecordingStopped { seconds, accepted });
        if !accepted {
            return;
        }
        if self.mic.peak() == 0 {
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
            self.emit(Event::idle());
            return;
        }
        self.enqueue(wav, seconds, true, false, None);
    }

    fn enqueue(&self, audio: Vec<u8>, seconds: f64, insert: bool, copy_only: bool, source_clip: Option<PathBuf>) {
        let again = {
            let mut st = lock(&self.state);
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
        let _ = std::thread::Builder::new().name("whisperer-worker".into()).spawn(move || inner.work(generation));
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
            if let Err(e) = catch_unwind(AssertUnwindSafe(|| self.process(g, &job, "wav", Some(job.queued_at)))) {
                self.emit_for(g, Event::notice(Severity::Error, format!("unexpected error: {}", panic_text(&*e))));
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
                    self.world.transcribe(audio, &request(audio_format)).inspect(|_| {
                        // It did: send this model WAV for the rest of the session instead of
                        // asking twice each time.
                        lock(&self.state).wav_only.insert(s.model.clone());
                        warn(format!(
                            "{} rejected the {format} upload ({refused}); sent WAV, and will for this model until restart",
                            s.model
                        ));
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
                if clip.is_none() && audio_format == "wav" {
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
        if let (Some(clip), true) = (&clip, s.save_dir.is_some()) {
            if let Err(e) = write_private(&clip.with_extension("draft.txt"), format!("{}\n", res.text).as_bytes()) {
                warn(format!("could not save the draft transcript: {e}"));
            }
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
            let done = catch_unwind(AssertUnwindSafe(|| self.world.cleanup(&res.text, &s.cleanup_request())))
                .unwrap_or_else(|e| CleanupResult {
                    text: res.text.clone(),
                    problem: Some(format!("failed unexpectedly ({})", panic_text(&*e))),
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

fn panic_text(e: &(dyn Any + Send)) -> String {
    e.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| e.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "internal error".into())
}
