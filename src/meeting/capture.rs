//! ScreenCaptureKit capture of system audio and the microphone (macOS 15+).
//!
//! One `SCStream` delivers both channels, on a serial dispatch queue of ours. The content filter
//! has to cover a whole display: one without a display gets video and the mic, while system audio
//! silently doesn't arrive.

use std::ffi::{c_char, c_void};
use std::ptr::{NonNull, null};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, ClassType, DefinedClass, define_class, msg_send, sel};
use objc2_core_foundation::{CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{CGDisplayBounds, CGMainDisplayID};
use objc2_core_media::{CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNumber, NSOperatingSystemVersion, NSProcessInfo, NSString, NSValue,
};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput,
    SCStreamOutputType,
};

use super::chunker::Channel;
use crate::devices::fourcc;
use crate::util::{guarded, lock};

pub const SAMPLE_RATE: u32 = 16_000;
/// macOS's capture daemon gives audio that doesn't start 15 s and refuses to stop a stream until
/// then. Whoever quits earlier leaves it capturing the screen until the daemon is restarted.
const START_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Mono 16 kHz samples in [-1, 1] of one channel, and the PTS in seconds.
pub type OnBuffer = Box<dyn FnMut(Channel, &[f32], f64) + Send>;

/// How a running capture is doing.
#[derive(Clone, Debug, Default)]
pub struct Health {
    /// The stream died (display unplugged, permission revoked…).
    pub error: Option<String>,
    /// When the latest audio buffer arrived.
    pub last_buffer: Option<Instant>,
    /// Buffers lost to a bug, and what the latest one said.
    pub callback_errors: usize,
    pub callback_error: String,
}

pub trait Capture {
    fn start(&mut self) -> Result<(), String>;
    fn stop(&mut self);
    fn health(&self) -> Health;
}

pub fn available() -> bool {
    let version = NSOperatingSystemVersion { majorVersion: 15, minorVersion: 0, patchVersion: 0 };
    NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(version)
}

// ---------------------------------------------------------------- samples

#[derive(Clone, Copy, Debug)]
struct Format {
    is_lpcm: bool,
    is_float: bool,
    is_big_endian: bool,
    bits_per_channel: u32,
    channels: usize,
    interleaved: bool,
    rate: f64,
}

/// Convert a CoreMedia `CMTime` to seconds; `None` if invalid, non-finite, or timescale <= 0.
fn pts_seconds(value: i64, timescale: i32, flags: u32) -> Option<f64> {
    const VALID: u32 = 1 << 0; // kCMTimeFlags_Valid
    const NON_FINITE: u32 = (1 << 2) | (1 << 3) | (1 << 4); // PositiveInfinity | NegativeInfinity | Indefinite
    if flags & VALID == 0 || flags & NON_FINITE != 0 || timescale <= 0 {
        return None;
    }
    let pts = value as f64 / f64::from(timescale);
    pts.is_finite().then_some(pts)
}

/// Whether `to_mono` can decode `f`.
fn format_supported(f: Format) -> bool {
    f.is_lpcm
        && !f.is_big_endian
        && f.channels > 0
        && matches!((f.is_float, f.bits_per_channel), (true, 32) | (false, 16 | 32))
}

/// Whether `Resampler` can process audio at `rate` Hz.
fn rate_supported(rate: f64) -> bool {
    rate.is_finite() && rate > 0.0 && rate / f64::from(SAMPLE_RATE) >= 1e-4
}

/// One buffer's bytes (little-endian LPCM float32, int16 or int32) as mono in [-1, 1].
fn to_mono(raw: &[u8], f: Format) -> Vec<f32> {
    if !format_supported(f) {
        return Vec::new();
    }
    let data: Vec<f32> = match (f.is_float, f.bits_per_channel) {
        (true, 32) => raw.as_chunks().0.iter().map(|b| f32::from_le_bytes(*b)).collect(),
        (false, 16) => raw.as_chunks().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0).collect(),
        (false, 32) => {
            raw.as_chunks().0.iter().map(|b| (f64::from(i32::from_le_bytes(*b)) / 2_147_483_648.0) as f32).collect()
        }
        _ => return Vec::new(),
    };
    let n = f.channels;
    if n == 1 {
        return data;
    }
    let mean = |samples: &mut dyn Iterator<Item = f32>| samples.sum::<f32>() / n as f32;
    if f.interleaved {
        data.chunks_exact(n).map(|frame| mean(&mut frame.iter().copied())).collect()
    } else {
        let len = data.len() / n; // one block per channel
        (0..len).map(|i| mean(&mut (0..n).map(|c| data[c * len + i]))).collect()
    }
}

