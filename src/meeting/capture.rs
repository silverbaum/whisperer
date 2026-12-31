//! Capture of a meeting: the microphone (an `AudioQueue`, as in dictation) and what the Mac plays
//! (`tap`), macOS 15+.
//!
//! CoreAudio calls both back on threads that must not wait, while a finished chunk is encoded and
//! written by whoever delivers its last buffer. So the callbacks only queue a copy, and one thread
//! of ours feeds the meeting. Both sides stamp their audio with the host clock, which keeps them in
//! step. A third thread opens the devices, and again when one stops working or the microphone to use
//! changes: a gap in one channel beats the end of the recording.

use std::f64::consts::PI;
use std::ffi::{c_char, c_void};
use std::ptr::{NonNull, null};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use objc2_core_audio_types::{AudioTimeStamp, AudioTimeStampFlags};
use objc2_core_foundation::{CFNumber, CFRetained, CFString, CFType};
use objc2_foundation::{NSOperatingSystemVersion, NSProcessInfo};

use super::chunker::Channel;
use super::tap::Tap;
use crate::devices::{self, InputDevice};
use crate::recorder;
use crate::util::{guarded, lock};

pub const SAMPLE_RATE: u32 = 16_000;
/// CoreAudio can hang; then its thread is left behind.
const START_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(4);
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// A single call to CoreAudio that takes this long is told: until it returns, no device is opened again.
const HUNG_AFTER: Duration = Duration::from_secs(10);
/// Reported in `ChannelHealth::problem` while CoreAudio hangs in a keeper call.
pub(super) const UNRESPONSIVE: &str = "CoreAudio isn't responding";
/// If it takes this long and neither side has delivered anything meanwhile, the capture is over.
const DEAD_AFTER: Duration = Duration::from_secs(30);
/// Both sides deliver many buffers a second, silent or not. A Bluetooth microphone may need a
/// moment to get going.
const STALLED_AFTER: Duration = Duration::from_secs(5);
/// Between two attempts to open the same side.
const RETRY_EVERY: Duration = Duration::from_secs(3);
/// The longest between two attempts to open a better microphone that can't be, while another works.
const REFUSED_MAX: Duration = Duration::from_secs(60);
/// A microphone that opened but delivered nothing is only taken for this long if there is no other.
const AVOID_FOR: Duration = Duration::from_secs(60);
/// Buffers waiting for the meeting, over two minutes of them. More than any chunk takes to encode;
/// a disk that hangs for longer must not fill the memory.
const BACKLOG: usize = 16_384;
/// Another app had an output running for this long and we never heard anything of it.
const DEAF_AFTER: Duration = Duration::from_secs(30);
/// The microphone in use has delivered nothing but digital silence for this long.
const MUTE_AFTER: Duration = Duration::from_secs(30);
/// The same since the last sound: open a new tap. On macOS 26 one can go silent for good while its
/// callbacks go on, and only a new tap on a new device brings the sound back. The app may also really
/// be silent. Then a new tap costs nothing, but the next one gets twice the time, up to a limit.
const SILENT_AFTER: Duration = Duration::from_secs(10);
const SILENT_AFTER_MAX: Duration = Duration::from_secs(60);

/// Mono 16 kHz samples in [-1, 1] of one channel, and the host time of the first in seconds.
pub type OnBuffer = Box<dyn FnMut(Channel, &[f32], f64) + Send>;

/// How a running capture is doing.
#[derive(Clone, Debug, Default)]
pub struct Health {
    /// The capture is over, for this reason.
    pub error: Option<String>,
    pub mic: ChannelHealth,
    pub system: ChannelHealth,
    /// Nothing but digital silence has come from the Mac since the start, although an app is playing.
    /// That is what a missing permission looks like; an app may also really be silent.
    pub deaf: bool,
    /// Nothing but digital silence has come from the microphone since it was opened: it is muted, or
    /// the Mac's own under a closed lid. It stays in use: whoever muted it doesn't want another one on.
    pub mute: bool,
    /// Buffers lost, and why the latest one was.
    pub callback_errors: usize,
    pub callback_error: String,
}

#[derive(Clone, Debug, Default)]
pub struct ChannelHealth {
    /// When the latest audio buffer arrived.
    pub last_buffer: Option<Instant>,
    /// Why the device couldn't be opened again, or that CoreAudio hangs, while that is so. What is open
    /// may still deliver.
    pub problem: Option<String>,
}

pub trait Capture {
    /// Why the chosen microphone couldn't be opened, if it couldn't: until it can, the system default is
    /// used.
    fn start(&mut self) -> Result<Option<String>, String>;
    fn stop(&mut self);
    fn health(&self) -> Health;
    /// The name of the microphone that was opened last, which needn't be the chosen one.
    fn microphone(&self) -> Option<String> {
        None
    }
}

pub fn available() -> bool {
    let version = NSOperatingSystemVersion { majorVersion: 15, minorVersion: 0, patchVersion: 0 };
    NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(version)
}

// ---------------------------------------------------------------- from the devices

pub(super) struct Block {
    pub channel: Channel,
    pub samples: Vec<f32>,
    pub rate: f64,
    /// Host time of the first sample, in seconds.
    pub at: f64,
}

/// When the recording ends. Whoever learns first that it does says so: opening and closing
/// the devices or saving a chunk may take seconds, and nothing recorded meanwhile may be kept.
#[derive(Clone, Default)]
pub struct End(Arc<OnceLock<Moment>>);

/// The same moment on three clocks.
#[derive(Clone, Copy)]
struct Moment {
    /// Host time in seconds.
    host: f64,
    instant: Instant,
    wall: SystemTime,
}

impl End {
    /// It ends now, unless it already has.
    pub fn now(&self) {
        self.0.get_or_init(|| Moment { host: host_now(), instant: Instant::now(), wall: SystemTime::now() });
    }

    /// When it ended; None if it hasn't.
    pub fn instant(&self) -> Option<Instant> {
        self.0.get().map(|end| end.instant)
    }

    /// The same by the clock on the wall.
    pub fn wall(&self) -> Option<SystemTime> {
        self.0.get().map(|end| end.wall)
    }
}

/// Whether audio can be at this rate; a device that is going away may say anything.
pub(super) fn valid_rate(rate: f64) -> bool {
    (1_000.0..=1_000_000.0).contains(&rate)
}

/// Where the callbacks of one stream put their audio. What others look at meanwhile is atomic: a callback
/// must not wait for a thread that was interrupted while holding a lock.
pub struct Source {
    side: Arc<Shared>,
    /// Anything but digital silence from this stream since the keeper last looked.
    heard: AtomicBool,
}

/// What all streams of one side have in common, whichever device they come from.
struct Shared {
    channel: Channel,
    end: End,
    /// None once the capture has stopped. Only locked by the callbacks, and once to close it.
    queue: Mutex<Option<SyncSender<Block>>>,
    made: Instant,
    /// When the latest buffer came, in nanoseconds since `made`; 0 if none has.
    last: AtomicU64,
    /// Buffers there was no room for.
    dropped: AtomicUsize,
}

impl Source {
    pub(super) fn new(channel: Channel, queue: SyncSender<Block>, end: End) -> Arc<Self> {
        let side = Shared {
            channel,
            end,
            queue: Mutex::new(Some(queue)),
            made: Instant::now(),
            last: AtomicU64::new(0),
            dropped: AtomicUsize::new(0),
        };
        Arc::new(Source { side: Arc::new(side), heard: AtomicBool::new(false) })
    }

    /// For another stream of the same side: the audio goes to the same place, but whether there was any
    /// sound is told apart, as two streams may be open at once.
    fn branch(&self) -> Arc<Self> {
        Arc::new(Source { side: self.side.clone(), heard: AtomicBool::new(false) })
    }

    fn arrived(&self, at: Instant) {
        let since = at.saturating_duration_since(self.side.made).as_nanos() as u64;
        self.side.last.store(since.max(1), Ordering::Relaxed);
    }

    /// When the latest buffer came.
    fn last(&self) -> Option<Instant> {
        let since = self.side.last.load(Ordering::Relaxed);
        (since > 0).then(|| self.side.made + Duration::from_nanos(since))
    }

    pub fn push(&self, samples: Vec<f32>, rate: f64, when: Option<&AudioTimeStamp>) {
        if samples.is_empty() {
            return;
        }
        // The first buffer of an AudioQueue has no time: it ends about now.
        let at = host_time(when).unwrap_or_else(|| {
            let duration = if valid_rate(rate) { samples.len() as f64 / rate } else { 0.0 };
            host_now() - duration
        });
        self.push_at(samples, rate, at);
    }

