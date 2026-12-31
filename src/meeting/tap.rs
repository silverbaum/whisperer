//! What the Mac plays, all apps together, from a Core Audio process tap.
//!
//! ScreenCaptureKit leaves out calls played by macOS's own daemons (FaceTime, iPhone calls); a
//! global tap has them. A tap can't be read by itself: it is an input stream of an aggregate
//! device, which needs a real output device as its clock on macOS 15 (on newer macOS a tap-only
//! aggregate device also works as a last resort). The built-in speakers are always there, so the
//! capture survives headphones coming and going; it doesn't have to be what is being listened to.
//!
//! CoreAudio's IOProc runs on a real-time thread: `on_io` never allocates or takes a lock, writing
//! directly into a bounded lock-free ring buffer drained by a dedicated thread (see there for `guarded`).
//!
//! A tap that isn't allowed to hear anything reports success and delivers zeros.

use std::cell::UnsafeCell;
use std::ffi::{CStr, c_void};
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use objc2::msg_send;
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, kAudioFormatFlagIsBigEndian,
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, kAudioFormatLinearPCM,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUUID};

use super::capture::{Source, Stream, host_now, host_time, valid_rate};
use crate::devices::{
    self, ClockOutput, InputCounts, SCOPE_GLOBAL, SCOPE_INPUT, SCOPE_OUTPUT, STREAMS, fourcc, input_counts,
    property_f64, property_struct, property_u32, property_words, rewrite_object, set_property_bytes,
};
use crate::recorder::check;
use crate::util::guarded;

const NOMINAL_RATE: u32 = fourcc(b"nsrt");
const IS_ALIVE: u32 = fourcc(b"livn");
const TAP_FORMAT: u32 = fourcc(b"tfmt");
const SUB_TAP_LIST: u32 = fourcc(b"atap");
const ACTIVE_SUB_DEVICES: u32 = fourcc(b"agrp");
const IO_PROC_STREAM_USAGE: u32 = fourcc(b"suse");

/// coreaudiod can briefly lag in publishing a new tap or aggregate device's properties.
const READY_ATTEMPTS: usize = 20;
const READY_POLL: Duration = Duration::from_millis(10);
/// Hardware input timestamps farther than this from `inNow` are treated as bogus.
const MAX_TIMESTAMP_SKEW_S: f64 = 5.0;
/// How often the non-realtime drain thread checks the ring buffer when idle.
const DRAIN_POLL: Duration = Duration::from_millis(5);
/// How long `Drop` waits for an in-flight RT callback before abandoning its resources.
const DROP_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

/// Power-of-two ring sizes: 262,144 floats (~1 MiB, >5 s at 48 kHz) and 512 packets.
const SAMPLE_CAP: usize = 1 << 18;
const PACKET_CAP: usize = 512;

type ProcId = *mut c_void;
type IoProc = unsafe extern "C" fn(
    u32,
    *const AudioTimeStamp,
    *const AudioBufferList,
    *const AudioTimeStamp,
    *mut AudioBufferList,
    *const AudioTimeStamp,
    *mut c_void,
) -> i32;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioHardwareCreateAggregateDevice(description: *const c_void, device: *mut u32) -> i32;
    fn AudioHardwareDestroyAggregateDevice(device: u32) -> i32;
    fn AudioDeviceCreateIOProcID(device: u32, f: IoProc, user: *mut c_void, id: *mut ProcId) -> i32;
    fn AudioDeviceDestroyIOProcID(device: u32, id: ProcId) -> i32;
    fn AudioDeviceStart(device: u32, id: ProcId) -> i32;
    fn AudioDeviceStop(device: u32, id: ProcId) -> i32;
}

/// A function macOS only has since 14.2: linking to it would keep dictation from starting on an
/// older one.
fn symbol(name: &CStr) -> Option<NonNullFn> {
    let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    (!found.is_null()).then_some(NonNullFn(found))
}

#[derive(Clone, Copy)]
struct NonNullFn(*mut c_void);

impl NonNullFn {
    unsafe fn create(self) -> unsafe extern "C" fn(*const AnyObject, *mut u32) -> i32 {
        unsafe { std::mem::transmute(self.0) }
    }
    unsafe fn destroy(self) -> unsafe extern "C" fn(u32) -> i32 {
        unsafe { std::mem::transmute(self.0) }
    }
}

/// Destroys a process tap on drop unless taken.
struct TapGuard(u32);

impl TapGuard {
    fn take(&mut self) -> u32 {
        std::mem::replace(&mut self.0, 0)
    }
}

impl Drop for TapGuard {
    fn drop(&mut self) {
        if self.0 != 0
            && let Some(destroy) = symbol(c"AudioHardwareDestroyProcessTap")
        {
            unsafe { destroy.destroy()(self.0) };
        }
    }
}

// ---------------------------------------------------------------- lock-free SPSC ring buffer

#[derive(Clone, Copy, Default)]
struct Packet {
    len: usize,
    at: f64,
}

/// Wait-free single-producer (CoreAudio RT IOProc), single-consumer (`whisperer-tap` drain thread)
/// ring buffer for mono `f32` audio packets.
struct Ring {
    samples: Box<[UnsafeCell<f32>]>,
    sample_mask: usize,
    packets: Box<[UnsafeCell<Packet>]>,
    packet_mask: usize,
    /// The producer's own; what it wrote is published with `p_write`.
    s_write: AtomicUsize,
    s_read: AtomicUsize,
    p_write: AtomicUsize,
    p_read: AtomicUsize,
    dropped: AtomicUsize,
}

// SAFETY: Only one producer (CoreAudio's IOProc) writes and only one consumer (the drain thread)
// reads, coordinated via Acquire/Release indices.
unsafe impl Send for Ring {}
unsafe impl Sync for Ring {}

impl Ring {
    fn new() -> Self {
        Self::with_capacity(SAMPLE_CAP, PACKET_CAP)
    }

    fn with_capacity(sample_cap: usize, packet_cap: usize) -> Self {
        assert!(sample_cap.is_power_of_two() && packet_cap.is_power_of_two());
        let samples = (0..sample_cap).map(|_| UnsafeCell::new(0.0)).collect::<Vec<_>>().into_boxed_slice();
        let packets =
            (0..packet_cap).map(|_| UnsafeCell::new(Packet::default())).collect::<Vec<_>>().into_boxed_slice();
        Ring {
            samples,
            sample_mask: sample_cap - 1,
            packets,
            packet_mask: packet_cap - 1,
            s_write: AtomicUsize::new(0),
            s_read: AtomicUsize::new(0),
            p_write: AtomicUsize::new(0),
            p_read: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
        }
    }

    fn take_dropped(&self) -> usize {
        self.dropped.swap(0, Ordering::Relaxed)
    }

    /// Pop one packet if available. Consumer thread only.
    fn pop(&self) -> Option<(Vec<f32>, f64)> {
        let pr = self.p_read.load(Ordering::Relaxed);
        let pw = self.p_write.load(Ordering::Acquire);
        if pr == pw {
            return None;
        }
        let pkt = unsafe { *self.packets[pr & self.packet_mask].get() };
        let sr = self.s_read.load(Ordering::Relaxed);
        let mut out = Vec::with_capacity(pkt.len);
        for i in 0..pkt.len {
            out.push(unsafe { *self.samples[sr.wrapping_add(i) & self.sample_mask].get() });
        }
        self.s_read.store(sr.wrapping_add(pkt.len), Ordering::Release);
        self.p_read.store(pr.wrapping_add(1), Ordering::Release);
        Some((out, pkt.at))
    }

