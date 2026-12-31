//! Microphone capture to in-memory 16 kHz mono WAV via macOS AudioQueue (AudioToolbox).
//!
//! AudioQueue runs on its own non-realtime thread, lets CoreAudio resample from whatever rate the
//! hardware is locked to (48 kHz built-in, 16/24 kHz Bluetooth, FaceTime voice processing), and
//! avoids the stop deadlock PortAudio had when another app was playing audio or on a call.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use objc2_core_audio_types::{
    AudioStreamBasicDescription, AudioTimeStamp, kAudioFormatFlagIsPacked, kAudioFormatFlagIsSignedInteger,
    kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFString;

use crate::devices::{InputDevice, fourcc};
use crate::engine::Mic;
use crate::util::lock;

pub const SAMPLE_RATE: u32 = 16_000;
// Four 50 ms buffers give 200 ms of headroom against CPU spikes while still refreshing the volume
// meter at ~20 Hz.
const BUFFERS: usize = 4;
const BUFFER_BYTES: u32 = SAMPLE_RATE / 20 * 2;

const PROP_CURRENT_DEVICE: u32 = fourcc(b"aqcd"); // a CFStringRef UID
const PROP_IS_RUNNING: u32 = fourcc(b"aqrn"); // a UInt32

type QueueRef = *mut c_void;

/// The start of an AudioQueueBuffer; CoreAudio owns it.
#[repr(C)]
struct Buffer {
    capacity: u32,
    data: *mut c_void,
    size: u32,
}

type InputCallback =
    unsafe extern "C" fn(*mut c_void, QueueRef, *mut Buffer, *const AudioTimeStamp, u32, *const c_void);

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewInput(
        format: *const AudioStreamBasicDescription,
        callback: InputCallback,
        user: *mut c_void,
        run_loop: *const c_void,
        mode: *const c_void,
        flags: u32,
        queue: *mut QueueRef,
    ) -> i32;
    fn AudioQueueGetProperty(queue: QueueRef, id: u32, data: *mut c_void, size: *mut u32) -> i32;
    fn AudioQueueSetProperty(queue: QueueRef, id: u32, data: *const c_void, size: u32) -> i32;
    fn AudioQueueAllocateBuffer(queue: QueueRef, size: u32, buffer: *mut *mut Buffer) -> i32;
    fn AudioQueueEnqueueBuffer(queue: QueueRef, buffer: *mut Buffer, packets: u32, descriptions: *const c_void) -> i32;
    fn AudioQueueStart(queue: QueueRef, time: *const c_void) -> i32;
    fn AudioQueueStop(queue: QueueRef, immediate: u8) -> i32;
    fn AudioQueueDispose(queue: QueueRef, immediate: u8) -> i32;
}

/// An OSStatus, with its 4-char code when it has one: 560227702 is '!dev', -50 stays numeric.
pub fn format_osstatus(status: i32) -> String {
    let raw = status.to_be_bytes();
    if raw.iter().all(|b| (0x20..=0x7e).contains(b)) {
        format!("OSStatus {status} ('{}')", String::from_utf8_lossy(&raw))
    } else {
        format!("OSStatus {status}")
    }
}

pub(crate) fn check(status: i32, action: &str) -> Result<(), String> {
    if status == 0 { Ok(()) } else { Err(format!("{action} failed: {}", format_osstatus(status))) }
}

/// Takes what an input queue records, on the queue's own thread.
pub(crate) trait Sink: Send + Sync {
    /// `when`: the time of the first sample, if CoreAudio says.
    fn push(&self, block: &[i16], when: Option<&AudioTimeStamp>);
}

/// A dictation, as far as it has been recorded.
#[derive(Default)]
struct Capture {
    samples: Mutex<Vec<i16>>,
    level: AtomicU32, // f32 bits
    peak: AtomicU32,
}

impl Sink for Capture {
    fn push(&self, block: &[i16], _when: Option<&AudioTimeStamp>) {
        if block.is_empty() {
            return;
        }
        let power = block.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / block.len() as f64;
        self.level.store(((power.sqrt() / 32768.0) as f32).to_bits(), Ordering::Relaxed);
        let peak = block.iter().map(|s| u32::from(s.unsigned_abs())).max().unwrap_or(0);
        self.peak.fetch_max(peak, Ordering::Relaxed);
        lock(&self.samples).extend_from_slice(block);
    }
}

struct Shared<S> {
    sink: Arc<S>,
    stopping: AtomicBool,
}

/// One AudioQueue input session: 16 kHz mono from one device.
pub(crate) struct Stream<S: Sink> {
    queue: QueueRef,
    shared: Arc<Shared<S>>,
    /// The callback's own reference, given back once no callback can run any more.
    user: *const Shared<S>,
}

// An AudioQueue may be used from any thread.
unsafe impl<S: Sink> Send for Stream<S> {}