    pub(super) fn push_at(&self, mut samples: Vec<f32>, rate: f64, at: f64) {
        if samples.is_empty() || !at.is_finite() {
            return; // without a time it can't be put anywhere
        }
        for s in &mut samples {
            if !s.is_finite() {
                *s = 0.0;
            }
        }
        self.arrived(Instant::now());
        if samples.iter().any(|&s| s != 0.0) {
            self.heard.store(true, Ordering::Relaxed);
        }
        if let Some(end) = self.side.end.0.get() {
            if valid_rate(rate) {
                samples.truncate(((end.host - at) * rate).max(0.0) as usize);
            } else if at >= end.host {
                samples.clear();
            }
            if samples.is_empty() {
                return;
            }
        }
        if let Some(queue) = &*lock(&self.side.queue)
            && queue.try_send(Block { channel: self.side.channel, samples, rate, at }).is_err()
        {
            self.side.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn note_dropped(&self, count: usize) {
        if count > 0 {
            self.side.dropped.fetch_add(count, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub(super) fn dropped(&self) -> usize {
        self.side.dropped.load(Ordering::Relaxed)
    }

    fn close(&self) {
        *lock(&self.side.queue) = None;
    }
}

impl recorder::Sink for Source {
    fn push(&self, block: &[i16], when: Option<&AudioTimeStamp>) {
        let samples = block.iter().map(|&s| f32::from(s) / 32768.0).collect();
        self.push(samples, f64::from(recorder::SAMPLE_RATE), when);
    }
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioConvertHostTimeToNanos(host: u64) -> u64;
    fn AudioGetCurrentHostTime() -> u64;
}

pub(super) fn host_time(when: Option<&AudioTimeStamp>) -> Option<f64> {
    let when = when.filter(|w| w.mFlags.contains(AudioTimeStampFlags::HostTimeValid) && w.mHostTime != 0)?;
    Some(unsafe { AudioConvertHostTimeToNanos(when.mHostTime) } as f64 / 1e9)
}

pub(super) fn host_now() -> f64 {
    unsafe { AudioConvertHostTimeToNanos(AudioGetCurrentHostTime()) as f64 / 1e9 }
}

// ---------------------------------------------------------------- to the meeting

/// Brings one channel's buffers to 16 kHz, keeping state across buffers: the tap runs at the rate of
/// an output device, usually 48 kHz. A windowed sinc, since what is above 8 kHz would otherwise come
/// back as noise in the speech.
#[derive(Default)]
struct Resampler {
    rate: f64,
    carry: Vec<f32>,
    /// Position of the next output sample, in input samples from the start of `carry`.
    phase: f64,
    /// Cached filter weights, keyed by `(first - phase, tap count)`. For a whole ratio both stay
    /// constant; keying by offset and count prevents off-by-one reuse near integer boundaries.
    weights: (f64, usize, Vec<f32>),
    /// How long before the first sample last given the first one returned was, in seconds: the filter
    /// needs to see what comes after a sample.
    lead: f64,
}

impl Resampler {
    /// Zero crossings of the sinc on each side.
    const LOBES: f64 = 8.0;
    /// Of the lower of the two Nyquist frequencies, to leave the filter room to fall off.
    const CUTOFF: f64 = 0.92;

    fn process(&mut self, samples: Vec<f32>, rate: f64) -> Vec<f32> {
        let target = f64::from(SAMPLE_RATE);
        let ratio = rate / target;
        let scale = ratio.max(1.0);
        let reach = Self::LOBES * scale;
        if rate != self.rate {
            // What was carried over was measured at another rate. Start with silence before the sound.
            let before = reach.ceil();
            let carry = vec![0.0; before as usize];
            *self = Resampler { rate, carry, phase: before, weights: (f64::NAN, 0, vec![]), lead: 0.0 };
        }
        if (rate - target).abs() < 1.0 {
            return samples;
        }
        self.lead = (self.carry.len() as f64 - self.phase) / rate;
        self.carry.extend(samples);
        let mut out = Vec::with_capacity((self.carry.len() as f64 / ratio) as usize + 1);
        while self.phase + reach < self.carry.len() as f64 {
            let first = (self.phase - reach).ceil().max(0.0) as usize;
            let last = (self.phase + reach).floor() as usize;
            let count = last.saturating_sub(first) + 1;
            let offset = first as f64 - self.phase;
            if count != self.weights.1 || (offset - self.weights.0).abs() > 1e-9 {
                let raw: Vec<f64> = (first..=last)
                    .map(|i| {
                        let x = (i as f64 - self.phase) / scale;
                        let angle = PI * x * Self::CUTOFF;
                        let sinc = if angle.abs() < 1e-9 { 1.0 } else { angle.sin() / angle };
                        sinc * (0.5 + 0.5 * (PI * x / Self::LOBES).cos())
                    })
                    .collect();
                let sum: f64 = raw.iter().sum();
                self.weights = (offset, count, raw.iter().map(|w| (w / sum) as f32).collect());
            }
            out.push(self.carry[first..].iter().zip(&self.weights.2).map(|(s, w)| s * w).sum());
            self.phase += ratio;
        }
        let used = ((self.phase - reach).floor().max(0.0) as usize).min(self.carry.len());
        self.carry.drain(..used);
        self.phase -= used as f64;
        out
    }
}

/// Hands the queued audio to the meeting until every source is closed.
fn feed(queue: Receiver<Block>, mut on_buffer: OnBuffer, errors: &Mutex<Health>) {
    let (mut mic, mut system) = (Resampler::default(), Resampler::default());
    for block in queue {
        let fed = guarded(|| {
            if !valid_rate(block.rate) {
                return Err(format!("invalid audio sample rate ({})", block.rate));
            }
            let resampler = if block.channel == Channel::Mic { &mut mic } else { &mut system };
            let samples = resampler.process(block.samples, block.rate);
            if !samples.is_empty() {
                on_buffer(block.channel, &samples, block.at - resampler.lead);
            }
            Ok(())
        });
        if let Err(e) = fed.and_then(|r| r) {
            let mut health = lock(errors);
            health.callback_errors += 1;
            health.callback_error = e;
        }
    }
}

// ---------------------------------------------------------------- keeping the devices open

/// An open device that delivers to a `Source` until it is dropped.
pub trait Stream {
    /// False if it has to be opened again although it may still deliver.
    fn usable(&self) -> bool {
        true
    }
}

/// True once CoreAudio has reported the queue running; avoids treating a slow-starting
/// Bluetooth mic as broken before it finishes spinning up.
#[derive(Default)]
struct WasRunning(AtomicBool);

impl WasRunning {
    /// Whether a queue in this state, None if unknown, is still good.
    fn usable(&self, running: Option<bool>) -> bool {
        match running {
            Some(true) => {
                self.0.store(true, Ordering::Relaxed);
                true
            }
            Some(false) => !self.0.load(Ordering::Relaxed),
            None => true,
        }
    }
}

struct Microphone {
    stream: recorder::Stream<Source>,
    was_running: WasRunning,
}

impl Stream for Microphone {
    fn usable(&self) -> bool {
        self.was_running.usable(self.stream.is_running())
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        // Disposing of a queue throws away the buffer being filled; stopping it delivers that first.
        let _ = self.stream.stop();
    }
}

/// The Mac's audio devices. Used on one thread only.
pub trait Hal: Send + 'static {
    fn open_mic(&self, uid: &str, to: Arc<Source>) -> Result<Box<dyn Stream>, String>;
    fn open_system(&self, to: Arc<Source>) -> Result<Box<dyn Stream>, String>;
    fn inputs(&self) -> Vec<InputDevice>;
    /// Whether another app has an output running.
    fn playing(&self) -> bool;
    /// Whether audio hardware is on.
    fn powered(&self) -> bool {
        audio_powered(system_capabilities())
    }
    fn now(&self) -> Instant {
        Instant::now()
    }
}

pub struct CoreAudio;

impl Hal for CoreAudio {
    fn open_mic(&self, uid: &str, to: Arc<Source>) -> Result<Box<dyn Stream>, String> {
        let stream = recorder::Stream::open(Some(uid), to)?;
        stream.start()?;
        Ok(Box::new(Microphone { stream, was_running: WasRunning::default() }))
    }
    fn open_system(&self, to: Arc<Source>) -> Result<Box<dyn Stream>, String> {
        Ok(Box::new(Tap::open(to)?))
    }
    fn inputs(&self) -> Vec<InputDevice> {
        devices::list_inputs()
    }
    fn playing(&self) -> bool {
        devices::others_playing()
    }
}

/// Which call to CoreAudio the keeper is in, for others to see if it hangs.
struct Watch {
    made: Instant,
    /// 0 outside of calls; else when it began, in nanoseconds since `made`, and in the lowest bit for
    /// which side.
    call: AtomicU64,
}

impl Watch {
    fn new() -> Arc<Self> {
        Arc::new(Watch { made: Instant::now(), call: AtomicU64::new(0) })
    }

    /// A call has begun, which lasts until the result is dropped.
    fn begin(&self, side: Channel) -> impl Drop + '_ {
        struct Call<'a>(&'a AtomicU64);
        impl Drop for Call<'_> {
            fn drop(&mut self) {
                self.0.store(0, Ordering::Relaxed);
            }
        }
        let since = (self.made.elapsed().as_nanos() as u64).max(1);
        self.call.store(since << 1 | u64::from(side == Channel::System), Ordering::Relaxed);
        Call(&self.call)
    }

    /// The side the call going on is for, and when it began.
    fn call(&self) -> Option<(Channel, Instant)> {
        let call = self.call.load(Ordering::Relaxed);
        let side = if call & 1 == 1 { Channel::System } else { Channel::Mic };
        (call != 0).then(|| (side, self.made + Duration::from_nanos(call >> 1)))
    }
}

/// Audio devices with every call that may hang under watch, closing a stream too.
struct Watched<H> {
    hal: H,
    watch: Arc<Watch>,
}

struct WatchedStream {
    /// None only while it is dropped.
    stream: Option<Box<dyn Stream>>,
    side: Channel,
    watch: Arc<Watch>,
}

impl<H> Watched<H> {
    fn stream(&self, side: Channel, stream: Box<dyn Stream>) -> Box<dyn Stream> {
        Box::new(WatchedStream { stream: Some(stream), side, watch: self.watch.clone() })
    }
}

impl<H: Hal> Hal for Watched<H> {
    fn open_mic(&self, uid: &str, to: Arc<Source>) -> Result<Box<dyn Stream>, String> {
        let _call = self.watch.begin(Channel::Mic);
        self.hal.open_mic(uid, to).map(|s| self.stream(Channel::Mic, s))
    }
    fn open_system(&self, to: Arc<Source>) -> Result<Box<dyn Stream>, String> {
        let _call = self.watch.begin(Channel::System);
        self.hal.open_system(to).map(|s| self.stream(Channel::System, s))
    }
    fn inputs(&self) -> Vec<InputDevice> {
        let _call = self.watch.begin(Channel::Mic);
        self.hal.inputs()
    }
    fn playing(&self) -> bool {
        let _call = self.watch.begin(Channel::System);
        self.hal.playing()
    }
    fn powered(&self) -> bool {
        self.hal.powered() // the power manager, not CoreAudio
    }
    fn now(&self) -> Instant {
        self.hal.now()
    }
}

impl Stream for WatchedStream {
    fn usable(&self) -> bool {
        let _call = self.watch.begin(self.side);
        self.stream.as_ref().is_some_and(|s| s.usable())
    }
}

impl Drop for WatchedStream {
    fn drop(&mut self) {
        let _call = self.watch.begin(self.side);
        self.stream = None;
    }
}

struct Side {
    /// What the streams' own sources branch off from. Sound put here directly counts for the stream in use.
    source: Arc<Source>,
    /// Where `stream` delivers to.
    current: Arc<Source>,
    stream: Option<Box<dyn Stream>>,
    /// When `stream` was opened.
    since: Instant,
    /// When opening one was last tried.
    tried: Instant,
    /// Whether there was any sound from `stream`.
    sounded: bool,
}

impl Side {
    fn new(source: Arc<Source>, now: Instant) -> Self {
        Side { current: source.branch(), source, stream: None, since: now, tried: now, sounded: false }
    }