/// Brings one channel's buffers to 16 kHz, keeping state across buffers.
///
/// ScreenCaptureKit ignores the sample rate asked for on some streams and delivers 48 kHz. For a
/// whole ratio the leftover input samples are carried into the next buffer; for others (44.1 kHz)
/// also the fractional position of the next output sample, so the timeline doesn't drift.
#[derive(Default)]
struct Resampler {
    rate: Option<f64>,
    carry: Vec<f32>,
    /// Position of the next output sample, in input samples from the start of `carry`.
    phase: f64,
}

impl Resampler {
    fn process(&mut self, samples: Vec<f32>, rate: f64) -> Vec<f32> {
        if !rate_supported(rate) {
            return Vec::new();
        }
        let target = f64::from(SAMPLE_RATE);
        let ratio = rate / target;
        if self.rate.is_some_and(|r| (rate - r).abs() >= 1.0) {
            // What was carried over was measured at the old rate.
            self.carry.clear();
            self.phase = 0.0;
        }
        self.rate = Some(rate);
        if (rate - target).abs() < 1.0 {
            return samples;
        }
        let mut input = std::mem::take(&mut self.carry);
        input.extend(samples);
        if input.is_empty() {
            return input;
        }
        if (ratio - ratio.round()).abs() < 1e-6 && ratio > 1.0 {
            // e.g. 48k: average whole groups
            let (groups, rest) = input.split_at(input.len() - input.len() % ratio.round() as usize);
            self.carry = rest.to_vec();
            let k = ratio.round() as usize;
            return groups.chunks_exact(k).map(|g| g.iter().sum::<f32>() / k as f32).collect();
        }
        // e.g. 44.1k: linear interpolation, as far as the buffer reaches
        let last = (input.len() - 1) as f64;
        let n = if last >= self.phase { ((last - self.phase) / ratio) as usize + 1 } else { 0 };
        let at = |x: f64| {
            let i = x as usize;
            let next = *input.get(i + 1).unwrap_or(&input[i]);
            (f64::from(input[i]) + (x - i as f64) * f64::from(next - input[i])) as f32
        };
        let out = (0..n).map(|j| at(self.phase + j as f64 * ratio)).collect();
        let next = self.phase + n as f64 * ratio;
        let consumed = (next as usize).min(input.len());
        self.carry = input.split_off(consumed);
        self.phase = next - consumed as f64;
        out
    }
}

fn describe(buffer: &CMSampleBuffer) -> Format {
    let asbd = unsafe { buffer.format_description() }
        .and_then(|d| unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&d).as_ref() }.copied());
    match asbd {
        None => Format {
            is_lpcm: true,
            is_float: true,
            is_big_endian: false,
            bits_per_channel: 32,
            channels: 1,
            interleaved: true,
            rate: f64::from(SAMPLE_RATE),
        },
        Some(d) => Format {
            is_lpcm: d.mFormatID == fourcc(b"lpcm"),
            is_float: d.mFormatFlags & 0x1 != 0,
            is_big_endian: d.mFormatFlags & 0x2 != 0,
            bits_per_channel: d.mBitsPerChannel,
            channels: d.mChannelsPerFrame as usize,
            interleaved: d.mFormatFlags & 0x20 == 0,
            rate: d.mSampleRate,
        },
    }
}

/// Copy the sample data out; the buffer is only valid during the callback.
fn bytes_of(buffer: &CMSampleBuffer) -> Option<Vec<u8>> {
    let block = unsafe { buffer.data_buffer() }?;
    let mut data = vec![0u8; unsafe { block.data_length() }];
    let into = NonNull::new(data.as_mut_ptr().cast::<c_void>())?;
    (!data.is_empty() && unsafe { block.copy_data_bytes(0, data.len(), into) } == 0).then_some(data)
}

// ---------------------------------------------------------------- the stream