    /// Reserve space and write `frames` mono samples generated by `sample_at(frame)`. Producer only.
    fn push_frames(&self, frames: usize, at: f64, mut sample_at: impl FnMut(usize) -> f32) -> bool {
        if frames == 0 {
            return true;
        }
        let sw = self.s_write.load(Ordering::Relaxed);
        let sr = self.s_read.load(Ordering::Acquire);
        let pw = self.p_write.load(Ordering::Relaxed);
        let pr = self.p_read.load(Ordering::Acquire);
        let free_samples = self.samples.len().saturating_sub(sw.wrapping_sub(sr));
        let free_packets = self.packets.len().saturating_sub(pw.wrapping_sub(pr));
        if frames > free_samples || free_packets == 0 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        for i in 0..frames {
            unsafe { *self.samples[sw.wrapping_add(i) & self.sample_mask].get() = sample_at(i) };
        }
        unsafe { *self.packets[pw & self.packet_mask].get() = Packet { len: frames, at } };
        self.s_write.store(sw.wrapping_add(frames), Ordering::Relaxed);
        self.p_write.store(pw.wrapping_add(1), Ordering::Release);
        true
    }

    /// Downmix only a complete tap packet. A full ring is a counted drop, not a layout failure.
    unsafe fn push_input(
        &self,
        input: *const AudioBufferList,
        layout: InputLayout,
        when: Option<&AudioTimeStamp>,
        now: Option<&AudioTimeStamp>,
        rate: f64,
    ) -> bool {
        let count = unsafe { buffer_count(input) };
        let tap = layout.tap;
        // Every clock input was disabled before start. HAL may omit all those
        // buffers or leave placeholders with null data or zero bytes.
        if count == 0 || (count != tap.buffers && count != layout.clock_buffers + tap.buffers) {
            return false;
        }
        let first = unsafe { (&raw const (*input).mBuffers).cast::<AudioBuffer>() };
        let all = unsafe { std::slice::from_raw_parts(first, count) };
        let (clock, audio) = all.split_at(count - tap.buffers);
        if clock.iter().any(|b| !b.mData.is_null() && b.mDataByteSize != 0) {
            return false;
        }
        let bytes = audio[0].mDataByteSize as usize;
        let channels = tap.channels_per_buffer;
        if bytes == 0
            || !bytes.is_multiple_of(channels * size_of::<f32>())
            || audio.iter().any(|b| {
                b.mData.is_null() || b.mNumberChannels as usize != channels || b.mDataByteSize as usize != bytes
            })
        {
            return false;
        }
        let frames = bytes / (channels * size_of::<f32>());
        let at = resolve_timestamp(when, now, frames, rate);
        if channels == 1 && audio.len() == 1 {
            let data = audio[0].mData.cast::<u8>();
            self.push_frames(frames, at, |i| unsafe { read_finite_f32(data, i) });
        } else {
            let inv = 1.0 / (channels * audio.len()) as f32;
            self.push_frames(frames, at, |i| {
                let mut sum = 0.0;
                for buf in audio {
                    for c in 0..channels {
                        sum += unsafe { read_finite_f32(buf.mData.cast(), i * channels + c) };
                    }
                }
                sum * inv
            });
        }
        true
    }
}

#[inline]
unsafe fn read_finite_f32(base: *const u8, index: usize) -> f32 {
    let v = unsafe { base.add(index * size_of::<f32>()).cast::<f32>().read_unaligned() };
    if v.is_finite() { v } else { 0.0 }
}

fn resolve_timestamp(when: Option<&AudioTimeStamp>, now: Option<&AudioTimeStamp>, frames: usize, rate: f64) -> f64 {
    let in_t = host_time(when);
    let now_t = host_time(now);
    if let Some(t) = in_t
        && now_t.is_none_or(|n| (t - n).abs() <= MAX_TIMESTAMP_SKEW_S)
    {
        return t;
    }
    let end = now_t.unwrap_or_else(host_now);
    let duration = if valid_rate(rate) { frames as f64 / rate } else { 0.0 };
    end - duration
}

// ---------------------------------------------------------------- Tap lifecycle

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TapFormat {
    buffers: usize,
    channels_per_buffer: usize,
}

#[derive(Clone, Copy)]
struct InputLayout {
    clock_buffers: usize,
    tap: TapFormat,
}

struct Context {
    stopped: AtomicBool,
    in_flight: AtomicUsize,
    /// Guarded by the SeqCst Dekker protocol between `on_io` (`in_flight` + `stopped`) and
    /// `Tap::drop` (`stopped` + `in_flight == 0`).
    ring: UnsafeCell<Option<Arc<Ring>>>,
    layout: InputLayout,
    layout_failed: AtomicBool,
    rate: f64,
}

// SAFETY: `ring` is only read while `in_flight > 0` and only cleared by `Tap::drop` after
// `stopped == true && in_flight == 0` under SeqCst ordering.
unsafe impl Sync for Context {}

impl Context {
    fn new(ring: Arc<Ring>, layout: InputLayout, rate: f64) -> Self {
        Self {
            stopped: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            ring: UnsafeCell::new(Some(ring)),
            layout,
            layout_failed: AtomicBool::new(false),
            rate,
        }
    }
}

/// A running tap. Dropping it stops it and flushes captured samples; whatever is left if the
/// process crashes, macOS removes.
pub struct Tap {
    tap: u32,
    device: u32,
    io: ProcId,
    started: bool,
    has_clock_subdevice: bool,
    rate: f64,
    context: Option<Arc<Context>>,
    /// The IOProc's reference, reclaimed only after clean teardown and callback drain.
    context_raw: Option<*const Context>,
    drain_stop: Option<Arc<AtomicBool>>,
    drain: Option<JoinHandle<()>>,
}

// SAFETY: CoreAudio object IDs and IOProcIDs may be stopped/destroyed from the keeper thread.
unsafe impl Send for Tap {}

impl Tap {
    pub fn open(source: Arc<Source>) -> Result<Tap, String> {
        autoreleasepool(|_| Self::open_inner(source))
    }

    fn open_inner(source: Arc<Source>) -> Result<Tap, String> {
        let create = symbol(c"AudioHardwareCreateProcessTap").ok_or("this macOS has no process taps")?;
        let (description, uuid) = describe().ok_or("this macOS has no process taps")?;
        let mut tap_id = 0u32;
        check(unsafe { create.create()(&*description, &mut tap_id) }, "AudioHardwareCreateProcessTap")?;
        let mut tap = TapGuard(tap_id);

        let format = wait_tap_format(tap.0)?;
        let tap_uid = uuid.UUIDString();
        let candidates = devices::clock_outputs();
        let mut last_err = None;
        for clock in &candidates {
            match Self::attach(&mut tap, &tap_uid, Some(clock), format, source.clone()) {
                Ok(opened) => return Ok(opened),
                Err(e) => last_err = Some(e),
            }
        }
        // Final fallback (works on macOS 26 even on a headless Mac with no output devices).
        Self::attach(&mut tap, &tap_uid, None, format, source).map_err(|fallback| attach_error(last_err, fallback))
    }