unsafe extern "C" fn on_input<S: Sink>(
    user: *mut c_void,
    queue: QueueRef,
    buffer: *mut Buffer,
    when: *const AudioTimeStamp,
    _: u32,
    _: *const c_void,
) {
    unsafe { receive::<S>(user, buffer, when, || _ = AudioQueueEnqueueBuffer(queue, buffer, 0, null())) };
}

/// Hands a filled buffer to the sink, then back to the queue with `enqueue` unless that is stopping.
unsafe fn receive<S: Sink>(
    user: *mut c_void,
    buffer: *mut Buffer,
    when: *const AudioTimeStamp,
    enqueue: impl FnOnce(),
) {
    if user.is_null() || buffer.is_null() {
        return;
    }
    let (shared, buf, when) = unsafe { (&*(user as *const Shared<S>), &*buffer, when.as_ref()) };
    if buf.size > 1 && !buf.data.is_null() {
        // Also while stopping, so that the last partial buffer isn't cut off.
        let block = unsafe { std::slice::from_raw_parts(buf.data as *const i16, buf.size as usize / 2) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| shared.sink.push(block, when)));
    }
    if !shared.stopping.load(Ordering::Acquire) {
        enqueue();
    }
}

impl<S: Sink> Stream<S> {
    /// None: the default input.
    pub(crate) fn open(device_uid: Option<&str>, sink: Arc<S>) -> Result<Self, String> {
        let format = AudioStreamBasicDescription {
            mSampleRate: f64::from(SAMPLE_RATE),
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked, // little-endian
            mBytesPerPacket: 2,
            mFramesPerPacket: 1,
            mBytesPerFrame: 2,
            mChannelsPerFrame: 1,
            mBitsPerChannel: 16,
            mReserved: 0,
        };
        let shared = Arc::new(Shared { sink, stopping: AtomicBool::new(false) });
        let user = Arc::into_raw(shared.clone());
        let mut stream = Stream { queue: null_mut(), shared, user };
        let mut queue = null_mut();
        // No run loop: the callback runs on the queue's own thread.
        let status =
            unsafe { AudioQueueNewInput(&format, on_input::<S>, user as *mut c_void, null(), null(), 0, &mut queue) };
        check(status, "AudioQueueNewInput")?;
        stream.queue = queue; // only now is there one to dispose of
        if let Some(uid) = device_uid {
            let uid = CFString::from_str(uid);
            let ptr: *const CFString = &*uid; // the property is a pointer to a CFStringRef
            let status = unsafe {
                AudioQueueSetProperty(
                    stream.queue,
                    PROP_CURRENT_DEVICE,
                    (&raw const ptr).cast(),
                    size_of_val(&ptr) as u32,
                )
            };
            check(status, "AudioQueueSetProperty(CurrentDevice)")?;
        }
        for _ in 0..BUFFERS {
            let mut buffer = null_mut();
            check(
                unsafe { AudioQueueAllocateBuffer(stream.queue, BUFFER_BYTES, &mut buffer) },
                "AudioQueueAllocateBuffer",
            )?;
            check(unsafe { AudioQueueEnqueueBuffer(stream.queue, buffer, 0, null()) }, "AudioQueueEnqueueBuffer")?;
        }
        Ok(stream)
    }

    pub(crate) fn start(&self) -> Result<(), String> {
        check(unsafe { AudioQueueStart(self.queue, null()) }, "AudioQueueStart")
    }

    /// Whether CoreAudio says this queue is currently running; None if the query fails.
    pub(crate) fn is_running(&self) -> Option<bool> {
        if self.queue.is_null() {
            return Some(false);
        }
        let mut running = 0u32;
        let mut size = size_of_val(&running) as u32;
        let status =
            unsafe { AudioQueueGetProperty(self.queue, PROP_IS_RUNNING, (&raw mut running).cast(), &mut size) };
        (status == 0 && size == size_of_val(&running) as u32).then_some(running != 0)
    }

    /// Synchronous: the last partial buffer has been delivered when it returns.
    pub(crate) fn stop(&self) -> Result<(), String> {
        self.shared.stopping.store(true, Ordering::Release);
        check(unsafe { AudioQueueStop(self.queue, 1) }, "AudioQueueStop")
    }
}

impl<S: Sink> Drop for Stream<S> {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        // A synchronous dispose frees the queue and its buffers; no callback runs after it. If it fails,
        // one still might, so its reference is leaked.
        if self.queue.is_null() || unsafe { AudioQueueDispose(self.queue, 1) } == 0 {
            drop(unsafe { Arc::from_raw(self.user) });
        }
    }
}

struct StreamState<S = Stream<Capture>> {
    stream: Option<S>,
    abandoned: bool,
}