struct Shared {
    health: Mutex<Health>,
    sink: Mutex<Sink>,
}

struct Sink {
    on_buffer: OnBuffer,
    // One each: the two channels may differ in rate.
    mic: Resampler,
    system: Resampler,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "WhispererCaptureOutput"]
    #[ivars = Arc<Shared>]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _stream: &SCStream, buffer: &CMSampleBuffer, kind: SCStreamOutputType) {
            let channel = match kind {
                SCStreamOutputType::Audio => Channel::System,
                SCStreamOutputType::Microphone => Channel::Mic,
                _ => return,
            };
            // Never let a panic unwind into ScreenCaptureKit.
            let shared = self.ivars();
            if let Err(e) = guarded(|| shared.receive(channel, buffer)) {
                let mut health = lock(&shared.health);
                health.callback_errors += 1;
                health.callback_error = e;
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            let _ = guarded(|| {
                autoreleasepool(|_| {
                    lock(&self.ivars().health).error = Some(describe_error(error));
                });
            });
        }
    }
);

impl Shared {
    fn record_drop(&self, reason: impl Into<String>) {
        let mut health = lock(&self.health);
        health.callback_errors += 1;
        health.callback_error = reason.into();
    }

    fn receive(&self, channel: Channel, buffer: &CMSampleBuffer) {
        let Some(raw) = bytes_of(buffer) else { return };
        let format = describe(buffer);
        let time = unsafe { buffer.presentation_time_stamp() };
        self.deliver(channel, &raw, format, pts_seconds(time.value, time.timescale, time.flags.0));
    }

    fn deliver(&self, channel: Channel, raw: &[u8], format: Format, pts: Option<f64>) {
        let Some(pts) = pts else {
            self.record_drop("audio buffer had an invalid timestamp");
            return;
        };
        if !format_supported(format) {
            self.record_drop(format!(
                "unsupported audio format (lpcm={}, float={}, be={}, {} bits, {} ch)",
                format.is_lpcm, format.is_float, format.is_big_endian, format.bits_per_channel, format.channels
            ));
            return;
        }
        if !rate_supported(format.rate) {
            self.record_drop(format!("invalid audio sample rate ({})", format.rate));
            return;
        }
        lock(&self.health).last_buffer = Some(Instant::now());
        let sink = &mut *lock(&self.sink);
        let resampler = if channel == Channel::Mic { &mut sink.mic } else { &mut sink.system };
        let samples = resampler.process(to_mono(raw, format), format.rate);
        if !samples.is_empty() {
            (sink.on_buffer)(channel, &samples, pts);
        }
    }
}

fn describe_error(error: &NSError) -> String {
    error.localizedDescription().to_string()
}

/// An object handed over by a completion handler on another thread.
struct Handover<T>(T);
unsafe impl<T> Send for Handover<T> {}

pub struct SckCapture {
    shared: Arc<Shared>,
    mic_uid: Option<String>,
    queue: DispatchRetained<DispatchQueue>,
    running: Option<(Retained<SCStream>, Retained<Output>)>,
}

impl SckCapture {
    /// `mic_uid`: the CoreAudio UID of the input device, None for the system default. `on_buffer`
    /// is never called for two buffers at once.
    pub fn new(on_buffer: OnBuffer, mic_uid: Option<String>) -> Self {
        let sink = Mutex::new(Sink { on_buffer, mic: Resampler::default(), system: Resampler::default() });
        SckCapture {
            shared: Arc::new(Shared { health: Mutex::default(), sink }),
            mic_uid,
            queue: DispatchQueue::new("whisperer.capture", None),
            running: None,
        }
    }