    /// Whether there was any sound since the last call.
    fn heard(&mut self) -> bool {
        let [current, direct] = [&self.current, &self.source].map(|s| s.heard.swap(false, Ordering::Relaxed));
        let heard = current || direct;
        self.sounded |= heard;
        heard
    }

    /// Open, but nothing arrives.
    fn stalled(&self, now: Instant) -> bool {
        let last = self.source.last().map_or(self.since, |last| last.max(self.since));
        self.stream.is_some() && now.saturating_duration_since(last) >= STALLED_AFTER
    }

    fn broken(&self, now: Instant) -> bool {
        !self.stream.as_ref().is_some_and(|s| s.usable()) || self.stalled(now)
    }

    fn may_open(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.tried) >= RETRY_EVERY
    }

    /// Err: what works stays open.
    fn open(
        &mut self,
        hal: &impl Hal,
        open: impl FnOnce(Arc<Source>) -> Result<Box<dyn Stream>, String>,
    ) -> Result<(), String> {
        if self.broken(hal.now()) {
            self.stream = None; // it may deliver nonsense, or keep the device busy
        }
        // A source of its own, so that the sound of one stream is never taken for the other's: the new one
        // may deliver before `open` returns, and the old one until it is closed.
        let source = self.source.branch();
        let opened = open(source.clone());
        // Only now: opening a device may take longer than one is given to deliver something.
        self.tried = hal.now();
        self.stream = Some(opened?); // now the old one is closed, if it still was open
        self.since = hal.now();
        self.current = source;
        self.source.heard.store(false, Ordering::Relaxed);
        self.sounded = false;
        Ok(())
    }
}

/// A better microphone than the one in use couldn't be opened.
struct Refused {
    /// When it was last tried.
    at: Instant,
    /// How long until the next attempt.
    wait: Duration,
    /// What was connected. A change is worth an attempt at once.
    inputs: Vec<InputDevice>,
}

/// Opens both sides and keeps them going.
struct Keeper<H> {
    hal: H,
    /// A UID or a name; it needn't be connected.
    wanted_mic: Option<String>,
    /// The UID of the microphone in use.
    mic_uid: String,
    /// Its name, for others.
    mic_name: Arc<Mutex<Option<String>>>,
    /// The latest microphone that opened but delivered nothing, and when that was noticed.
    silent_mic: Option<(String, Instant)>,
    refused: Option<Refused>,
    mic: Side,
    system: Side,
    health: Arc<Mutex<Health>>,
    /// When the last check ended.
    checked: Instant,
    /// How long apps have played without a sound arriving. None once one has.
    unheard: Option<Duration>,
    /// The same for the tap in use, since the last sound.
    silent: Duration,
    /// How long the tap in use may be silent.
    patience: Duration,
}

impl<H: Hal> Keeper<H> {
    /// Also returns why the best microphone couldn't be opened, if it couldn't.
    fn open(
        hal: H,
        wanted_mic: Option<String>,
        sources: [Arc<Source>; 2],
        health: Arc<Mutex<Health>>,
        mic_name: Arc<Mutex<Option<String>>>,
    ) -> Result<(Self, Option<String>), String> {
        let now = hal.now();
        let [mic, system] = sources.map(|source| Side::new(source, now));
        let mut keeper = Keeper {
            hal,
            wanted_mic,
            mic_uid: String::new(),
            mic_name,
            silent_mic: None,
            refused: None,
            mic,
            system,
            health,
            checked: now,
            unheard: Some(Duration::ZERO),
            silent: Duration::ZERO,
            patience: SILENT_AFTER,
        };
        let fallback = keeper.open_mic().map_err(|e| format!("microphone: {e}"))?;
        keeper.open_system().map_err(|e| format!("system audio: {e}"))?;
        keeper.checked = keeper.hal.now();
        Ok((keeper, fallback))
    }

    /// The connected microphones to use, best first: the chosen one, then the system default.
    fn mics(&self, inputs: &[InputDevice]) -> Vec<InputDevice> {
        let wanted = self
            .wanted_mic
            .as_ref()
            .and_then(|wanted| inputs.iter().find(|d| d.uid == *wanted).or_else(|| devices::find(wanted, inputs)));
        let mut mics: Vec<InputDevice> =
            wanted.into_iter().chain(inputs.iter().find(|d| d.is_default)).cloned().collect();
        mics.retain(|d| !d.uid.is_empty());
        mics.dedup_by(|a, b| a.uid == b.uid);
        if let Some((silent, noticed)) = &self.silent_mic
            && self.hal.now().saturating_duration_since(*noticed) < AVOID_FOR
        {
            mics.sort_by_key(|d| d.uid == *silent);
        }
        mics
    }

    /// Open the first microphone that can be, unless the one in use is as good. Returns why the best
    /// one couldn't: as the error if now there is none. While one works, a better one that can't be opened
    /// is tried ever less often.
    fn open_mic(&mut self) -> Result<Option<String>, String> {
        let now = self.hal.now();
        let works = !self.mic.broken(now);
        if !works {
            self.mic.stream = None;
        }
        let inputs = self.hal.inputs();
        self.refused.take_if(|r| r.inputs != inputs);
        if works && self.refused.as_ref().is_some_and(|r| now.saturating_duration_since(r.at) < r.wait) {
            return Ok(None);
        }
        let opened = self.open_best_mic(works, &inputs);
        match &opened {
            Ok(None) => self.refused = None,
            Ok(Some(_)) if works => {
                let wait = self.refused.as_ref().map_or(RETRY_EVERY, |r| (r.wait * 2).min(REFUSED_MAX));
                self.refused = Some(Refused { at: self.hal.now(), wait, inputs });
            }
            _ => {}
        }
        opened
    }

    fn open_best_mic(&mut self, works: bool, inputs: &[InputDevice]) -> Result<Option<String>, String> {
        let mut problem = None;
        for InputDevice { uid, name, .. } in self.mics(inputs) {
            if works && uid == self.mic_uid {
                return Ok(problem);
            }
            if !self.hal.powered() {
                self.mic.tried = self.hal.now();
                return if works { Ok(problem) } else { Err("the Mac is asleep; audio hardware is off".into()) };
            }
            match self.mic.open(&self.hal, |to| self.hal.open_mic(&uid, to)) {
                Ok(()) => {
                    self.mic_uid = uid;
                    *lock(&self.mic_name) = Some(name);
                    return Ok(problem);
                }
                Err(e) => problem = problem.or(Some(e)),
            }
        }
        if works { Ok(problem) } else { Err(problem.unwrap_or_else(|| "none is connected".into())) }
    }

    fn open_system(&mut self) -> Result<(), String> {
        self.silent = Duration::ZERO;
        self.system.open(&self.hal, |to| self.hal.open_system(to))
    }

    fn check(&mut self) {
        self.check_system();
        self.check_mic();
        self.checked = self.hal.now();
    }

    fn check_system(&mut self) {
        let now = self.hal.now();
        // Without the time it took to open devices: nobody was listening then.
        let since = now.saturating_duration_since(self.checked);
        let receiving = self.system.stream.is_some()
            && !self.system.stalled(now)
            && self.system.source.last().is_some_and(|last| last >= self.system.since);
        if self.system.heard() {
            (self.unheard, self.silent, self.patience) = (None, Duration::ZERO, SILENT_AFTER);
        } else if receiving && self.hal.playing() {
            self.unheard = self.unheard.map(|unheard| unheard + since);
            self.silent += since;
        }
        if self.system.may_open(now) {
            let mut broken = self.system.broken(now);
            if !broken && self.silent >= self.patience {
                self.system.stream = None; // all of it has to go before there is a new one
                self.patience = (self.patience * 2).min(SILENT_AFTER_MAX);
                broken = true;
            }
            if broken {
                let problem = if self.hal.powered() {
                    self.open_system().err()
                } else {
                    self.system.stream = None;
                    self.system.tried = now;
                    Some("the Mac is asleep; audio hardware is off".into())
                };
                lock(&self.health).system.problem = problem;
            }
        }
        lock(&self.health).deaf = self.unheard.is_some_and(|unheard| unheard >= DEAF_AFTER);
    }

    fn check_mic(&mut self) {
        let now = self.hal.now();
        if self.mic.stalled(now) {
            if self.mic.may_open(now) {
                self.silent_mic = Some((self.mic_uid.clone(), now));
            }
        } else if self.mic.stream.is_some() && self.mic.source.last() > Some(self.mic.since) {
            self.silent_mic.take_if(|(uid, _)| *uid == self.mic_uid); // it works again
        }
        if self.mic.may_open(now) {
            let problem = if !self.mic.broken(now) || self.hal.powered() {
                self.open_mic().err()
            } else {
                self.mic.stream = None;
                self.mic.tried = now;
                Some("the Mac is asleep; audio hardware is off".into())
            };
            lock(&self.health).mic.problem = problem;
        }
        self.mic.heard();
        let now = self.hal.now();
        let lasted = now.saturating_duration_since(self.mic.since) >= MUTE_AFTER;
        lock(&self.health).mute = lasted && !self.mic.sounded && !self.mic.broken(now);
    }
}

// ---------------------------------------------------------------- the capture

struct Running {
    /// Dropped to make the keeper close the devices.
    stop: Sender<()>,
    /// Disconnects once they are closed.
    closed: Receiver<()>,
    sources: [Arc<Source>; 2],
    feeder: JoinHandle<()>,
}

/// How often the keeper looks, and how patient others are with it.
#[derive(Clone, Copy)]
struct Timing {
    check_every: Duration,
    hung_after: Duration,
    dead_after: Duration,
}

pub struct LiveCapture<H = CoreAudio> {
    /// Both are used up by `start`.
    parts: Option<(H, OnBuffer)>,
    mic: Option<String>,
    end: End,
    health: Arc<Mutex<Health>>,
    mic_name: Arc<Mutex<Option<String>>>,
    watch: Arc<Watch>,
    timing: Timing,
    sources: Option<[Arc<Source>; 2]>,
    running: Option<Running>,
}

