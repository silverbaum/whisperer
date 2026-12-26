//! Microphone capture to in-memory 16 kHz mono WAV via macOS AudioQueue (AudioToolbox).
//!
//! AudioQueue runs on its own non-realtime thread, lets CoreAudio resample from whatever rate the
//! hardware is locked to (48 kHz built-in, 16/24 kHz Bluetooth, FaceTime voice processing), and
//! avoids the stop deadlock PortAudio had when another app was playing audio or on a call.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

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

type QueueRef = *mut c_void;

/// AudioStreamBasicDescription
#[repr(C)]
struct Format {
    sample_rate: f64,
    format_id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits_per_channel: u32,
    reserved: u32,
}

/// The start of an AudioQueueBuffer; CoreAudio owns it.
#[repr(C)]
struct Buffer {
    capacity: u32,
    data: *mut c_void,
    size: u32,
}

type InputCallback = unsafe extern "C" fn(*mut c_void, QueueRef, *mut Buffer, *const c_void, u32, *const c_void);

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewInput(
        format: *const Format,
        callback: InputCallback,
        user: *mut c_void,
        run_loop: *const c_void,
        mode: *const c_void,
        flags: u32,
        queue: *mut QueueRef,
    ) -> i32;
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

fn check(status: i32, action: &str) -> Result<(), String> {
    if status == 0 { Ok(()) } else { Err(format!("{action} failed: {}", format_osstatus(status))) }
}

/// What the capture callback fills in.
#[derive(Default)]
struct Capture {
    samples: Mutex<Vec<i16>>,
    level: AtomicU32, // f32 bits
    peak: AtomicU32,
    stopping: AtomicBool,
}

impl Capture {
    fn push(&self, block: &[i16]) {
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

/// One AudioQueue input session.
struct Stream {
    queue: QueueRef,
    capture: Arc<Capture>,
    /// The callback's own reference, given back once no callback can run any more.
    user: *const Capture,
}

// An AudioQueue may be used from any thread.
unsafe impl Send for Stream {}

unsafe extern "C" fn on_input(
    user: *mut c_void,
    queue: QueueRef,
    buffer: *mut Buffer,
    _: *const c_void,
    _: u32,
    _: *const c_void,
) {
    if buffer.is_null() {
        return;
    }
    let (capture, buf) = unsafe { (&*(user as *const Capture), &*buffer) };
    if buf.size > 1 && !buf.data.is_null() {
        // Also while stopping, so that the last partial buffer isn't cut off.
        let block = unsafe { std::slice::from_raw_parts(buf.data as *const i16, buf.size as usize / 2) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| capture.push(block)));
    }
    if !capture.stopping.load(Ordering::Acquire) {
        unsafe { AudioQueueEnqueueBuffer(queue, buffer, 0, null()) };
    }
}

impl Stream {
    fn open(device_uid: Option<&str>, capture: Arc<Capture>) -> Result<Self, String> {
        let format = Format {
            sample_rate: f64::from(SAMPLE_RATE),
            format_id: fourcc(b"lpcm"),
            flags: (1 << 2) | (1 << 3), // signed integer, packed (little-endian)
            bytes_per_packet: 2,
            frames_per_packet: 1,
            bytes_per_frame: 2,
            channels: 1,
            bits_per_channel: 16,
            reserved: 0,
        };
        let user = Arc::into_raw(capture.clone());
        let mut stream = Stream { queue: null_mut(), capture, user };
        // No run loop: the callback runs on the queue's own thread.
        let status =
            unsafe { AudioQueueNewInput(&format, on_input, user as *mut c_void, null(), null(), 0, &mut stream.queue) };
        check(status, "AudioQueueNewInput")?;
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

    fn start(&self) -> Result<(), String> {
        check(unsafe { AudioQueueStart(self.queue, null()) }, "AudioQueueStart")
    }

    /// Synchronous: the last partial buffer has been delivered when it returns.
    fn stop(&self) -> Result<(), String> {
        self.capture.stopping.store(true, Ordering::Release);
        check(unsafe { AudioQueueStop(self.queue, 1) }, "AudioQueueStop")
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.capture.stopping.store(true, Ordering::Release);
        if !self.queue.is_null() {
            // A synchronous dispose frees the queue and its buffers; no callback runs after it.
            unsafe { AudioQueueDispose(self.queue, 1) };
        }
        drop(unsafe { Arc::from_raw(self.user) });
    }
}

struct StreamState<S = Stream> {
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
        let capture = stream.capture.clone();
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
        c.push(&[0, 0, 0, 0]);
        assert_eq!(c.peak.load(Ordering::Relaxed), 0, "pure silence must stay recognisable");
        c.push(&[i16::MIN, 16384]);
        c.push(&[-8192, 8192]);
        c.push(&[]);
        assert_eq!(c.peak.load(Ordering::Relaxed), 32768);
        assert_eq!(f32::from_bits(c.level.load(Ordering::Relaxed)), 0.25, "the loudness of the latest block");
        assert_eq!(*lock(&c.samples), [0, 0, 0, 0, i16::MIN, 16384, -8192, 8192]);
    }

    #[test]
    fn coreaudio_abi_layouts_match_headers() {
        assert_eq!(std::mem::size_of::<Format>(), 40);
        assert_eq!(std::mem::offset_of!(Format, sample_rate), 0);
        assert_eq!(std::mem::offset_of!(Format, format_id), 8);
        assert_eq!(std::mem::offset_of!(Format, flags), 12);
        assert_eq!(std::mem::offset_of!(Format, bytes_per_packet), 16);
        assert_eq!(std::mem::offset_of!(Format, frames_per_packet), 20);
        assert_eq!(std::mem::offset_of!(Format, bytes_per_frame), 24);
        assert_eq!(std::mem::offset_of!(Format, channels), 28);
        assert_eq!(std::mem::offset_of!(Format, bits_per_channel), 32);
        assert_eq!(std::mem::offset_of!(Format, reserved), 36);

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