    fn attach(
        tap: &mut TapGuard,
        tap_uid: &NSString,
        clock: Option<&ClockOutput>,
        format: TapFormat,
        source: Arc<Source>,
    ) -> Result<Tap, String> {
        let composition = aggregate(clock.map(|c| c.uid.as_str()), tap_uid);
        let mut device = 0u32;
        let made =
            unsafe { AudioHardwareCreateAggregateDevice(Retained::as_ptr(&composition).cast::<c_void>(), &mut device) };
        check(made, "AudioHardwareCreateAggregateDevice")?;
        let mut this = Tap {
            tap: 0, // stays in `tap` guard until this aggregate succeeds
            device,
            io: null_mut(),
            started: false,
            has_clock_subdevice: clock.is_some(),
            rate: 0.0,
            context: None,
            context_raw: None,
            drain_stop: None,
            drain: None,
        };

        let clock_inputs =
            clock.map_or(InputCounts::default(), |c| InputCounts { streams: c.in_streams, buffers: c.in_buffers });
        let (rate, inputs) = wait_aggregate_ready(device, this.has_clock_subdevice, clock_inputs, format)?;
        this.rate = rate;

        let ring = Arc::new(Ring::new());
        let layout = InputLayout { clock_buffers: clock_inputs.buffers, tap: format };
        let context = Arc::new(Context::new(ring.clone(), layout, rate));
        let raw = Arc::into_raw(context.clone());
        let mut io = null_mut();
        let made = unsafe { AudioDeviceCreateIOProcID(this.device, on_io, raw as *mut c_void, &mut io) };
        if let Err(e) = check(made, "AudioDeviceCreateIOProcID") {
            drop(unsafe { Arc::from_raw(raw) }); // CoreAudio didn't take it
            return Err(e);
        }
        this.io = io;
        this.context = Some(context);
        this.context_raw = Some(raw);

        configure_stream_usage(device, io, clock_inputs, inputs)?;

        let drain_stop = Arc::new(AtomicBool::new(false));
        let stop_flag = drain_stop.clone();
        let drain = std::thread::Builder::new()
            .name("whisperer-tap".into())
            .spawn(move || drain_ring(ring, source, rate, || stop_flag.load(Ordering::Acquire)))
            .map_err(|e| e.to_string())?;
        this.drain_stop = Some(drain_stop);
        this.drain = Some(drain);

        check(unsafe { AudioDeviceStart(this.device, this.io) }, "AudioDeviceStart")?;
        this.started = true;
        this.tap = tap.take();
        Ok(this)
    }
}

fn attach_error(clock: Option<String>, fallback: String) -> String {
    match clock {
        Some(error) => format!("capture with an output clock failed ({error}), tap-only fallback failed ({fallback})"),
        None => format!("no output device to capture the Mac's audio with ({fallback})"),
    }
}

/// Whether macOS lets us hear other apps. Everything about a tap seems to work without permission,
/// except, as Chromium's `ProbeAudioTapPermissions` relies on, writing its description back
/// (`kAudioTapPropertyDescription`), which returns `kAudioDevicePermissionsError` (`!hog`) when
/// neither Screen Recording nor System Audio Recording is granted.
pub fn probe() -> Result<(), String> {
    autoreleasepool(|_| {
        let create = symbol(c"AudioHardwareCreateProcessTap").ok_or("this macOS has no process taps")?;
        let (description, _uuid) = describe().ok_or("this macOS has no process taps")?;
        let mut tap_id = 0u32;
        check(unsafe { create.create()(&*description, &mut tap_id) }, "AudioHardwareCreateProcessTap")?;
        let _guard = TapGuard(tap_id);
        rewrite_object(tap_id, fourcc(b"tdsc"))
    })
}

fn drain_ring(ring: Arc<Ring>, source: Arc<Source>, rate: f64, stopped: impl Fn() -> bool) {
    loop {
        let mut did_work = false;
        let dropped = ring.take_dropped();
        if dropped > 0 {
            source.note_dropped(dropped);
            did_work = true;
        }
        while let Some((samples, at)) = ring.pop() {
            source.push_at(samples, rate, at);
            did_work = true;
        }
        if stopped() {
            // One final pass so nothing pushed before the stop is left behind.
            let dropped = ring.take_dropped();
            if dropped > 0 {
                source.note_dropped(dropped);
            }
            while let Some((samples, at)) = ring.pop() {
                source.push_at(samples, rate, at);
            }
            break;
        }
        if !did_work {
            std::thread::park_timeout(DRAIN_POLL);
        }
    }
}

fn tap_format(format: &AudioStreamBasicDescription) -> Result<TapFormat, String> {
    if format.mFormatID != kAudioFormatLinearPCM {
        return Err(format!("unsupported tap audio format ({:#x})", format.mFormatID));
    }
    if format.mFormatFlags & kAudioFormatFlagIsFloat == 0 || format.mBitsPerChannel != 32 {
        return Err(format!(
            "unsupported tap sample format ({}-bit, flags {:#x})",
            format.mBitsPerChannel, format.mFormatFlags
        ));
    }
    if format.mFormatFlags & kAudioFormatFlagIsBigEndian != 0 {
        return Err("unsupported big-endian tap sample format".into());
    }
    let channels = format.mChannelsPerFrame as usize;
    if channels == 0 {
        return Err("the tap has no audio channels".into());
    }
    let non_interleaved = format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
    Ok(if non_interleaved {
        TapFormat { buffers: channels, channels_per_buffer: 1 }
    } else {
        TapFormat { buffers: 1, channels_per_buffer: channels }
    })
}

fn wait_tap_format(tap: u32) -> Result<TapFormat, String> {
    let mut last_err = String::new();
    for attempt in 0..READY_ATTEMPTS {
        match property_struct::<AudioStreamBasicDescription>(tap, TAP_FORMAT, SCOPE_GLOBAL) {
            Ok(format) => return tap_format(&format),
            Err(e) => last_err = e,
        }
        if attempt + 1 < READY_ATTEMPTS {
            std::thread::sleep(READY_POLL);
        }
    }
    Err(format!("could not read the tap's audio format ({last_err})"))
}

fn matches_inputs(clock: InputCounts, total: InputCounts, tap: TapFormat) -> bool {
    total.buffers == clock.buffers + tap.buffers
        && total.streams > clock.streams
        && total.streams <= clock.streams + tap.buffers
}