    fn open(&self) -> Result<(Retained<SCStream>, Retained<Output>), String> {
        if !available() {
            return Err("meetings need macOS 15 or newer".into());
        }
        if !audio_powered(system_capabilities()) {
            return Err("the Mac is asleep apart from background work, so its audio is off; wake it first".into());
        }
        let display = main_display()?;
        let output: Retained<Output> =
            unsafe { msg_send![super(Output::alloc().set_ivars(self.shared.clone())), init] };
        let stream = unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                SCContentFilter::alloc(),
                &display,
                &NSArray::new(),
                &NSArray::new(),
            );
            let config = SCStreamConfiguration::new();
            config.setCapturesAudio(true);
            config.setCaptureMicrophone(true);
            if let Some(uid) = &self.mic_uid {
                config.setMicrophoneCaptureDeviceID(Some(&NSString::from_str(uid)));
            }
            config.setSampleRate(SAMPLE_RATE as isize);
            config.setChannelCount(1);
            config.setExcludesCurrentProcessAudio(false);
            config.setWidth(320); // video is unused; keep it tiny
            config.setHeight(240);
            let delegate = ProtocolObject::from_ref(&*output);
            SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &config, Some(delegate))
        };
        for kind in [SCStreamOutputType::Audio, SCStreamOutputType::Microphone] {
            let to = ProtocolObject::from_ref(&*output);
            unsafe { stream.addStreamOutput_type_sampleHandlerQueue_error(to, kind, Some(&self.queue)) }
                .map_err(|e| describe_error(&e))?;
        }
        let (done, started) = mpsc::channel();
        let handler = RcBlock::new(move |error: *mut NSError| {
            let _ = done.send(unsafe { error.as_ref() }.map(describe_error));
        });
        unsafe { stream.startCaptureWithCompletionHandler(Some(&handler)) };
        let error = match started.recv_timeout(START_TIMEOUT) {
            Ok(None) => return Ok((stream, output)),
            Ok(Some(error)) => error,
            Err(_) => "timed out starting capture".into(),
        };
        // The screen half may be running although the audio failed.
        stop_and_wait(&stream);
        Err(error)
    }
}

fn stop_and_wait(stream: &SCStream) {
    let (done, stopped) = mpsc::channel();
    let handler = RcBlock::new(move |_: *mut NSError| {
        let _ = done.send(());
    });
    unsafe { stream.stopCaptureWithCompletionHandler(Some(&handler)) };
    let _ = stopped.recv_timeout(STOP_TIMEOUT);
}

/// Whether audio hardware has power. In a "dark wake" (Power Nap, maintenance) it hasn't: a capture
/// can't start then, and trying can leave the screen being recorded. A locked screen or a sleeping
/// display is fine.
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

impl Drop for SckCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Capture for SckCapture {
    fn start(&mut self) -> Result<(), String> {
        if self.running.is_some() {
            self.stop();
        }
        self.running = Some(autoreleasepool(|_| self.open())?);
        Ok(())
    }

    fn stop(&mut self) {
        let Some((stream, _output)) = self.running.take() else { return };
        stop_and_wait(&stream);
        self.queue.exec_sync(|| {}); // buffers already queued are delivered before we return
    }

    fn health(&self) -> Health {
        lock(&self.shared.health).clone()
    }
}

fn main_display() -> Result<Retained<SCDisplay>, String> {
    let main = CGMainDisplayID();
    match listed_display(main) {
        Ok(Some(display)) => Ok(display),
        Ok(None) => sleeping_display(main).ok_or_else(|| "no display to capture audio from".into()),
        // Starting the capture says what is wrong, if it still is.
        Err(e) => sleeping_display(main).ok_or(e),
    }
}

fn listed_display(main: u32) -> Result<Option<Retained<SCDisplay>>, String> {
    let (done, found) = mpsc::channel();
    let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let result = match unsafe { (Retained::retain(content), error.as_ref()) } {
            (Some(content), _) => Ok(Handover(content)),
            (None, error) => Err(error.map_or("macOS did not say what can be captured".into(), describe_error)),
        };
        let _ = done.send(result);
    });
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, true, &handler,
        )
    };
    let Handover(content) = found.recv_timeout(START_TIMEOUT).map_err(|_| "timed out looking for a display")??;
    let displays = unsafe { content.displays() };
    Ok(displays.iter().find(|d| unsafe { d.displayID() } == main).or_else(|| displays.firstObject()))
}