impl<S> Default for StreamState<S> {
    fn default() -> Self {
        StreamState { stream: None, abandoned: false }
    }
}

impl<S> StreamState<S> {
    fn install(&mut self, stream: S) -> Result<(), S> {
        if self.abandoned {
            return Err(stream);
        }
        self.stream = Some(stream);
        Ok(())
    }

    fn take(&mut self) -> Option<S> {
        self.stream.take()
    }

    fn abandon(&mut self) -> Option<S> {
        self.abandoned = true;
        self.stream.take()
    }
}

/// `start` and `stop` may hang inside CoreAudio, so no lock is held across them and a stream being
/// started or stopped lives on the calling thread's stack: if that thread never returns, the
/// callback's data is never freed under CoreAudio's feet.
#[derive(Default)]
pub struct Recorder {
    state: Mutex<StreamState>,
    capture: Mutex<Arc<Capture>>,
}

impl Recorder {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Mic for Recorder {
    fn start(&self, device: Option<&InputDevice>) -> Result<(), String> {
        {
            let state = lock(&self.state);
            if state.stream.is_some() {
                return Ok(());
            }
            if state.abandoned {
                return Err("the microphone took too long to start".into());
            }
        }
        let uid = match device {
            Some(d) if d.uid.is_empty() => return Err(format!("input device {} is no longer available", d.name)),
            d => d.map(|d| d.uid.as_str()),
        };
        let capture = Arc::new(Capture::default());
        *lock(&self.capture) = capture.clone();
        let stream = Stream::open(uid, capture)?;
        stream.start()?;
        let installed = lock(&self.state).install(stream);
        if let Err(stream) = installed {
            // Drop outside the lock: disposing the AudioQueue may take time.
            drop(stream);
            return Err("the microphone took too long to start".into());
        }
        Ok(())
    }

    fn stop(&self) -> Result<(Vec<u8>, f64), String> {
        // Forget the stream first: a broken one must not leave the recorder "recording".
        let Some(stream) = lock(&self.state).take() else { return Ok((vec![], 0.0)) };
        stream.stop()?;
        let capture = stream.shared.sink.clone();
        drop(stream);
        let samples = std::mem::take(&mut *lock(&capture.samples));
        Ok((crate::audio::encode_wav(&samples, SAMPLE_RATE), samples.len() as f64 / f64::from(SAMPLE_RATE)))
    }

    fn recording(&self) -> bool {
        lock(&self.state).stream.is_some()
    }

    fn level(&self) -> f32 {
        f32::from_bits(lock(&self.capture).level.load(Ordering::Relaxed))
    }

    fn peak(&self) -> u32 {
        lock(&self.capture).peak.load(Ordering::Relaxed)
    }