impl LiveCapture {
    /// `mic`: the UID or name of the input device, None for the system default. While it isn't
    /// connected, the default is used. `on_buffer` is never called for two buffers at once, nor with
    /// anything recorded after `end`, which `stop` also sets.
    pub fn new(on_buffer: OnBuffer, mic: Option<String>, end: End) -> Self {
        Self::with(CoreAudio, on_buffer, mic, end)
    }
}

impl<H: Hal> LiveCapture<H> {
    pub(super) fn with(hal: H, on_buffer: OnBuffer, mic: Option<String>, end: End) -> Self {
        LiveCapture {
            parts: Some((hal, on_buffer)),
            mic,
            end,
            health: Arc::default(),
            mic_name: Arc::default(),
            watch: Watch::new(),
            timing: Timing { check_every: CHECK_EVERY, hung_after: HUNG_AFTER, dead_after: DEAD_AFTER },
            sources: None,
            running: None,
        }
    }

    /// Adds to `health` what the keeper can't tell itself while CoreAudio doesn't return from a call.
    fn note_hung(&self, health: &mut Health, now: Instant) {
        let Some((side, began)) = self.watch.call() else { return };
        let past = |since: Instant, limit| now.saturating_duration_since(since) >= limit;
        if !past(began, self.timing.hung_after) {
            return;
        }
        let channel = if side == Channel::Mic { &mut health.mic } else { &mut health.system };
        channel.problem = Some(UNRESPONSIVE.into());
        // What is open goes on without the keeper. Only when nothing does is there nothing left to record.
        let dead = self.timing.dead_after;
        let quiet = |c: &ChannelHealth| c.last_buffer.is_none_or(|last| past(last, dead));
        if health.error.is_none() && past(began, dead) && quiet(&health.mic) && quiet(&health.system) {
            health.error = Some(format!("CoreAudio stopped responding ({})", side_name(side)));
        }
    }

    fn stop_with(&mut self, wait: Duration) {
        let Some(Running { stop, closed, sources, feeder }) = self.running.take() else { return };
        self.end.now();
        drop(stop);
        if !wait.is_zero() && closed.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
            let what = self.watch.call().map_or("audio devices", |(side, _)| side_name(side));
            let problem = format!("CoreAudio didn't close the {what} in time");
            lock(&self.health).error.get_or_insert(problem);
        }
        sources.iter().for_each(|s| s.close());
        let _ = feeder.join();
    }
}

fn side_name(side: Channel) -> &'static str {
    if side == Channel::Mic { "microphone" } else { "system audio" }
}

/// The keeper's thread: `open` opens the devices, and `ready` gets the outcome.
fn keep<H: Hal>(
    open: impl FnOnce() -> Result<(Keeper<H>, Option<String>), String>,
    health: &Mutex<Health>,
    ready: Sender<Result<Option<String>, String>>,
    stop: Receiver<()>,
    check_every: Duration,
) {
    let ended = guarded(|| {
        let mut keeper = match open() {
            Ok((keeper, fallback)) => {
                let _ = ready.send(Ok(fallback));
                keeper
            }
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        while stop.recv_timeout(check_every) == Err(RecvTimeoutError::Timeout) {
            keeper.check();
        }
    });
    if let Err(e) = ended {
        lock(health).error = Some(e);
    }
}

/// Whether audio hardware has power. In a "dark wake" (Power Nap, maintenance) it hasn't, and
/// nothing can be captured. A locked screen or a sleeping display is fine.
fn audio_powered(capabilities: Option<i64>) -> bool {
    const AUDIO: i64 = 1 << 2; // kIOPMSystemCapabilityAudio
    capabilities.is_none_or(|c| c & AUDIO != 0)
}

/// What the power manager has switched on; None if it doesn't say.
fn system_capabilities() -> Option<i64> {
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IORegistryEntryFromPath(port: u32, path: *const c_char) -> u32;
        fn IORegistryEntryCreateCFProperty(
            entry: u32,
            key: *const CFString,
            allocator: *const c_void,
            options: u32,
        ) -> *mut CFType;
        fn IOObjectRelease(object: u32) -> i32;
    }
    let path = c"IOPower:/IOPowerConnection/IOPMrootDomain";
    let key = CFString::from_static_str("System Capabilities");
    unsafe {
        let entry = IORegistryEntryFromPath(0, path.as_ptr());
        if entry == 0 {
            return None;
        }
        let value = IORegistryEntryCreateCFProperty(entry, &*key, null(), 0);
        IOObjectRelease(entry);
        CFRetained::from_raw(NonNull::new(value)?).downcast_ref::<CFNumber>()?.as_i64()
    }
}

impl<H: Hal> Capture for LiveCapture<H> {
    fn start(&mut self) -> Result<Option<String>, String> {
        if !available() {
            return Err("meetings need macOS 15 or newer".into());
        }
        let (hal, on_buffer) = self.parts.take().ok_or("this capture has already been used")?;
        if !hal.powered() {
            return Err("the Mac is asleep apart from background work, so its audio is off; wake it first".into());
        }
        let (queue, blocks) = mpsc::sync_channel(BACKLOG);
        let source = |channel| Source::new(channel, queue.clone(), self.end.clone());
        let sources = [source(Channel::Mic), source(Channel::System)];
        drop(queue); // `feed` ends when the sources let go of theirs
        let errors = self.health.clone();
        let thread = |name: &str| std::thread::Builder::new().name(name.into());
        let feeder =
            thread("whisperer-meeting").spawn(move || feed(blocks, on_buffer, &errors)).map_err(|e| e.to_string())?;
        let (ready, opened) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();
        let (closing, closed) = mpsc::channel::<()>();
        self.sources = Some(sources.clone());
        self.running = Some(Running { stop, closed, sources: sources.clone(), feeder });
        let (mic, health, mic_name) = (self.mic.clone(), self.health.clone(), self.mic_name.clone());
        let hal = Watched { hal, watch: self.watch.clone() };
        let check_every = self.timing.check_every;
        let keeper = thread("whisperer-capture").spawn(move || {
            let open = || Keeper::open(hal, mic, sources, health.clone(), mic_name);
            keep(open, &health, ready, stopped, check_every);
            drop(closing);
        });
        let (result, timed_out) = match keeper {
            Err(e) => (Err(e.to_string()), false),
            Ok(_) => match opened.recv_timeout(START_TIMEOUT) {
                Ok(result) => (result, false),
                Err(RecvTimeoutError::Timeout) => (Err("timed out starting capture".into()), true),
                Err(RecvTimeoutError::Disconnected) => {
                    (Err(lock(&self.health).error.take().unwrap_or_else(|| "internal error".into())), false)
                }
            },
        };
        if result.is_err() {
            // If start already timed out on a hung CoreAudio call, don't stall another STOP_TIMEOUT.
            self.stop_with(if timed_out { Duration::ZERO } else { STOP_TIMEOUT });
        }
        result
    }

    /// Everything recorded until the end, now at the latest, has been delivered when it returns.
    fn stop(&mut self) {
        self.stop_with(STOP_TIMEOUT);
    }

    fn health(&self) -> Health {
        let mut health = lock(&self.health).clone();
        if let Some([mic, system]) = &self.sources {
            health.mic.last_buffer = mic.last();
            health.system.last_buffer = system.last();
            let dropped = mic.side.dropped.load(Ordering::Relaxed) + system.side.dropped.load(Ordering::Relaxed);
            if dropped > 0 {
                health.callback_errors += dropped;
                // Which came last isn't known.
                let other = std::mem::take(&mut health.callback_error);
                let sep = if other.is_empty() { "" } else { "; " };
                health.callback_error = format!("audio comes faster than it can be saved{sep}{other}");
            }
        }
        self.note_hung(&mut health, Instant::now());
        health
    }

    fn microphone(&self) -> Option<String> {
        lock(&self.mic_name).clone()
    }
}