fn wait_aggregate_ready(
    device: u32,
    expect_subdevice: bool,
    clock: InputCounts,
    tap: TapFormat,
) -> Result<(f64, InputCounts), String> {
    for attempt in 0..READY_ATTEMPTS {
        let alive = property_u32(device, IS_ALIVE) == Some(1);
        let rate = property_f64(device, NOMINAL_RATE).filter(|&r| valid_rate(r));
        let has_tap = property_words(device, SUB_TAP_LIST, SCOPE_GLOBAL).is_some_and(|t| !t.is_empty());
        let has_sub = !expect_subdevice
            || property_words(device, ACTIVE_SUB_DEVICES, SCOPE_GLOBAL).is_some_and(|d| !d.is_empty());
        if let Some(rate) = rate
            && alive
            && has_tap
            && has_sub
            && let Some(inputs) = input_counts(device)
            && matches_inputs(clock, inputs, tap)
        {
            return Ok((rate, inputs));
        }
        if attempt + 1 < READY_ATTEMPTS {
            std::thread::sleep(READY_POLL);
        }
    }
    if property_u32(device, IS_ALIVE) != Some(1) {
        return Err("the tap aggregate device did not come alive".into());
    }
    if !property_words(device, SUB_TAP_LIST, SCOPE_GLOBAL).is_some_and(|t| !t.is_empty()) {
        return Err("the process tap did not attach to the aggregate device".into());
    }
    if expect_subdevice && !property_words(device, ACTIVE_SUB_DEVICES, SCOPE_GLOBAL).is_some_and(|d| !d.is_empty()) {
        return Err("the clock device did not attach to the aggregate device".into());
    }
    let inputs = input_counts(device).ok_or("could not read the aggregate device's input configuration")?;
    if !matches_inputs(clock, inputs, tap) {
        return Err("the aggregate device's input streams do not match the clock and tap".into());
    }
    Err("the tap's sample rate is unknown".into())
}

/// Build an 8-byte-aligned `AudioHardwareIOProcStreamUsage` payload (pointer + count + u32 flags).
fn encode_stream_usage(io: ProcId, enabled: &[bool]) -> Result<(Vec<u64>, usize), String> {
    let count = u32::try_from(enabled.len()).map_err(|_| "too many audio streams")?;
    let byte_len = size_of::<ProcId>() + size_of::<u32>() + enabled.len() * size_of::<u32>();
    let mut storage = vec![0u64; byte_len.div_ceil(size_of::<u64>())];
    let bytes = unsafe { std::slice::from_raw_parts_mut(storage.as_mut_ptr().cast::<u8>(), byte_len) };
    bytes[..size_of::<ProcId>()].copy_from_slice(&(io as usize).to_ne_bytes());
    bytes[size_of::<ProcId>()..size_of::<ProcId>() + 4].copy_from_slice(&count.to_ne_bytes());
    for (i, &on) in enabled.iter().enumerate() {
        let off = size_of::<ProcId>() + 4 + i * 4;
        bytes[off..off + 4].copy_from_slice(&u32::from(on).to_ne_bytes());
    }
    Ok((storage, byte_len))
}

fn input_stream_flags(clock: InputCounts, total: InputCounts) -> Vec<bool> {
    (0..total.streams).map(|i| i >= clock.streams).collect()
}

fn configure_stream_usage(device: u32, io: ProcId, clock: InputCounts, total: InputCounts) -> Result<(), String> {
    let set = |scope, flags: &[bool]| {
        let (buf, len) = encode_stream_usage(io, flags)?;
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), len) };
        set_property_bytes(device, IO_PROC_STREAM_USAGE, scope, bytes)
    };
    if let Some(outputs) = property_words(device, STREAMS, SCOPE_OUTPUT)
        && !outputs.is_empty()
    {
        let _ = set(SCOPE_OUTPUT, &vec![false; outputs.len()]); // on_io also zeros output
    }
    if clock.streams > 0 {
        // A short list is ambiguous if clock inputs are live. Try another clock
        // rather than risk interpreting a microphone as the tap.
        set(SCOPE_INPUT, &input_stream_flags(clock, total))
            .map_err(|e| format!("could not disable the clock device's inputs ({e})"))?;
    }
    Ok(())
}

/// A tap on every process, not muting them and private to us, and its UUID.
fn describe() -> Option<(Retained<AnyObject>, Retained<NSUUID>)> {
    let class = AnyClass::get(c"CATapDescription")?;
    let but_nobody = NSArray::<NSNumber>::new();
    unsafe {
        let new: Allocated<AnyObject> = msg_send![class, alloc];
        let d: Option<Retained<AnyObject>> = msg_send![new, initMonoGlobalTapButExcludeProcesses: &*but_nobody];
        let d = d?;
        let () = msg_send![&d, setPrivate: true];
        let name = NSString::from_str("whisperer meeting");
        let () = msg_send![&d, setName: &*name];
        let uuid: Option<Retained<NSUUID>> = msg_send![&d, UUID];
        Some((d, uuid?))
    }
}

/// The aggregate device: the tap on the clock of `clock` (or tap-only if `None`).
fn aggregate(clock: Option<&str>, tap: &NSString) -> Retained<NSDictionary<NSString, AnyObject>> {
    let (yes, no) = (NSNumber::new_i32(1), NSNumber::new_i32(0));
    let input = dictionary(&[("uid", tap), ("drift", &yes)]);
    let name = NSString::from_str("whisperer meeting");
    let uid = NSUUID::new().UUIDString();
    let taps = NSArray::from_slice(&[&*input]);
    if let Some(clock) = clock {
        let clock = NSString::from_str(clock);
        let output = dictionary(&[("uid", &clock)]);
        let subdevices = NSArray::from_slice(&[&*output]);
        dictionary(&[
            ("name", &name),
            ("uid", &uid),
            ("master", &clock),
            ("private", &yes),
            ("stacked", &no),
            ("tapautostart", &no), // start at once, not at the first sound
            ("subdevices", &subdevices),
            ("taps", &taps),
        ])
    } else {
        dictionary(&[
            ("name", &name),
            ("uid", &uid),
            ("private", &yes),
            ("stacked", &no),
            ("tapautostart", &no),
            ("taps", &taps),
        ])
    }
}

fn dictionary(entries: &[(&str, &AnyObject)]) -> Retained<NSDictionary<NSString, AnyObject>> {
    let keys: Vec<_> = entries.iter().map(|(k, _)| NSString::from_str(k)).collect();
    let keys: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
    let values: Vec<&AnyObject> = entries.iter().map(|(_, v)| *v).collect();
    NSDictionary::from_slices(&keys, &values)
}

/// Runs on CoreAudio's own real-time thread, so nothing here locks or allocates. Two exceptions come with
/// `guarded`, which keeps a panic from unwinding into CoreAudio and lets the panic hook tell that it is
/// caught: its thread-local counter needs no destructor, but macOS may allocate a thread's block of
/// thread-locals the first time one is used, and a panic itself allocates.
unsafe extern "C" fn on_io(
    _device: u32,
    now: *const AudioTimeStamp,
    input: *const AudioBufferList,
    when: *const AudioTimeStamp,
    output: *mut AudioBufferList,
    _output_when: *const AudioTimeStamp,
    user: *mut c_void,
) -> i32 {
    let _ = guarded(|| unsafe {
        if user.is_null() {
            return;
        }
        let context = &*(user as *const Context);
        context.in_flight.fetch_add(1, Ordering::SeqCst);
        struct InFlight<'a>(&'a AtomicUsize);
        impl Drop for InFlight<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Release);
            }
        }
        let _guard = InFlight(&context.in_flight);
        if context.stopped.load(Ordering::SeqCst) {
            return;
        }
        // We may be on an output device too, and have nothing to play.
        for buffer in buffers(output) {
            if !(*buffer).mData.is_null() {
                (*buffer).mData.cast::<u8>().write_bytes(0, (*buffer).mDataByteSize as usize);
            }
        }
        if context.layout_failed.load(Ordering::Relaxed) {
            return;
        }
        let Some(ring) = (*context.ring.get()).as_ref() else {
            return;
        };
        if !ring.push_input(input, context.layout, when.as_ref(), now.as_ref(), context.rate) {
            context.layout_failed.store(true, Ordering::Relaxed);
        }
    });
    0
}