    fn abandon(&self) {
        // Left untouched and never freed: stopping or disposing it would hang the caller too.
        let stream = lock(&self.state).abandon();
        std::mem::forget(stream);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osstatus_shows_its_code_when_printable() {
        assert_eq!(format_osstatus(560227702), "OSStatus 560227702 ('!dev')");
        assert_eq!(format_osstatus(-50), "OSStatus -50");
    }

    #[test]
    fn capture_keeps_samples_level_and_peak() {
        let c = Capture::default();
        c.push(&[0, 0, 0, 0], None);
        assert_eq!(c.peak.load(Ordering::Relaxed), 0, "pure silence must stay recognisable");
        c.push(&[i16::MIN, 16384], None);
        c.push(&[-8192, 8192], None);
        c.push(&[], None);
        assert_eq!(c.peak.load(Ordering::Relaxed), 32768);
        assert_eq!(f32::from_bits(c.level.load(Ordering::Relaxed)), 0.25, "the loudness of the latest block");
        assert_eq!(*lock(&c.samples), [0, 0, 0, 0, i16::MIN, 16384, -8192, 8192]);
    }

    #[test]
    fn the_callback_ignores_null_pointers() {
        let sink = Arc::new(Capture::default());
        let shared = Shared { sink: sink.clone(), stopping: AtomicBool::new(true) }; // so nothing is enqueued
        let mut data = [100i16, -200];
        let mut buffer = Buffer { capacity: 4, data: data.as_mut_ptr().cast(), size: 4 };
        let user = (&raw const shared).cast_mut().cast::<c_void>();
        let call = |user, buffer| unsafe { on_input::<Capture>(user, null_mut(), buffer, null(), 0, null()) };
        call(null_mut(), &mut buffer);
        call(user, null_mut());
        assert!(lock(&sink.samples).is_empty());
        call(user, &mut buffer);
        assert_eq!(*lock(&sink.samples), [100, -200]);
    }

    /// Keeps each block with the host time it came with.
    #[derive(Default)]
    struct Blocks(Mutex<Vec<(Vec<i16>, Option<u64>)>>);

    impl Sink for Blocks {
        fn push(&self, block: &[i16], when: Option<&AudioTimeStamp>) {
            assert!(block != [13], "unlucky");
            lock(&self.0).push((block.to_vec(), when.map(|w| w.mHostTime)));
        }
    }

    #[test]
    fn a_buffer_is_delivered_with_its_time_and_goes_back_unless_stopping() {
        let sink = Arc::new(Blocks::default());
        let shared = Shared { sink: sink.clone(), stopping: AtomicBool::new(false) };
        let user = (&raw const shared).cast_mut().cast::<c_void>();
        // What the sink got, and whether the buffer was given back.
        let receive = |user, buffer: *mut Buffer, when: *const AudioTimeStamp| {
            let mut enqueued = false;
            unsafe { receive::<Blocks>(user, buffer, when, || enqueued = true) };
            (std::mem::take(&mut *lock(&sink.0)), enqueued)
        };
        let mut when: AudioTimeStamp = unsafe { std::mem::zeroed() };
        when.mHostTime = 42;
        let mut data = [100i16, -200, 300];
        let mut buffer = Buffer { capacity: 6, data: data.as_mut_ptr().cast(), size: 4 };

        assert_eq!(receive(user, &mut buffer, &when), (vec![(vec![100, -200], Some(42))], true));
        assert_eq!(receive(user, &mut buffer, null()), (vec![(vec![100, -200], None)], true));
        assert_eq!(receive(null_mut(), &mut buffer, &when), (vec![], false));
        assert_eq!(receive(user, null_mut(), &when), (vec![], false));

        // Nothing in it, but the queue needs it back.
        let mut empty = Buffer { size: 0, ..buffer };
        assert_eq!(receive(user, &mut empty, &when), (vec![], true));
        let mut nowhere = Buffer { data: null_mut(), ..buffer };
        assert_eq!(receive(user, &mut nowhere, &when), (vec![], true));
        let mut unlucky = [13i16];
        let mut panics = Buffer { capacity: 2, data: unlucky.as_mut_ptr().cast(), size: 2 };
        assert_eq!(receive(user, &mut panics, &when), (vec![], true));

        shared.stopping.store(true, Ordering::Release);
        let last = receive(user, &mut buffer, &when);
        assert_eq!(last, (vec![(vec![100, -200], Some(42))], false), "the last one is kept but not reused");
    }

    #[test]
    fn the_buffer_layout_matches_the_header() {
        assert_eq!(std::mem::offset_of!(Buffer, capacity), 0);
        assert_eq!(std::mem::offset_of!(Buffer, data), std::mem::size_of::<*mut c_void>());
        assert_eq!(std::mem::offset_of!(Buffer, size), 2 * std::mem::size_of::<*mut c_void>());
    }

    #[test]
    fn idle_recorder_defaults_and_validation() {
        let rec = Recorder::new();
        assert!(!rec.recording());
        assert_eq!(rec.level(), 0.0);
        assert_eq!(rec.peak(), 0);
        assert_eq!(rec.stop().unwrap(), (vec![], 0.0));

        let missing = InputDevice { id: 1, name: "Headset".into(), channels: 1, is_default: false, uid: String::new() };
        let err = rec.start(Some(&missing)).unwrap_err();
        assert!(err.contains("Headset") && err.contains("no longer available"), "{err}");
        assert!(!rec.recording());

        rec.abandon();
        let err = rec.start(None).unwrap_err();
        assert!(err.contains("took too long to start"), "{err}");
        assert!(!rec.recording());
    }

    #[test]
    fn stream_state_prevents_install_after_abandon() {
        struct FakeStream(Arc<AtomicBool>);
        impl Drop for FakeStream {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        // Normal install + take drops cleanly.
        let mut state = StreamState::<FakeStream>::default();
        let dropped = Arc::new(AtomicBool::new(false));
        assert!(state.install(FakeStream(dropped.clone())).is_ok());
        assert!(state.stream.is_some());
        drop(state.take());
        assert!(dropped.load(Ordering::Acquire));
        assert!(state.stream.is_none());

        // Abandon while active takes the stream so the caller can forget it without dropping.
        let active_dropped = Arc::new(AtomicBool::new(false));
        assert!(state.install(FakeStream(active_dropped.clone())).is_ok());
        std::mem::forget(state.abandon());
        assert!(!active_dropped.load(Ordering::Acquire), "abandoned live stream must be leaked, not disposed");
        assert!(state.stream.is_none());

        // Racing start finishing after abandon must reject and drop the newly opened stream.
        let late_dropped = Arc::new(AtomicBool::new(false));
        let err = state.install(FakeStream(late_dropped.clone())).expect_err("install after abandon must fail");
        drop(err);
        assert!(late_dropped.load(Ordering::Acquire), "late stream must be disposed outside the lock");
        assert!(state.stream.is_none());
    }
}