impl<H> Drop for LiveCapture<H> {
    fn drop(&mut self) {
        // Without waiting: `stop` is for that.
        if let Some(running) = self.running.take() {
            running.sources.iter().for_each(|s| s.close());
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn tone(hz: f64, rate: f64, n: usize) -> Vec<f32> {
        (0..n).map(|i| (2.0 * PI * hz * i as f64 / rate).sin() as f32).collect()
    }

    fn rms(samples: &[f32]) -> f64 {
        (samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
    }

    // ------------------------------------------------------------ resampling

    #[test]
    fn resampling_keeps_speech_in_time_and_drops_what_16_khz_cannot_hold() {
        for rate in [48_000.0, 44_100.0, 96_000.0, 24_000.0, 8_000.0] {
            let out = Resampler::default().process(tone(1000.0, rate, rate as usize), rate);
            assert!((15_900..=16_000).contains(&out.len()), "{rate}: {}", out.len());
            // The same tone, neither shifted nor quieter (the first milliseconds fade in).
            let error: Vec<f32> = out.iter().zip(tone(1000.0, 16_000.0, 16_000)).map(|(a, b)| a - b).collect();
            assert!(rms(&error[100..]) < 0.01, "{rate}: {}", rms(&error[100..]));
        }
        for (hz, rate) in [(12_000.0, 48_000.0), (10_000.0, 44_100.0)] {
            let out = Resampler::default().process(tone(hz, rate, rate as usize), rate);
            assert!(rms(&out[100..]) < 0.01, "{hz} Hz came back at {}", rms(&out[100..]));
        }
    }

    #[test]
    fn resampling_is_the_same_however_the_audio_is_cut_into_buffers() {
        let input = tone(400.0, 48_000.0, 4410);
        for rate in [48_000.0, 44_100.0, 16_000.0, 8_000.0] {
            let whole = Resampler::default().process(input.clone(), rate);
            let mut r = Resampler::default();
            let mut pieces = vec![];
            for piece in input.chunks(317) {
                pieces.extend(r.process(piece.to_vec(), rate));
                pieces.extend(r.process(vec![], rate));
            }
            // One sample may still wait for the last bit of its reach.
            assert!(pieces.len().abs_diff(whole.len()) <= 1, "{rate}: {} vs {}", pieces.len(), whole.len());
            assert!(pieces.iter().zip(&whole).all(|(a, b)| (a - b).abs() < 1e-4), "{rate}");
        }
    }

    #[test]
    fn a_new_rate_starts_over() {
        let mut r = Resampler::default();
        r.process(vec![0.9; 1000], 48_000.0);
        let after = r.process(tone(500.0, 32_000.0, 1000), 32_000.0);
        assert_eq!(after, Resampler::default().process(tone(500.0, 32_000.0, 1000), 32_000.0));

        r.process(vec![0.9; 1000], 48_000.0);
        assert_eq!(r.process(vec![0.5; 3], 16_000.0), [0.5; 3]);
        assert!(r.process(vec![0.0; 1000], 48_000.0).iter().all(|&s| s == 0.0), "nothing old comes back");
    }

    #[test]
    fn the_resampled_audio_has_the_time_it_was_recorded_at() {
        let (queue, blocks) = mpsc::sync_channel(100);
        for i in 0..20 {
            let at = 5.0 + f64::from(i) * 0.01;
            queue.send(Block { channel: Channel::System, samples: vec![0.1; 441], rate: 44_100.0, at }).unwrap();
        }
        drop(queue);
        let (mut next, seen) = (5.0, Arc::new(Mutex::new(0)));
        let count = seen.clone();
        let check: OnBuffer = Box::new(move |_, samples, at| {
            // To the sample: the filter's delay isn't in it.
            assert!((at - next).abs() < 1e-6, "{at} instead of {next}");
            next += samples.len() as f64 / 16_000.0;
            *lock(&count) += samples.len();
        });
        let health = Mutex::default();
        feed(blocks, check, &health);
        assert_eq!(lock(&health).callback_error, "");
        assert!((3180..=3200).contains(&*lock(&seen)));
    }

    #[test]
    fn a_rate_no_device_has_is_not_believed() {
        assert!([8_000.0, 16_000.0, 44_100.0, 768_000.0].into_iter().all(valid_rate));
        assert!(![0.0, -48_000.0, 1.0, 1e9, f64::NAN, f64::INFINITY].into_iter().any(valid_rate));
    }

    // ------------------------------------------------------------ devices

    type Hook = Box<dyn FnOnce(&Source) + Send>;

    #[derive(Default)]
    struct Mac {
        inputs: Vec<InputDevice>,
        playing: bool,
        /// Whether opening the tap fails.
        no_tap: bool,
        /// Microphones that are listed but can't be opened.
        busy: Vec<String>,
        panic: bool,
        /// What happens while the tap is being opened.
        on_tap: Option<Hook>,
        /// The same for a microphone, also if that fails.
        on_mic: Option<Hook>,
        /// The next call that hangs: says so, then waits for the other end to be dropped.
        hang: Option<(&'static str, Sender<()>, Receiver<()>)>,
        /// The streams that are no longer good, by their number.
        broken: Vec<usize>,
        /// How many have been opened, ever.
        streams: usize,
        opened: Vec<String>,
        closed: usize,
        /// Whether devices have nothing left to deliver when closed.
        no_last: bool,
        /// Whether that is digital silence.
        silent: bool,
        /// Without audio hardware.
        asleep: bool,
        /// The time, if it isn't the real one.
        clock: Option<Instant>,
        /// A device that takes this many seconds to open.
        slow: Option<(&'static str, u64)>,
    }

    #[derive(Clone, Default)]
    pub struct Fake(Arc<Mutex<Mac>>);

    struct FakeStream {
        mac: Fake,
        n: usize,
        /// Host time of what is delivered at the end.
        opened: Option<u64>,
        source: Arc<Source>,
    }

    impl Stream for FakeStream {
        fn usable(&self) -> bool {
            !lock(&self.mac.0).broken.contains(&self.n)
        }
    }

    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.mac.may_hang("close");
            let level = {
                let mut mac = lock(&self.mac.0);
                mac.closed += 1;
                if mac.silent { 0.0 } else { 0.25 }
            };
            // A last buffer when closed, as an AudioQueue delivers, and one from after the end.
            let now = unsafe { AudioGetCurrentHostTime() };
            for host in self.opened.into_iter().chain([now]) {
                let when = stamp(host, AudioTimeStampFlags::HostTimeValid);
                self.source.push(vec![level; 2], 16_000.0, Some(&when));
            }
        }
    }

    impl Fake {
        fn with(inputs: &[(&str, bool)]) -> Self {
            let fake = Fake::default();
            fake.plug(inputs);
            fake
        }
        fn plug(&self, inputs: &[(&str, bool)]) {
            let device = |&(uid, is_default): &(&str, bool)| InputDevice {
                id: 1,
                name: uid.into(),
                channels: 1,
                is_default,
                uid: uid.into(),
            };
            lock(&self.0).inputs = inputs.iter().map(device).collect();
        }
        /// A Mac that records `before` samples, then something calls `ask`, then it records more, all while
        /// the tap is still being opened.
        pub fn asked_while_opening(before: usize, ask: impl FnOnce() + Send + 'static) -> Self {
            let fake = Fake::with(&[("built-in", true)]);
            let mut mac = lock(&fake.0);
            mac.no_last = true;
            mac.on_tap = Some(Box::new(move |source| {
                source.push(vec![0.1; before], 16_000.0, None);
                ask();
                let now = stamp(unsafe { AudioGetCurrentHostTime() }, AudioTimeStampFlags::HostTimeValid);
                source.push(vec![0.1; 800], 16_000.0, Some(&now));
            }));
            drop(mac);
            fake
        }
        /// Make the next `call` hang. The first result hears when it does, dropping the second ends it.
        fn hang(&self, call: &'static str) -> (Receiver<()>, Sender<()>) {
            let ((reached, hangs), (go, wait)) = (mpsc::channel(), mpsc::channel());
            lock(&self.0).hang = Some((call, reached, wait));
            (hangs, go)
        }
        fn may_hang(&self, call: &str) {
            let hang = lock(&self.0).hang.take_if(|(c, ..)| *c == call);
            if let Some((_, reached, wait)) = hang {
                let _ = reached.send(());
                let _ = wait.recv();
            }
        }
        fn opened(&self) -> Vec<String> {
            std::mem::take(&mut lock(&self.0).opened)
        }
        fn stream(&self, name: &str, source: Arc<Source>) -> Box<dyn Stream> {
            let mut mac = lock(&self.0);
            if let Some((slow, s)) = mac.slow
                && slow == name
            {
                mac.clock = mac.clock.map(|clock| clock + Duration::from_secs(s));
            }
            mac.opened.push(name.into());
            let n = mac.streams;
            mac.streams += 1;
            // Well before any stop: the end cuts to the sample.
            let opened = (!mac.no_last).then(|| unsafe { AudioGetCurrentHostTime() } - (1 << 24));
            Box::new(FakeStream { mac: self.clone(), n, opened, source })
        }
    }

    impl Hal for Fake {
        fn open_mic(&self, uid: &str, to: Arc<Source>) -> Result<Box<dyn Stream>, String> {
            assert!(!lock(&self.0).panic, "bad device");
            let hook = lock(&self.0).on_mic.take();
            if let Some(hook) = hook {
                hook(&to);
            }
            if lock(&self.0).busy.iter().any(|b| b == uid) {
                return Err(format!("{uid} is in use"));
            }
            Ok(self.stream(uid, to))
        }
        fn open_system(&self, to: Arc<Source>) -> Result<Box<dyn Stream>, String> {
            if lock(&self.0).no_tap {
                return Err("no tap".into());
            }
            let hook = lock(&self.0).on_tap.take();
            if let Some(hook) = hook {
                hook(&to);
            }
            Ok(self.stream("tap", to))
        }
        fn inputs(&self) -> Vec<InputDevice> {
            self.may_hang("inputs");
            lock(&self.0).inputs.clone()
        }
        fn playing(&self) -> bool {
            self.may_hang("playing");
            lock(&self.0).playing
        }
        fn powered(&self) -> bool {
            !lock(&self.0).asleep
        }
        fn now(&self) -> Instant {
            lock(&self.0).clock.unwrap_or_else(Instant::now)
        }
    }

    struct Rig {
        mac: Fake,
        keeper: Keeper<Fake>,
        sources: [Arc<Source>; 2],
        health: Arc<Mutex<Health>>,
        start: Instant,
        /// Why the chosen microphone couldn't be opened at the start.
        fallback: Option<String>,
        _blocks: Receiver<Block>,
    }

    impl Rig {
        fn new(mac: Fake, wanted: Option<&str>) -> Self {
            let (queue, blocks) = mpsc::sync_channel(1000);
            let source = |channel| Source::new(channel, queue.clone(), End::default());
            let sources = [source(Channel::Mic), source(Channel::System)];
            let (health, start) = (Arc::<Mutex<Health>>::default(), Instant::now());
            lock(&mac.0).clock = Some(start);
            let (keeper, fallback) =
                Keeper::open(mac.clone(), wanted.map(str::to_owned), sources.clone(), health.clone(), Arc::default())
                    .unwrap();
            Rig { mac, keeper, sources, health, start, fallback, _blocks: blocks }
        }

        /// A look `s` seconds after the start, with both sides having just delivered unless `stalled`.
        fn check(&mut self, s: u64, stalled: Option<Channel>) -> Vec<String> {
            let now = self.start + Duration::from_secs(s);
            lock(&self.mac.0).clock = Some(now);
            for source in self.sources.iter().filter(|s| Some(s.side.channel) != stalled) {
                source.arrived(now);
            }
            self.keeper.check();
            self.mac.opened()
        }

        /// An app has an output running, but taps deliver zeros.
        fn only_silence_plays(&self) {
            let mut mac = lock(&self.mac.0);
            (mac.playing, mac.silent) = (true, true);
        }

        /// A look every second. The seconds in which a tap was opened.
        fn seconds(&mut self, seconds: std::ops::RangeInclusive<u64>) -> Vec<u64> {
            seconds.filter(|&s| self.check(s, None) == ["tap"]).collect()
        }
    }

    #[test]
    fn the_chosen_microphone_is_used_while_it_is_there() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true), ("headset", false)]), Some("headset"));
        assert_eq!(rig.mac.opened(), ["headset", "tap"]);
        assert!(rig.check(4, None).is_empty());
        rig.mac.plug(&[("built-in", true)]);
        assert_eq!(rig.check(8, None), ["built-in"], "unplugged: the default takes over");
        rig.mac.plug(&[("built-in", true), ("headset", false)]);
        assert!(rig.check(9, None).is_empty(), "not again right away");
        assert_eq!(rig.check(11, None), ["headset"], "and gives way when it returns");
    }

    #[test]
    fn a_microphone_that_was_away_at_the_start_is_used_when_it_comes() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), Some("Head"));
        assert_eq!(rig.mac.opened(), ["built-in", "tap"]);
        rig.mac.plug(&[("built-in", true), ("headset", false)]);
        assert_eq!(rig.check(4, None), ["headset"], "found by a part of its name");
    }

    #[test]
    fn a_working_microphone_is_kept_until_the_better_one_opens() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), Some("headset"));
        rig.mac.opened();
        rig.mac.plug(&[("built-in", true), ("headset", false)]);
        lock(&rig.mac.0).busy = vec!["headset".into()];
        for s in [4, 8, 12] {
            assert!(rig.check(s, None).is_empty());
            assert_eq!((lock(&rig.mac.0).closed, lock(&rig.health).mic.problem.clone()), (0, None));
        }
        // The one in use fails too, while the other is still tried: it is opened again.
        assert!(rig.check(16, Some(Channel::Mic)).is_empty());
        assert_eq!(rig.check(19, Some(Channel::Mic)), ["built-in"]);
        lock(&rig.mac.0).busy = vec!["headset".into(), "built-in".into()];
        rig.check(30, Some(Channel::Mic));
        assert_eq!(lock(&rig.health).mic.problem.as_deref(), Some("headset is in use"));
        lock(&rig.mac.0).busy.clear();
        assert_eq!(rig.check(34, None), ["headset"], "either is worth a try now");
    }

    #[test]
    fn a_better_microphone_that_cannot_be_opened_is_tried_ever_less_often() {
        let mut rig = waiting_for_headset();
        lock(&rig.mac.0).busy = vec!["headset".into()];
        // The seconds in which it was tried.
        let tried = |rig: &mut Rig, seconds: std::ops::RangeInclusive<u64>| -> Vec<u64> {
            seconds
                .filter(|&s| {
                    let asked = Arc::new(AtomicBool::new(false));
                    let hook = asked.clone();
                    lock(&rig.mac.0).on_mic = Some(Box::new(move |_| hook.store(true, Ordering::Relaxed)));
                    assert!(rig.check(s, None).is_empty());
                    asked.load(Ordering::Relaxed)
                })
                .collect()
        };
        assert_eq!(tried(&mut rig, 1..=220), [3, 6, 12, 24, 48, 96, 156, 216]);
        rig.mac.plug(&[("built-in", true), ("headset", false), ("webcam", false)]);
        assert_eq!(tried(&mut rig, 221..=230), [221, 224, 230], "something was plugged in");
        lock(&rig.mac.0).busy.clear();
        assert!(rig.check(241, None).is_empty());
        assert_eq!(rig.check(242, None), ["headset"]);
        assert!(rig.keeper.refused.is_none());

        // With nothing that works there is no waiting.
        let mut rig = waiting_for_headset();
        lock(&rig.mac.0).busy = vec!["headset".into()];
        assert_eq!(tried(&mut rig, 1..=24), [3, 6, 12, 24]);
        lock(&rig.mac.0).busy.clear();
        assert_eq!(rig.check(29, Some(Channel::Mic)), ["headset"]);
    }

    #[test]
    fn a_microphone_that_opens_but_stays_silent_gives_way_for_a_while() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true), ("headset", false)]), Some("headset"));
        rig.mac.opened();
        assert_eq!(rig.check(5, Some(Channel::Mic)), ["built-in"]);
        assert!(rig.check(10, None).is_empty() && rig.check(64, None).is_empty());
        assert_eq!(rig.check(65, None), ["headset"]);
    }

    #[test]
    fn a_microphone_that_works_again_does_not_give_way() {
        let mut rig = Rig::new(Fake::with(&[("headset", false)]), Some("headset"));
        rig.mac.opened();
        assert_eq!(rig.check(5, Some(Channel::Mic)), ["headset"], "there is no other");
        assert!(rig.check(6, None).is_empty());
        rig.mac.plug(&[("built-in", true), ("headset", false)]);
        assert!(rig.check(10, None).is_empty());
    }

    #[test]
    fn a_chosen_microphone_that_cannot_be_opened_at_the_start_is_told_and_tried_again() {
        let mac = Fake::with(&[("built-in", true), ("headset", false)]);
        lock(&mac.0).busy = vec!["headset".into()];
        let mut rig = Rig::new(mac, Some("headset"));
        assert_eq!(rig.mac.opened(), ["built-in", "tap"]);
        assert_eq!(rig.fallback.as_deref(), Some("headset is in use"));
        lock(&rig.mac.0).busy.clear();
        assert_eq!(rig.check(3, None), ["headset"]);

        assert_eq!(Rig::new(Fake::with(&[("built-in", true)]), Some("headset")).fallback, None, "it isn't there");
    }

    #[test]
    fn a_muted_microphone_is_told_but_kept() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true), ("headset", false)]), Some("headset"));
        rig.mac.opened();
        let mut mute = |s, stalled, level| {
            rig.sources[0].push(vec![level; 10], 16_000.0, None);
            (rig.check(s, stalled), lock(&rig.health).mute)
        };
        let nothing = Vec::<String>::new;
        for (s, stalled, level, expected) in [
            (29, None, 0.0, (nothing(), false)),
            (30, None, 0.0, (nothing(), true)), // another one might be on without anybody knowing
            (31, None, 1e-4, (nothing(), false)),
            (99, None, 0.0, (nothing(), false)), // it can hear, so whoever is there is quiet
            (105, Some(Channel::Mic), 0.0, (vec!["built-in".to_owned()], false)),
            (134, None, 0.0, (nothing(), false)), // that one gets as long
            (135, None, 0.0, (nothing(), true)),
        ] {
            assert_eq!(mute(s, stalled, level), expected, "{s}");
        }
        rig.mac.plug(&[]);
        rig.check(141, Some(Channel::Mic));
        assert!(!lock(&rig.health).mute, "there is none");
    }

    /// Wants the headset, which comes only after the start, and hears nothing by itself.
    fn waiting_for_headset() -> Rig {
        let mac = Fake::with(&[("built-in", true)]);
        let rig = Rig::new(mac, Some("headset"));
        rig.mac.opened();
        rig.mac.plug(&[("built-in", true), ("headset", false)]);
        rig
    }

    #[test]
    fn early_sound_from_a_microphone_being_opened_is_not_forgotten() {
        let early = || -> Option<Hook> { Some(Box::new(|source| source.push(vec![0.2; 10], 16_000.0, None))) };
        let mac = Fake::with(&[("built-in", true)]);
        lock(&mac.0).on_mic = early();
        let mut rig = Rig::new(mac, None);
        rig.check(40, None);
        assert!(!lock(&rig.health).mute, "at the start");

        let mut rig = waiting_for_headset();
        lock(&rig.mac.0).silent = true; // what the old one delivers when closed
        lock(&rig.mac.0).on_mic = early();
        assert_eq!(rig.check(4, None), ["headset"]);
        rig.check(40, None);
        assert!(!lock(&rig.health).mute, "and when it replaces another");
    }

    #[test]
    fn the_sound_of_the_microphone_before_does_not_hide_that_the_new_one_is_muted() {
        let mut rig = waiting_for_headset();
        rig.sources[0].push(vec![0.2; 10], 16_000.0, None);
        let old = rig.keeper.mic.current.clone();
        lock(&rig.mac.0).on_mic = Some(Box::new(move |_| old.push(vec![0.2; 10], 16_000.0, None)));
        assert_eq!(rig.check(4, None), ["headset"], "the old one also delivers sound when closed");
        rig.check(33, None);
        assert!(!lock(&rig.health).mute);
        rig.check(34, None);
        assert!(lock(&rig.health).mute);
    }

    #[test]
    fn a_better_microphone_that_fails_to_open_changes_nothing_about_the_one_in_use() {
        for (level, mute) in [(0.2, false), (0.0, true)] {
            let mut rig = waiting_for_headset();
            lock(&rig.mac.0).busy = vec!["headset".into()];
            rig.sources[0].push(vec![level; 10], 16_000.0, None);
            // The sound of the one that fails doesn't count.
            lock(&rig.mac.0).on_mic = Some(Box::new(|source| source.push(vec![0.2; 10], 16_000.0, None)));
            for s in [4, 8, 30] {
                assert!(rig.check(s, None).is_empty());
            }
            assert_eq!((lock(&rig.mac.0).closed, lock(&rig.health).mute), (0, mute));
        }
    }

    #[test]
    fn the_time_it_takes_to_open_a_device_does_not_count_as_silence() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), None);
        rig.mac.opened();
        rig.only_silence_plays();
        lock(&rig.mac.0).slow = Some(("built-in", 8));
        assert_eq!(rig.check(5, Some(Channel::Mic)), ["built-in"], "until 13");
        assert!(rig.check(17, Some(Channel::Mic)).is_empty(), "it has had 4 s to deliver something");
        assert_eq!(rig.keeper.silent, Duration::from_secs(9), "the tap was looked at for 5 s and for 4 s");
        assert_eq!(rig.check(18, None), ["tap"]);
    }

    #[test]
    fn without_a_choice_the_default_microphone_is_followed() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true), ("airpods", false)]), None);
        rig.mac.opened();
        rig.mac.plug(&[("built-in", false), ("airpods", true)]);
        assert_eq!(rig.check(5, None), ["airpods"]);
    }

    #[test]
    fn a_side_that_stops_delivering_is_opened_again() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), None);
        rig.mac.opened();
        assert!(rig.check(4, None).is_empty());
        assert!(rig.check(8, Some(Channel::System)).is_empty(), "may still come");
        assert_eq!(rig.check(9, Some(Channel::System)), ["tap"]);
        assert!(rig.check(12, Some(Channel::System)).is_empty(), "it gets the same time again");
        assert_eq!(rig.check(14, Some(Channel::System)), ["tap"]);
        assert_eq!(rig.check(20, Some(Channel::Mic)), ["built-in"]);
    }

    #[test]
    fn a_dead_tap_is_replaced_and_failures_are_told_until_it_works() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), None);
        rig.mac.opened();
        lock(&rig.mac.0).broken = vec![1];
        lock(&rig.mac.0).no_tap = true;
        assert!(rig.check(4, None).is_empty());
        assert_eq!(lock(&rig.health).system.problem.as_deref(), Some("no tap"));
        lock(&rig.mac.0).no_tap = false;
        assert!(rig.check(5, None).is_empty());
        assert_eq!(rig.check(7, None), ["tap"]);
        assert_eq!(lock(&rig.health).system.problem, None);

        rig.mac.plug(&[]);
        rig.check(11, None);
        assert_eq!(lock(&rig.health).mic.problem, None, "a microphone that delivers is left alone");
        assert!(rig.check(17, Some(Channel::Mic)).is_empty());
        assert_eq!(lock(&rig.health).mic.problem.as_deref(), Some("none is connected"));
    }

    #[test]
    fn deaf_means_that_an_app_plays_and_nothing_ever_arrived() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), None);
        rig.check(100, None);
        assert!(!lock(&rig.health).deaf, "nothing plays");
        rig.only_silence_plays();
        assert_eq!((rig.seconds(101..=129), lock(&rig.health).deaf), (vec![110], false));
        rig.sources[1].push(vec![0.0; 10], 48_000.0, None);
        rig.check(130, None);
        assert!(lock(&rig.health).deaf, "zeros are not sound, and a new tap doesn't start over");
        rig.sources[1].push(vec![0.0, 1e-7], 48_000.0, None);
        rig.check(131, None);
        assert!(!lock(&rig.health).deaf);
        rig.seconds(132..=400);
        assert!(!lock(&rig.health).deaf, "it may hear, so this silence says nothing about permissions");
    }

    #[test]
    fn a_tap_that_goes_silent_while_an_app_plays_is_replaced_ever_less_often() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), None);
        rig.mac.opened();
        rig.sources[1].push(vec![0.5], 48_000.0, None);
        assert!(rig.seconds(1..=100).is_empty(), "nothing plays, so nothing is missed");
        rig.only_silence_plays();
        // 10 s, then 20, 40, 60 and 60 after the one before.
        assert_eq!(rig.seconds(101..=300), [110, 130, 170, 230, 290]);

        // The new tap brought the sound back: should it stop once more, that is noticed as fast as at first.
        rig.sources[1].push(vec![0.5], 48_000.0, None);
        assert_eq!(rig.seconds(301..=320), [311]);
        for s in 321..=400 {
            rig.sources[1].push(vec![0.0, 1e-7], 48_000.0, None);
            assert!(rig.check(s, None).is_empty(), "even a silent call isn't all zeros");
        }
    }

    #[test]
    fn a_silent_tap_is_closed_before_the_next_is_opened_and_that_is_tried_until_it_works() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), None);
        rig.mac.opened();
        rig.only_silence_plays();
        let closed = Arc::new(Mutex::new(None));
        let (mac, seen) = (rig.mac.clone(), closed.clone());
        lock(&rig.mac.0).on_tap = Some(Box::new(move |_| *lock(&seen) = Some(lock(&mac.0).closed)));
        assert_eq!(rig.seconds(1..=10), [10]);
        assert_eq!(*lock(&closed), Some(1), "closed by the time the new one is opened");

        lock(&rig.mac.0).no_tap = true;
        assert!(rig.seconds(11..=33).is_empty());
        assert_eq!(lock(&rig.health).system.problem.as_deref(), Some("no tap"));
        lock(&rig.mac.0).no_tap = false;
        assert_eq!(rig.seconds(34..=40), [36], "3 s after the last try");
        assert_eq!(lock(&rig.health).system.problem, None);
        assert_eq!(rig.keeper.mic_uid, "built-in");
        assert_eq!(lock(&rig.mac.0).closed, 2, "the microphone isn't touched");
    }

    // ------------------------------------------------------------ the whole capture

    type Got = Arc<Mutex<Vec<(Channel, usize, f64)>>>;

    fn capture(mac: &Fake) -> (LiveCapture<Fake>, Got) {
        let got = Got::default();
        let sink = got.clone();
        let on_buffer: OnBuffer = Box::new(move |channel, samples, at| {
            assert!(samples.len() != 13, "unlucky");
            lock(&sink).push((channel, samples.len(), at));
        });
        (LiveCapture::with(mac.clone(), on_buffer, None, End::default()), got)
    }

    fn stamp(host: u64, flags: AudioTimeStampFlags) -> AudioTimeStamp {
        let mut when: AudioTimeStamp = unsafe { std::mem::zeroed() };
        (when.mHostTime, when.mFlags) = (host, flags);
        when
    }

    #[test]
    fn everything_captured_is_delivered_before_stop_returns_and_nothing_after() {
        let mac = Fake::with(&[("built-in", true)]);
        let (mut capture, got) = capture(&mac);
        assert!(capture.health().mic.last_buffer.is_none());
        capture.start().unwrap();
        let [mic, system] = capture.sources.clone().unwrap();
        let host = unsafe { AudioGetCurrentHostTime() };
        let when = stamp(host, AudioTimeStampFlags::HostTimeValid);
        system.push(vec![0.5; 480], 48_000.0, Some(&when));
        recorder::Sink::push(&*mic, &[1, 2, 3], Some(&when));
        mic.push(vec![0.1; 13], 16_000.0, Some(&when)); // panics in the meeting
        mic.push(vec![0.1; 5], 0.0, Some(&when));
        capture.stop();

        let at = host_time(Some(&when)).unwrap();
        assert_eq!(lock(&mac.0).closed, 2);
        {
            let got = lock(&got);
            assert_eq!(got[0].0, Channel::System);
            assert!((150..=160).contains(&got[0].1) && got[0].2 == at, "{got:?}");
            assert_eq!(got[1], (Channel::Mic, 3, at));
            assert_eq!(got.len(), 4, "and what each device recorded last, but not after the end: {got:?}");
        }
        let health = capture.health();
        assert!(health.mic.last_buffer.is_some() && health.system.last_buffer.is_some() && health.error.is_none());
        assert_eq!((health.callback_errors, health.callback_error.as_str()), (2, "invalid audio sample rate (0)"));
        mic.push(vec![0.1; 5], 16_000.0, Some(&when));
        assert_eq!(lock(&got).len(), 4);
        assert!(capture.start().is_err(), "once only");
    }

    #[test]
    fn a_hung_check_is_told_but_ends_the_capture_only_if_nothing_arrives() {
        const SOON: Duration = Duration::from_secs(20);
        for (call, side) in [("inputs", Channel::Mic), ("playing", Channel::System)] {
            let mac = Fake::with(&[("built-in", true)]);
            let (mut capture, _) = capture(&mac);
            capture.timing.check_every = Duration::from_millis(1);
            capture.start().unwrap();
            let [mic, system] = capture.sources.clone().unwrap();
            system.push(vec![0.0; 10], 48_000.0, None); // silence, so that it matters whether an app plays
            let (hangs, go) = mac.hang(call);
            // Late enough to look for a better microphone, too early for a stall.
            lock(&mac.0).clock = Some(Instant::now() + Duration::from_secs(4));
            hangs.recv_timeout(SOON).unwrap();

            let (_, began) = capture.watch.call().unwrap();
            let after = |s| {
                let mut health = Health::default();
                health.mic.last_buffer = mic.last();
                health.system.last_buffer = system.last();
                capture.note_hung(&mut health, began + Duration::from_secs(s));
                let problem = |c: ChannelHealth| c.problem.is_some();
                (problem(health.mic), problem(health.system), health.error)
            };
            let (on_mic, on_system) = (side == Channel::Mic, side == Channel::System);
            assert_eq!(after(9), (false, false, None), "just slow");
            assert_eq!(after(10), (on_mic, on_system, None));
            for working in [&mic, &system] {
                working.arrived(began + Duration::from_secs(100));
                assert_eq!(after(101), (on_mic, on_system, None), "the other or even both still work");
                working.arrived(began);
            }
            let error = format!("CoreAudio stopped responding ({})", side_name(side));
            assert_eq!(after(30), (on_mic, on_system, Some(error)));

            capture.timing.hung_after = Duration::ZERO;
            let health = capture.health();
            assert_eq!((health.mic.problem.is_some(), health.system.problem.is_some()), (on_mic, on_system));
            capture.timing.hung_after = HUNG_AFTER;
            drop(go);
            capture.stop();
            let health = capture.health();
            assert_eq!((health.mic.problem, health.system.problem, health.error), (None, None, None), "it returned");
        }
    }

    #[test]
    fn a_device_that_cannot_be_closed_in_time_is_told() {
        let mac = Fake::with(&[("built-in", true)]);
        let (mut capture, _) = capture(&mac);
        capture.start().unwrap();
        let (hangs, _go) = mac.hang("close");
        capture.stop_with(Duration::from_millis(50));
        assert!(hangs.recv_timeout(Duration::from_secs(20)).is_ok());
        let error = capture.health().error.unwrap();
        assert!(error.starts_with("CoreAudio didn't close the "), "{error}");
    }

    #[test]
    fn the_name_of_the_microphone_is_that_of_the_one_opened() {
        let mac = Fake::with(&[("headset", false), ("built-in", true)]);
        for device in &mut lock(&mac.0).inputs {
            device.name = format!("The {}", device.uid);
        }
        let mut capture =
            LiveCapture::with(mac.clone(), Box::new(|_, _, _| {}), Some("headset".into()), End::default());
        capture.timing.check_every = Duration::from_millis(1);
        assert_eq!(capture.microphone(), None);
        // Gone between the choice and the start.
        let headset = lock(&mac.0).inputs.remove(0);
        assert_eq!(capture.start(), Ok(None));
        assert_eq!(capture.microphone().as_deref(), Some("The built-in"));
        {
            let mut mac = lock(&mac.0);
            mac.inputs.push(headset);
            mac.clock = Some(Instant::now() + Duration::from_secs(4));
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while capture.microphone().as_deref() != Some("The headset") {
            assert!(Instant::now() < deadline, "back, but not used: {:?}", capture.microphone());
            std::thread::sleep(Duration::from_millis(1));
        }
        capture.stop();
    }

    #[test]
    fn the_end_is_the_same_moment_on_every_clock() {
        let end = End::default();
        assert_eq!((end.instant(), end.wall()), (None, None));
        let before = (Instant::now(), SystemTime::now());
        end.clone().now();
        let (instant, wall) = (end.instant().unwrap(), end.wall().unwrap());
        assert!(instant >= before.0 && instant <= Instant::now());
        assert!(wall >= before.1 && wall <= SystemTime::now());
        end.now();
        assert_eq!((end.instant(), end.wall()), (Some(instant), Some(wall)), "the first one counts");
    }

    #[test]
    fn a_failed_start_says_which_side_and_leaves_nothing_open() {
        let mac = Fake::with(&[]);
        assert_eq!(capture(&mac).0.start(), Err("microphone: none is connected".into()));
        let mac = Fake::with(&[("built-in", true)]);
        lock(&mac.0).no_tap = true;
        assert_eq!(capture(&mac).0.start(), Err("system audio: no tap".into()));
        assert_eq!(lock(&mac.0).closed, 1);
        let mac = Fake::with(&[("built-in", true)]);
        lock(&mac.0).panic = true;
        assert_eq!(capture(&mac).0.start(), Err("bad device".into()));
        let mac = Fake::with(&[("built-in", true)]);
        lock(&mac.0).asleep = true;
        assert!(capture(&mac).0.start().unwrap_err().contains("asleep"));
        assert!(mac.opened().is_empty());
    }

    #[test]
    fn the_recording_ends_in_time_even_within_a_buffer() {
        let (queue, blocks) = mpsc::sync_channel(3);
        let when = stamp(1 << 40, AudioTimeStampFlags::HostTimeValid);
        let host = host_time(Some(&when)).unwrap() + 0.0100001;
        let (instant, wall) = (Instant::now() - Duration::from_secs(9), SystemTime::UNIX_EPOCH);
        let end = End(Arc::new(OnceLock::from(Moment { host, instant, wall })));
        end.now(); // too late to move it
        assert_eq!((end.instant(), end.wall()), (Some(instant), Some(wall)));
        let source = Source::new(Channel::Mic, queue, end);
        source.push(vec![0.5; 800], 16_000.0, Some(&when));
        source.push(vec![0.5; 800], 16_000.0, Some(&stamp((1 << 40) + (1 << 30), AudioTimeStampFlags::HostTimeValid)));
        source.close();
        let lengths: Vec<usize> = blocks.iter().map(|b| b.samples.len()).collect();
        assert_eq!(lengths, [160]);
    }

    #[test]
    fn a_stuck_meeting_loses_audio_instead_of_filling_the_memory() {
        let mac = Fake::with(&[("built-in", true)]);
        let (go, wait) = mpsc::channel::<()>();
        let on_buffer: OnBuffer = Box::new(move |_, _, _| assert!(wait.recv().is_err()));
        let mut capture = LiveCapture::with(mac, on_buffer, None, End::default());
        capture.start().unwrap();
        let [mic, _] = capture.sources.clone().unwrap();
        for _ in 0..BACKLOG + 10 {
            mic.push(vec![0.1], 16_000.0, None);
        }
        let health = capture.health();
        assert!((8..=10).contains(&health.callback_errors), "{}", health.callback_errors);
        assert_eq!(health.callback_error, "audio comes faster than it can be saved");
        lock(&capture.health).callback_error = "odd buffer".into();
        assert_eq!(capture.health().callback_error, "audio comes faster than it can be saved; odd buffer");
        drop(go);
        capture.stop();
    }

    #[test]
    fn a_buffer_without_a_time_ended_now() {
        let (queue, blocks) = mpsc::sync_channel(3);
        let source = Source::new(Channel::Mic, queue, End::default());
        source.push(vec![], 16_000.0, None);
        assert!(source.last().is_none() && blocks.try_recv().is_err(), "nothing came");
        for when in [
            None,
            Some(stamp(5, AudioTimeStampFlags::SampleTimeValid)),
            Some(stamp(0, AudioTimeStampFlags::HostTimeValid)),
        ] {
            source.push(vec![0.0; 16_000], 16_000.0, when.as_ref());
            let at = blocks.recv().unwrap().at;
            assert!((host_now() - 1.0 - at).abs() < 0.5, "{at}");
        }
    }

    #[test]
    fn capture_needs_audio_hardware_that_has_power() {
        assert!(audio_powered(Some(0b1111)), "awake");
        assert!(!audio_powered(Some(0b1001)), "dark wake: processor and network only");
        assert!(audio_powered(None), "unknown: let the capture itself find out");
    }

    #[test]
    fn resampler_weight_cache_stays_accurate_across_integer_boundaries() {
        let mut r = Resampler::default();
        let input = tone(1000.0, 44_100.0, 44_100 * 2);
        let mut out = Vec::new();
        for piece in input.chunks(512) {
            out.extend(r.process(piece.to_vec(), 44_100.0));
        }
        let expected = tone(1000.0, 16_000.0, out.len());
        let error: Vec<f32> = out.iter().zip(expected).map(|(a, b)| a - b).collect();
        assert!(rms(&error[100..]) < 0.005, "44.1 kHz drift/cache error: {}", rms(&error[100..]));
    }

    #[test]
    fn source_sanitizes_non_finite_samples_and_invalid_rate_without_time() {
        let (queue, blocks) = mpsc::sync_channel(4);
        let source = Source::new(Channel::System, queue, End::default());
        source.push(vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY], 48_000.0, None);
        assert!(!source.heard.load(Ordering::Relaxed), "non-finite samples must not count as sound");
        let block = blocks.recv().unwrap();
        assert_eq!(block.samples, [0.0, 0.0, 0.0]);
        assert!(block.at.is_finite());

        source.push(vec![0.1; 4], 0.0, None);
        let bad = blocks.recv().unwrap();
        assert!(bad.at.is_finite(), "zero rate without timestamp must not yield -inf: {}", bad.at);

        source.heard.store(false, Ordering::Relaxed);
        for at in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            source.push_at(vec![0.1; 4], 48_000.0, at);
        }
        assert!(blocks.try_recv().is_err(), "audio without a usable time is ignored");
        assert!(!source.heard.load(Ordering::Relaxed));
    }

    #[test]
    fn early_sound_during_tap_open_is_not_discarded() {
        let mac = Fake::with(&[("built-in", true)]);
        lock(&mac.0).on_tap = Some(Box::new(|source| {
            source.push(vec![0.2; 480], 48_000.0, None);
        }));
        let mut rig = Rig::new(mac, None);
        rig.mac.opened();
        rig.only_silence_plays();
        // Second 1 consumes the early sound (clearing `unheard` and resetting silence), so the
        // silent-tap timer starts at second 1 (reopening at 11 and 31) and `deaf` stays false.
        assert_eq!(rig.seconds(1..=40), [11, 31]);
        assert!(!lock(&rig.health).deaf);
    }

    #[test]
    fn a_stalled_tap_does_not_count_as_deaf_and_keeps_patience() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), None);
        rig.mac.opened();
        rig.only_silence_plays();
        // Tap never delivers any buffers: reopens on stall, never falsely marks deaf or backs off patience.
        for s in 1..=35 {
            rig.check(s, Some(Channel::System));
        }
        assert!(!lock(&rig.health).deaf);
        assert_eq!(rig.keeper.patience, SILENT_AFTER);
    }

    #[test]
    fn a_broken_microphone_is_closed_even_when_no_replacement_is_connected() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), None);
        rig.mac.opened();
        rig.mac.plug(&[]);
        rig.check(6, Some(Channel::Mic));
        assert_eq!(lock(&rig.mac.0).closed, 1, "stalled mic stream must be closed, not leaked open");
        assert_eq!(lock(&rig.health).mic.problem.as_deref(), Some("none is connected"));
    }

    #[test]
    fn a_queue_is_only_broken_once_it_stops_after_running() {
        let state = WasRunning::default();
        for (running, usable) in [
            (None, true),
            (Some(false), true), // still starting
            (None, true),
            (Some(false), true), // unknown didn't count as running
            (Some(true), true),
            (None, true),
            (Some(false), false),
            (Some(false), false),
            (None, true),
            (Some(true), true),
        ] {
            assert_eq!(state.usable(running), usable, "{running:?}");
        }
    }

    #[test]
    fn dark_wake_leaves_the_microphone_closed_until_audio_hardware_returns() {
        let asleep = "the Mac is asleep; audio hardware is off";
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), None);
        rig.mac.opened();
        lock(&rig.mac.0).broken = vec![0];
        lock(&rig.mac.0).asleep = true;
        for s in [4, 8] {
            assert!(rig.check(s, None).is_empty());
            assert_eq!(lock(&rig.health).mic.problem.as_deref(), Some(asleep));
            assert_eq!(lock(&rig.mac.0).closed, 1, "only the broken one");
            rig.mac.plug(&[]); // even if the devices are gone too, that is the reason
        }
        rig.mac.plug(&[("built-in", true)]);
        assert_eq!(lock(&rig.health).system.problem, None);
        lock(&rig.mac.0).asleep = false;
        assert!(rig.check(10, None).is_empty(), "2 s after the last try");
        assert_eq!(rig.check(11, None), ["built-in"]);
        assert_eq!(lock(&rig.health).mic.problem, None);

        // One that works is kept, and a better one has to wait.
        let mut rig = waiting_for_headset();
        lock(&rig.mac.0).asleep = true;
        assert!(rig.check(4, None).is_empty());
        assert_eq!((lock(&rig.mac.0).closed, lock(&rig.health).mic.problem.clone()), (0, None));
        lock(&rig.mac.0).asleep = false;
        assert_eq!(rig.check(7, None), ["headset"]);

        // The hardware may also go off between the first look and the start.
        let mac = Fake::with(&[("built-in", true)]);
        lock(&mac.0).asleep = true;
        let (queue, _blocks) = mpsc::sync_channel(1);
        let sources = [Channel::Mic, Channel::System].map(|c| Source::new(c, queue.clone(), End::default()));
        let failed = Keeper::open(mac.clone(), None, sources, Arc::default(), Arc::default()).err();
        assert_eq!(failed, Some(format!("microphone: {asleep}")));
        assert!(mac.opened().is_empty());
    }

    #[test]
    fn dark_wake_pauses_reopening_until_audio_hardware_returns() {
        let mut rig = Rig::new(Fake::with(&[("built-in", true)]), None);
        rig.mac.opened();
        lock(&rig.mac.0).broken = vec![1];
        lock(&rig.mac.0).asleep = true;
        assert!(rig.check(4, None).is_empty());
        assert!(lock(&rig.health).system.problem.as_deref().is_some_and(|p| p.contains("asleep")));
        lock(&rig.mac.0).asleep = false;
        assert_eq!(rig.check(7, None), ["tap"]);
        assert_eq!(lock(&rig.health).system.problem, None);
    }
}