unsafe fn buffer_count(list: *const AudioBufferList) -> usize {
    if list.is_null() { 0 } else { unsafe { (*list).mNumberBuffers as usize } }
}

unsafe fn buffers(list: *mut AudioBufferList) -> impl Iterator<Item = *mut AudioBuffer> {
    let n = if list.is_null() { 0 } else { unsafe { (*list).mNumberBuffers as usize } };
    let first = if n == 0 { null_mut() } else { unsafe { (&raw mut (*list).mBuffers).cast::<AudioBuffer>() } };
    (0..n).map(move |i| unsafe { first.add(i) })
}

impl Stream for Tap {
    fn usable(&self) -> bool {
        // At another rate the samples would be taken for the old one.
        self.context.as_ref().is_some_and(|ctx| !ctx.layout_failed.load(Ordering::Relaxed))
            && property_u32(self.device, IS_ALIVE) == Some(1)
            && property_f64(self.device, NOMINAL_RATE) == Some(self.rate)
            && property_words(self.device, SUB_TAP_LIST, SCOPE_GLOBAL).is_some_and(|t| !t.is_empty())
            && (!self.has_clock_subdevice
                || property_words(self.device, ACTIVE_SUB_DEVICES, SCOPE_GLOBAL).is_some_and(|d| !d.is_empty()))
    }
}

/// Keep the ordering and failure paths testable without registering a real IOProc.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Teardown {
    Stop,
    Unregister,
    DestroyAggregate,
    DestroyTap,
}