/// The main display while it is asleep: macOS doesn't list it then, but its audio can be captured
/// all the same. There is no public way to name it, hence the private initializer.
fn sleeping_display(id: u32) -> Option<Retained<SCDisplay>> {
    if id == 0 {
        return None;
    }
    let bounds = CGDisplayBounds(id);
    let keys = ["SCDisplayID", "SCDisplayWidth", "SCDisplayHeight", "_frame"].map(NSString::from_str);
    let number = |n: u32| Retained::into_super(Retained::into_super(NSNumber::new_u32(n)));
    let frame = Retained::into_super(NSValue::new(bounds));
    let values = [number(id), number(bounds.size.width as u32), number(bounds.size.height as u32), frame];
    let description = NSDictionary::from_retained_objects(&keys.each_ref().map(|k| &**k), &values);
    let class = SCDisplay::class();
    class.instance_method(sel!(initWithDict:))?;
    unsafe { msg_send![SCDisplay::alloc(), initWithDict: &*description] }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes<const N: usize, T>(samples: &[T], to: impl Fn(&T) -> [u8; N]) -> Vec<u8> {
        samples.iter().flat_map(to).collect()
    }
    fn close(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-5)
    }

    #[test]
    fn every_sample_layout_becomes_mono() {
        let format = |is_float, bits_per_channel, channels, interleaved| Format {
            is_lpcm: true,
            is_float,
            is_big_endian: false,
            bits_per_channel,
            channels,
            interleaved,
            rate: 16000.0,
        };
        let ints = bytes(&[16384i16, -32768], |s| s.to_le_bytes());
        assert_eq!(to_mono(&ints, format(false, 16, 1, true)), [0.5, -1.0]);
        let ints32 = bytes(&[1_073_741_824i32, i32::MIN, 0, 1_073_741_824], |s| s.to_le_bytes());
        assert_eq!(to_mono(&ints32[..8], format(false, 32, 1, true)), [0.5, -1.0]);
        assert_eq!(to_mono(&ints32, format(false, 32, 2, true)), [-0.25, 0.25]);
        assert_eq!(to_mono(&ints32, format(false, 32, 2, false)), [0.25, -0.25]);
        let floats = bytes(&[0.0f32, 1.0, 0.5, -0.5, 0.25], |s| s.to_le_bytes());
        assert_eq!(to_mono(&floats[..16], format(true, 32, 2, true)), [0.5, 0.0]);
        assert_eq!(to_mono(&floats[..16], format(true, 32, 2, false)), [0.25, 0.25]);
        assert_eq!(to_mono(&floats, format(true, 32, 2, true)).len(), 2, "an incomplete frame is dropped");
        assert_eq!(to_mono(&floats[..7], format(true, 32, 1, true)), [0.0], "so is an incomplete sample");
    }

    #[test]
    fn unsupported_formats_produce_no_samples() {
        let valid = Format {
            is_lpcm: true,
            is_float: true,
            is_big_endian: false,
            bits_per_channel: 32,
            channels: 1,
            interleaved: true,
            rate: 16000.0,
        };
        let raw = bytes(&[0.5f32, -0.5], |s| s.to_le_bytes());
        assert!(to_mono(&raw, Format { is_lpcm: false, ..valid }).is_empty());
        assert!(to_mono(&raw, Format { is_big_endian: true, ..valid }).is_empty());
        assert!(to_mono(&raw, Format { channels: 0, ..valid }).is_empty());
        assert!(to_mono(&raw, Format { is_float: true, bits_per_channel: 64, ..valid }).is_empty());
        assert!(to_mono(&raw, Format { is_float: false, bits_per_channel: 24, ..valid }).is_empty());
        assert!(to_mono(&raw, Format { is_float: false, bits_per_channel: 8, ..valid }).is_empty());
    }

    #[test]
    fn pts_seconds_rejects_invalid_and_non_finite_timestamps() {
        const VALID: u32 = 1 << 0;
        const POS_INF: u32 = 1 << 2;
        const NEG_INF: u32 = 1 << 3;
        const INDEFINITE: u32 = 1 << 4;
        assert_eq!(pts_seconds(48_000, 16_000, VALID), Some(3.0));
        assert_eq!(pts_seconds(0, 48_000, VALID), Some(0.0));
        assert_eq!(pts_seconds(-16_000, 16_000, VALID), Some(-1.0));
        assert_eq!(pts_seconds(100, 1000, 0), None, "missing Valid flag");
        assert_eq!(pts_seconds(100, 1000, VALID | INDEFINITE), None);
        assert_eq!(pts_seconds(100, 1000, VALID | POS_INF), None);
        assert_eq!(pts_seconds(100, 1000, VALID | NEG_INF), None);
        assert_eq!(pts_seconds(100, 0, VALID), None, "zero timescale");
        assert_eq!(pts_seconds(100, -1000, VALID), None, "negative timescale");
    }

    #[test]
    fn resampler_ignores_invalid_or_tiny_rates_without_corrupting_state() {
        let mut r = Resampler::default();
        // Prime carry at 48 kHz (2 of 3 samples for a group)
        assert!(r.process(vec![0.3, 0.6], 48_000.0).is_empty());
        for bad in [0.0, -1.0, -48_000.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e-9, 1.0] {
            assert!(r.process(vec![1.0, 2.0, 3.0], bad).is_empty(), "bad rate {bad}");
        }
        // State from the earlier 48 kHz call must still be intact.
        let out = r.process(vec![0.9], 48_000.0);
        assert!(close(&out, &[0.6]), "carry corrupted: {out:?}");
    }

    #[test]
    fn sleeping_display_rejects_zero_id() {
        assert!(sleeping_display(0).is_none());
    }

    #[test]
    fn unusable_buffers_are_counted_in_health_without_updating_last_buffer() {
        let seen = Arc::new(Mutex::new(Vec::<(Channel, usize, f64)>::new()));
        let sink = seen.clone();
        let shared = Shared {
            sink: Mutex::new(Sink {
                on_buffer: Box::new(move |ch, samples, pts| lock(&sink).push((ch, samples.len(), pts))),
                mic: Resampler::default(),
                system: Resampler::default(),
            }),
            health: Mutex::new(Health::default()),
        };
        let valid = Format {
            is_lpcm: true,
            is_float: true,
            is_big_endian: false,
            bits_per_channel: 32,
            channels: 1,
            interleaved: true,
            rate: 16_000.0,
        };
        let raw = bytes(&[0.5f32, -0.5], |s| s.to_le_bytes());

        shared.deliver(Channel::Mic, &raw, valid, None);
        shared.deliver(Channel::System, &raw, Format { is_big_endian: true, ..valid }, Some(1.0));
        shared.deliver(Channel::System, &raw, Format { rate: 0.0, ..valid }, Some(2.0));
        {
            let h = lock(&shared.health);
            assert_eq!(h.callback_errors, 3);
            assert!(h.last_buffer.is_none());
            assert!(h.callback_error.contains("sample rate"), "{}", h.callback_error);
        }
        assert!(lock(&seen).is_empty());

        shared.deliver(Channel::Mic, &raw, valid, Some(3.0));
        assert!(lock(&shared.health).last_buffer.is_some());
        assert_eq!(*lock(&seen), [(Channel::Mic, 2, 3.0)]);
    }

    #[test]
    fn resampling_is_the_same_however_the_audio_is_cut_into_buffers() {
        let input: Vec<f32> = (0..4410).map(|i| (i as f32 * 0.05).sin()).collect();
        for (rate, expected) in [(48_000.0, 1470), (44_100.0, 1600), (16_000.0, 4410), (8_000.0, 8819)] {
            let whole = Resampler::default().process(input.clone(), rate);
            assert!(whole.len().abs_diff(expected) <= 1, "{rate}: {}", whole.len());
            let mut r = Resampler::default();
            let mut pieces = vec![];
            for (i, piece) in input.chunks(317).enumerate() {
                pieces.extend(r.process(piece.to_vec(), rate));
                if i == 3 {
                    pieces.extend(r.process(vec![], rate));
                }
            }
            assert!(close(&pieces, &whole), "{rate}: {} vs {}", pieces.len(), whole.len());
        }
    }

    #[test]
    fn capture_needs_audio_hardware_that_has_power() {
        assert!(audio_powered(Some(0b1111)), "awake");
        assert!(!audio_powered(Some(0b1001)), "dark wake: processor and network only");
        assert!(audio_powered(None), "unknown: let the capture itself find out");
    }

    #[test]
    fn a_new_rate_starts_over() {
        let mut r = Resampler::default();
        assert!(r.process(vec![9.0, 9.0], 48_000.0).is_empty());
        assert_eq!(r.process(vec![1.0, 1.0], 32_000.0), [1.0]);
    }
}