impl Tap {
    fn teardown(&mut self, timeout: Duration, mut run: impl FnMut(Teardown) -> bool) {
        use Teardown::*;
        if let Some(ctx) = &self.context {
            ctx.stopped.store(true, Ordering::SeqCst);
        }
        let mut clean = true;
        if !self.io.is_null() {
            if self.started {
                clean = run(Stop);
            }
            clean &= run(Unregister);
        }
        if let Some(ctx) = &self.context {
            let deadline = Instant::now() + timeout;
            while ctx.in_flight.load(Ordering::SeqCst) != 0 {
                if Instant::now() >= deadline {
                    // A callback may still be using HAL-owned buffers. Leave the
                    // devices, ring and callback reference alive in that case.
                    return;
                }
                std::thread::yield_now();
            }
            // Even on an unregister error, later callbacks see stopped and cannot
            // use the ring. Keep just the small Context for them.
            unsafe { *ctx.ring.get() = None };
        }
        if self.device != 0 {
            clean &= run(DestroyAggregate);
        }
        if self.tap != 0 {
            clean &= run(DestroyTap);
        }
        // Successful stop and removal revoke HAL's access to the user pointer.
        // On any failure leave its raw Arc alive for possible late calls.
        if clean
            && let Some(ctx) = &self.context
            && ctx.in_flight.load(Ordering::SeqCst) == 0
            && let Some(raw) = self.context_raw.take()
        {
            drop(unsafe { Arc::from_raw(raw) });
        }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        let (device, io, tap) = (self.device, self.io, self.tap);
        self.teardown(DROP_DRAIN_TIMEOUT, |step| unsafe {
            match step {
                Teardown::Stop => AudioDeviceStop(device, io) == 0,
                Teardown::Unregister => AudioDeviceDestroyIOProcID(device, io) == 0,
                Teardown::DestroyAggregate => AudioHardwareDestroyAggregateDevice(device) == 0,
                Teardown::DestroyTap => {
                    symbol(c"AudioHardwareDestroyProcessTap").is_some_and(|destroy| destroy.destroy()(tap) == 0)
                }
            }
        });
        if let Some(done) = &self.drain_stop {
            done.store(true, Ordering::Release);
        }
        if let Some(drain) = self.drain.take() {
            drain.thread().unpark();
            let _ = drain.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::ptr::null;
    use std::sync::mpsc;

    use objc2::DowncastTarget;
    use objc2_core_audio_types::AudioTimeStampFlags;

    use super::*;
    use crate::meeting::capture::{End, host_time};
    use crate::meeting::chunker::Channel;

    fn stamp(host: u64) -> AudioTimeStamp {
        let mut ts: AudioTimeStamp = unsafe { std::mem::zeroed() };
        (ts.mHostTime, ts.mFlags) = (host, AudioTimeStampFlags::HostTimeValid);
        ts
    }

    const MONO: TapFormat = TapFormat { buffers: 1, channels_per_buffer: 1 };
    const STEREO: TapFormat = TapFormat { buffers: 1, channels_per_buffer: 2 };
    const PLANAR: TapFormat = TapFormat { buffers: 2, channels_per_buffer: 1 };

    fn buffer(channels: u32, data: &mut [f32]) -> AudioBuffer {
        AudioBuffer {
            mNumberChannels: channels,
            mDataByteSize: size_of_val(data) as u32,
            mData: data.as_mut_ptr().cast(),
        }
    }

    #[repr(C)]
    struct List<const N: usize>(u32, [AudioBuffer; N]);

    impl<const N: usize> List<N> {
        fn new(buffers: [AudioBuffer; N]) -> Self {
            Self(N as u32, buffers)
        }

        fn ptr(&self) -> *const AudioBufferList {
            std::ptr::from_ref(self).cast()
        }
    }

    fn callback(ctx: &Context, input: *const AudioBufferList) {
        let user = std::ptr::from_ref(ctx).cast_mut().cast();
        assert_eq!(unsafe { on_io(0, null(), input, null(), null_mut(), null(), user) }, 0);
        assert_eq!(ctx.in_flight.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn non_finite_samples_are_zeroed() {
        let ring = Arc::new(Ring::with_capacity(16, 4));
        let layout = InputLayout { clock_buffers: 0, tap: MONO };
        let ctx = Context::new(ring.clone(), layout, 48_000.0);
        let mut data = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.25];
        callback(&ctx, List::new([buffer(1, &mut data)]).ptr());
        assert_eq!(ring.pop().unwrap().0, [0.0, 0.0, 0.0, 0.25]);
    }

    #[test]
    fn duplex_clock_placeholders_can_be_null_empty_or_omitted() {
        let ring = Arc::new(Ring::with_capacity(16, 4));
        let layout = InputLayout { clock_buffers: 2, tap: PLANAR };
        let ctx = Context::new(ring.clone(), layout, 48_000.0);
        let (mut left, mut right) = ([1.0, 0.5, f32::NAN], [0.0, -0.5, 0.5]);
        let (l, r) = (buffer(1, &mut left), buffer(1, &mut right));
        let disabled = AudioBuffer { mNumberChannels: 1, mDataByteSize: 12, mData: null_mut() };
        let empty = buffer(0, &mut []);
        callback(&ctx, List::new([disabled, empty, l, r]).ptr());
        callback(&ctx, List::new([l, r]).ptr());
        assert!(!ctx.layout_failed.load(Ordering::Relaxed));
        for _ in 0..2 {
            assert_eq!(ring.pop().unwrap().0, [0.5, 0.0, 0.25]);
        }
    }

    #[test]
    fn the_callback_takes_the_taps_buffer_with_its_time_and_plays_silence() {
        let mut tapped = [0.5, 0.25, -1.0, 0.0];
        let (mut left, mut right) = ([0.7; 4], [0.7; 2]);
        let input = List::new([buffer(2, &mut tapped)]);
        let mut output = List::new([buffer(1, &mut left), buffer(1, &mut right)]);
        let ring = Arc::new(Ring::with_capacity(32, 8));
        let layout = InputLayout { clock_buffers: 1, tap: STEREO };
        let context = Context::new(ring.clone(), layout, 48_000.0);
        let when = stamp(1 << 40);
        let user = (&raw const context).cast_mut().cast::<c_void>();
        let mut call = |now, user| unsafe { on_io(0, now, input.ptr(), &when, (&raw mut output).cast(), null(), user) };
        assert_eq!(call(null(), user), 0);
        assert_eq!((left, right), ([0.0; 4], [0.0; 2]));
        let (samples, at) = ring.pop().unwrap();
        assert_eq!(samples, [0.375, -0.5], "both channels of the tap buffer");
        assert!((at - host_time(Some(&when)).unwrap()).abs() < 1e-9);

        let far_now = stamp((1 << 40) + (1 << 36));
        assert_eq!(call(&far_now, user), 0);
        let (_, fallback_at) = ring.pop().unwrap();
        assert!((fallback_at - (host_time(Some(&far_now)).unwrap() - 2.0 / 48_000.0)).abs() < 1e-6);

        let mut left = [0.7; 4];
        let mut right = [0.8; 2];
        let mut untouched = List::new([buffer(1, &mut left), buffer(1, &mut right)]);
        let mut late =
            |user| unsafe { on_io(0, null(), input.ptr(), &when, (&raw mut untouched).cast(), null(), user) };
        assert_eq!(late(null_mut()), 0);
        context.stopped.store(true, Ordering::SeqCst);
        assert_eq!(late(user), 0);
        assert_eq!((left, right), ([0.7; 4], [0.8; 2]));
        assert!(ring.pop().is_none());
        assert_eq!(context.in_flight.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn malformed_or_ambiguous_input_latches_failure_without_reading_the_mic() {
        let mut mic = [0.9; 6];
        let mut tapped = [0.5; 4];
        let clock = buffer(1, &mut mic);
        let audio = buffer(2, &mut tapped);
        let disabled = AudioBuffer { mData: null_mut(), ..clock };
        let (mut left, mut right) = ([0.5; 2], [0.5; 2]);
        let interleaved = List::new([audio]);
        let planar = List::new([buffer(1, &mut left), buffer(1, &mut right)]);
        let check = |tap: TapFormat, input| {
            let good = if tap == PLANAR { planar.ptr() } else { interleaved.ptr() };
            let ring = Arc::new(Ring::with_capacity(16, 4));
            let layout = InputLayout { clock_buffers: 1, tap };
            let ctx = Context::new(ring.clone(), layout, 48_000.0);
            callback(&ctx, good);
            assert_eq!(ring.pop().unwrap().0, [0.5; 2], "good until the shape changes");
            callback(&ctx, input);
            assert!(ctx.layout_failed.load(Ordering::Relaxed));
            callback(&ctx, good);
            assert!(ring.pop().is_none(), "no packet even if the shape changes back");
        };
        check(STEREO, null());
        check(STEREO, List::new([clock]).ptr());
        check(STEREO, List::new([clock, audio]).ptr());
        check(STEREO, List::new([disabled, disabled, audio]).ptr());
        check(STEREO, List::new([audio, disabled]).ptr());
        check(PLANAR, List::new([disabled, clock, disabled]).ptr());
        check(PLANAR, List::new([disabled, clock, AudioBuffer { mDataByteSize: 4, ..clock }]).ptr());
        for bad in [
            AudioBuffer { mData: null_mut(), ..audio },
            AudioBuffer { mNumberChannels: 0, ..audio },
            AudioBuffer { mDataByteSize: 0, ..audio },
            AudioBuffer { mDataByteSize: 12, ..audio },
        ] {
            check(STEREO, List::new([disabled, bad]).ptr());
        }
    }

    #[test]
    fn a_packet_is_taken_whole_or_refused_and_a_full_ring_is_not_a_bad_layout() {
        let ring = Ring::with_capacity(4, 4);
        let when = stamp(1 << 40);
        let at = host_time(Some(&when)).unwrap();
        let push = |tap, clock_buffers, input| {
            let layout = InputLayout { clock_buffers, tap };
            unsafe { ring.push_input(input, layout, Some(&when), None, 48_000.0) }
        };
        let (mut mono, mut stereo) = ([0.1, 0.2, 0.3], [1.0, 0.0, -0.5, 0.0]);
        let (mut left, mut right) = ([1.0, 0.0], [0.0, -0.5]);
        let mono = List::new([buffer(1, &mut mono)]);
        let stereo = List::new([buffer(2, &mut stereo)]);
        let (left, right) = (buffer(1, &mut left), buffer(1, &mut right));
        let planar = List::new([left, right]);

        assert!(push(MONO, 0, mono.ptr()));
        assert_eq!(ring.pop(), Some((vec![0.1, 0.2, 0.3], at)));
        assert!(push(STEREO, 0, stereo.ptr()));
        assert_eq!(ring.pop(), Some((vec![0.5, -0.25], at)));
        assert!(push(PLANAR, 0, planar.ptr()));
        assert_eq!(ring.pop(), Some((vec![0.5, -0.25], at)));

        for (tap, clock_buffers, input) in [
            (MONO, 0, null()),
            (MONO, 0, stereo.ptr()),
            (STEREO, 0, mono.ptr()),
            (STEREO, 0, planar.ptr()),
            (PLANAR, 0, stereo.ptr()),
            (PLANAR, 0, List::new([left, AudioBuffer { mDataByteSize: 4, ..right }]).ptr()),
            (MONO, 1, planar.ptr()), // the clock's microphone is live
        ] {
            assert!(!push(tap, clock_buffers, input), "{tap:?} {clock_buffers}");
        }
        assert!(ring.pop().is_none());
        assert_eq!(ring.take_dropped(), 0, "refused, not lost");

        assert!(push(MONO, 0, mono.ptr()));
        assert!(push(MONO, 0, mono.ptr()), "no room, but the layout is right");
        assert_eq!(ring.take_dropped(), 1);
        assert_eq!(ring.pop(), Some((vec![0.1, 0.2, 0.3], at)));
        assert!(ring.pop().is_none());
    }

    #[test]
    fn stream_usage_counts_streams_even_when_both_inputs_are_planar() {
        let clock = InputCounts { streams: 1, buffers: 2 };
        let total = InputCounts { streams: 2, buffers: 4 };
        assert!(matches_inputs(clock, total, PLANAR));
        assert_eq!(input_stream_flags(clock, total), [false, true]);
        let split = InputCounts { streams: 3, buffers: 4 };
        assert!(matches_inputs(clock, split, PLANAR));
        assert_eq!(input_stream_flags(clock, split), [false, true, true]);
        assert!(!matches_inputs(clock, clock, PLANAR));
        assert!(!matches_inputs(clock, total, MONO));
        assert!(!matches_inputs(clock, InputCounts { streams: 1, buffers: 4 }, PLANAR));
    }

    #[test]
    fn a_failed_tap_only_fallback_keeps_the_clock_failure() {
        let message = attach_error(Some("clock unavailable".into()), "no tap-only support".into());
        assert!(message.contains("clock unavailable") && message.contains("no tap-only support"));
        let message = attach_error(None, "tap-only error".into());
        assert!(message.contains("no output device") && message.contains("tap-only error"));
    }

    /// Never let Drop pass the fake handles to HAL, even on a failed assertion.
    fn fake_tap() -> std::mem::ManuallyDrop<Tap> {
        let layout = InputLayout { clock_buffers: 0, tap: MONO };
        let ctx = Arc::new(Context::new(Arc::new(Ring::with_capacity(8, 2)), layout, 48_000.0));
        std::mem::ManuallyDrop::new(Tap {
            tap: 1,
            device: 2,
            io: std::ptr::dangling_mut(),
            started: true,
            has_clock_subdevice: false,
            rate: ctx.rate,
            context_raw: Some(Arc::into_raw(ctx.clone())),
            context: Some(ctx),
            drain_stop: None,
            drain: None,
        })
    }

    #[test]
    fn teardown_drains_after_unregister_before_destroy_and_reclaims_the_callback_reference() {
        use Teardown::*;
        for started in [true, false] {
            let mut tap = fake_tap();
            tap.started = started;
            let ctx = tap.context.as_ref().unwrap().clone();
            let weak = Arc::downgrade(&ctx);
            ctx.in_flight.store(1, Ordering::SeqCst);
            let mut steps = vec![];
            tap.teardown(Duration::ZERO, |step| {
                assert!(ctx.stopped.load(Ordering::SeqCst));
                assert_eq!(Arc::strong_count(&ctx), 3);
                steps.push(step);
                match step {
                    Stop => assert_eq!(ctx.in_flight.load(Ordering::SeqCst), 1),
                    Unregister => assert_eq!(ctx.in_flight.swap(0, Ordering::SeqCst), 1),
                    DestroyAggregate | DestroyTap => {
                        assert_eq!(ctx.in_flight.load(Ordering::SeqCst), 0);
                        assert!(unsafe { (*ctx.ring.get()).is_none() });
                    }
                }
                true
            });
            assert_eq!(steps, [Stop, Unregister, DestroyAggregate, DestroyTap][usize::from(!started)..]);
            assert!(tap.context_raw.is_none());
            drop(tap.context.take());
            drop(ctx);
            assert!(weak.upgrade().is_none());
        }
    }

    #[test]
    fn teardown_waits_for_a_callback_that_is_still_running() {
        use Teardown::*;
        let mut tap = fake_tap();
        let ctx = tap.context.as_ref().unwrap().clone();
        ctx.in_flight.store(1, Ordering::SeqCst);
        let returned = AtomicBool::new(false);
        let (unregistered, may_return) = mpsc::channel();
        let mut steps = vec![];
        std::thread::scope(|scope| {
            let (ctx, returned) = (&ctx, &returned);
            scope.spawn(move || {
                may_return.recv_timeout(Duration::from_secs(20)).unwrap();
                // Long enough for the teardown to get to waiting.
                std::thread::sleep(Duration::from_millis(20));
                assert!(unsafe { (*ctx.ring.get()).is_some() }, "the callback still uses it");
                returned.store(true, Ordering::SeqCst);
                ctx.in_flight.fetch_sub(1, Ordering::Release);
            });
            tap.teardown(Duration::from_secs(20), |step| {
                steps.push(step);
                match step {
                    Stop => {}
                    Unregister => unregistered.send(()).unwrap(),
                    DestroyAggregate | DestroyTap => assert!(returned.load(Ordering::SeqCst), "{step:?} too early"),
                }
                true
            });
        });
        assert_eq!(steps, [Stop, Unregister, DestroyAggregate, DestroyTap]);
        assert!(tap.context_raw.is_none() && unsafe { (*ctx.ring.get()).is_none() });
        drop(tap.context.take());
        assert_eq!(Arc::strong_count(&ctx), 1, "the callback's reference is given back");
    }

    #[test]
    fn teardown_preserves_late_callback_state_on_failure_and_abandons_busy_buffers_on_timeout() {
        use Teardown::*;
        for failure in [Some(Stop), Some(Unregister), Some(DestroyAggregate), Some(DestroyTap), None] {
            let mut tap = fake_tap();
            let ctx = tap.context.as_ref().unwrap().clone();
            let timeout = failure.is_none();
            ctx.in_flight.store(usize::from(timeout), Ordering::SeqCst);
            let mut steps = vec![];
            tap.teardown(Duration::ZERO, |step| {
                steps.push(step);
                Some(step) != failure
            });
            if timeout {
                assert_eq!(steps, [Stop, Unregister]);
                ctx.in_flight.store(0, Ordering::SeqCst);
            } else {
                assert_eq!(steps, [Stop, Unregister, DestroyAggregate, DestroyTap]);
            }
            assert_eq!(unsafe { (*ctx.ring.get()).is_some() }, timeout);
            drop(tap.context.take());
            assert_eq!(Arc::strong_count(&ctx), 2);
            let raw = tap.context_raw.take().unwrap();
            drop(ctx);
            // Simulate a late call with only the leaked reference alive, then clean up.
            let late = unsafe { Arc::from_raw(raw) };
            assert!(late.stopped.load(Ordering::SeqCst));
            callback(&late, null());
            assert!(!late.layout_failed.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn ring_wraps_counts_drops_and_drains_into_source() {
        let ring = Arc::new(Ring::with_capacity(8, 2));
        assert!(ring.push_frames(4, 1.0, |i| i as f32));
        assert!(ring.push_frames(4, 2.0, |i| (i + 4) as f32));
        // Full (both samples and packets): dropped is counted without corrupting queued packets.
        assert!(!ring.push_frames(2, 3.0, |_| 9.0));
        assert_eq!(ring.pop(), Some((vec![0.0, 1.0, 2.0, 3.0], 1.0)));
        // Wraps around the end of the backing array.
        assert!(ring.push_frames(4, 4.0, |i| (i + 8) as f32));

        let (queue, blocks) = mpsc::sync_channel(4);
        let source = Source::new(Channel::System, queue, End::default());
        drain_ring(ring.clone(), source.clone(), 48_000.0, || true);
        assert_eq!((source.dropped(), ring.take_dropped()), (1, 0), "handed over");
        let got: Vec<(Vec<f32>, f64)> = blocks.try_iter().map(|b| (b.samples, b.at)).collect();
        assert_eq!(got, [(vec![4.0, 5.0, 6.0, 7.0], 2.0), (vec![8.0, 9.0, 10.0, 11.0], 4.0)]);
    }

    #[test]
    fn what_arrives_between_the_last_look_and_the_stop_is_still_drained() {
        let ring = Arc::new(Ring::with_capacity(8, 2));
        let (queue, blocks) = mpsc::sync_channel(4);
        let source = Source::new(Channel::System, queue, End::default());
        // Asked right after a pass over the ring, so what is pushed here has missed that pass.
        let looks = Cell::new(0);
        let stopped = || {
            looks.set(looks.get() + 1);
            match looks.get() {
                1 => assert!(ring.push_frames(2, 1.0, |_| 0.1)),
                2 => {} // the next look comes after parking
                _ => {
                    assert_eq!((blocks.try_recv().unwrap().at, source.dropped()), (1.0, 0));
                    assert!(ring.push_frames(4, 2.0, |_| 0.2));
                    assert!(!ring.push_frames(8, 3.0, |_| 0.3), "no room");
                    return true;
                }
            }
            false
        };
        drain_ring(ring.clone(), source.clone(), 48_000.0, stopped);
        assert_eq!(looks.get(), 3);
        let last: Vec<(Vec<f32>, f64)> = blocks.try_iter().map(|b| (b.samples, b.at)).collect();
        assert_eq!(last, [(vec![0.2; 4], 2.0)]);
        assert_eq!((source.dropped(), ring.take_dropped()), (1, 0), "losses are handed over too");
    }

    #[test]
    fn ring_preserves_order_and_data_under_concurrent_spsc_load() {
        let ring = Arc::new(Ring::with_capacity(1024, 64));
        let producer = ring.clone();
        let total_packets = 2_000usize;
        let frames = 37usize;
        let done = Arc::new(AtomicBool::new(false));
        let done_writer = done.clone();
        let writer = std::thread::spawn(move || {
            for p in 0..total_packets {
                while !producer.push_frames(frames, p as f64, |i| (p * frames + i) as f32) {
                    std::thread::yield_now();
                }
            }
            done_writer.store(true, Ordering::Release);
        });
        let mut seen = 0usize;
        loop {
            // Before the look at the ring: what was pushed before `done` is then seen by it.
            let finished = done.load(Ordering::Acquire);
            if let Some((samples, at)) = ring.pop() {
                assert_eq!(at, seen as f64);
                assert_eq!(samples.len(), frames);
                for (i, s) in samples.into_iter().enumerate() {
                    assert_eq!(s, (seen * frames + i) as f32);
                }
                seen += 1;
            } else if finished {
                break;
            } else {
                std::thread::yield_now();
            }
        }
        writer.join().unwrap();
        assert_eq!(seen, total_packets);
    }

    #[test]
    fn tap_format_validation_and_stream_usage_layout() {
        let mut fmt: AudioStreamBasicDescription = unsafe { std::mem::zeroed() };
        fmt.mFormatID = kAudioFormatLinearPCM;
        fmt.mFormatFlags = kAudioFormatFlagIsFloat;
        fmt.mBitsPerChannel = 32;
        fmt.mChannelsPerFrame = 1;
        assert_eq!(tap_format(&fmt), Ok(MONO));

        fmt.mChannelsPerFrame = 2;
        assert_eq!(tap_format(&fmt), Ok(STEREO), "interleaved stereo is one buffer");
        fmt.mFormatFlags |= kAudioFormatFlagIsNonInterleaved;
        assert_eq!(tap_format(&fmt), Ok(PLANAR), "non-interleaved stereo is two buffers");

        fmt.mFormatFlags |= kAudioFormatFlagIsBigEndian;
        assert!(tap_format(&fmt).is_err());
        fmt.mFormatFlags = kAudioFormatFlagIsFloat;
        fmt.mBitsPerChannel = 16;
        assert!(tap_format(&fmt).is_err());
        fmt.mBitsPerChannel = 32;
        fmt.mFormatID = fourcc(b"aac ");
        assert!(tap_format(&fmt).is_err());
        fmt.mFormatID = kAudioFormatLinearPCM;
        fmt.mChannelsPerFrame = 0;
        assert!(tap_format(&fmt).is_err());

        let io = 0x1234_5678usize as ProcId;
        let (buf, len) = encode_stream_usage(io, &[false, true]).unwrap();
        assert_eq!(len, size_of::<ProcId>() + 4 + 8);
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), len) };
        let ptr = usize::from_ne_bytes(bytes[..size_of::<ProcId>()].try_into().unwrap());
        let count = u32::from_ne_bytes(bytes[size_of::<ProcId>()..size_of::<ProcId>() + 4].try_into().unwrap());
        let s0 = u32::from_ne_bytes(bytes[size_of::<ProcId>() + 4..size_of::<ProcId>() + 8].try_into().unwrap());
        let s1 = u32::from_ne_bytes(bytes[size_of::<ProcId>() + 8..size_of::<ProcId>() + 12].try_into().unwrap());
        assert_eq!((ptr, count, s0, s1), (0x1234_5678, 2, 0, 1));
    }

    #[test]
    fn the_tap_is_a_private_mono_one_of_everything_that_stays_audible() {
        let (tap, uuid) = describe().unwrap();
        let again: Retained<NSUUID> = unsafe { msg_send![&tap, UUID] };
        assert_eq!(uuid, again, "the aggregate device finds the tap by it");
        let is = |yes: [bool; 4]| assert_eq!(yes, [true; 4]);
        is(unsafe {
            [
                msg_send![&tap, isPrivate],
                msg_send![&tap, isMono],
                msg_send![&tap, isMixdown],
                msg_send![&tap, isExclusive],
            ]
        });
        let (mute, processes): (isize, Retained<NSArray<NSNumber>>) =
            unsafe { (msg_send![&tap, isMuted], msg_send![&tap, processes]) };
        assert_eq!((mute, processes.len()), (0, 0));
        for function in [c"AudioHardwareCreateProcessTap", c"AudioHardwareDestroyProcessTap"] {
            assert!(symbol(function).is_some(), "{function:?}");
        }
    }

    type Entries = NSDictionary<AnyObject, AnyObject>;

    fn value<T: DowncastTarget>(from: &Entries, key: &str) -> Retained<T> {
        let value = from.objectForKey(&NSString::from_str(key)).unwrap_or_else(|| panic!("no {key}"));
        value.downcast().unwrap_or_else(|other| panic!("{key} is a {}", other.class()))
    }

    fn text(from: &Entries, key: &str) -> String {
        value::<NSString>(from, key).to_string()
    }

    fn number(from: &Entries, key: &str) -> i32 {
        value::<NSNumber>(from, key).as_i32()
    }

    /// The only entry of a list of dictionaries.
    fn only(from: &Entries, key: &str) -> Retained<Entries> {
        let list = value::<NSArray>(from, key);
        assert_eq!(list.len(), 1, "{key}");
        list.objectAtIndex(0).downcast().unwrap()
    }

    #[test]
    fn the_aggregate_device_is_private_and_runs_on_the_clock_device() {
        let compose = |clock| -> Retained<Entries> {
            aggregate(clock, &NSString::from_str("Tap")).downcast::<NSDictionary>().unwrap()
        };
        let (clocked, tap_only) = (compose(Some("Speakers")), compose(None));
        for all in [&clocked, &tap_only] {
            assert_eq!(text(all, "name"), "whisperer meeting");
            assert_eq!(text(all, "uid").len(), 36, "a UUID");
            assert_eq!((number(all, "private"), number(all, "stacked"), number(all, "tapautostart")), (1, 0, 0));
            let tap = only(all, "taps");
            assert_eq!((text(&tap, "uid"), number(&tap, "drift")), ("Tap".into(), 1));
        }
        assert_ne!(text(&clocked, "uid"), text(&tap_only, "uid"), "each device has its own");

        assert_eq!(text(&clocked, "master"), "Speakers");
        assert_eq!(text(&only(&clocked, "subdevices"), "uid"), "Speakers");
        for key in ["master", "subdevices"] {
            assert!(tap_only.objectForKey(&NSString::from_str(key)).is_none(), "{key} without a clock");
        }
    }
}
