//! Audio input device listing, selection and resolution via macOS CoreAudio HAL.
//!
//! Devices are remembered by name, not CoreAudio device id: ids can change across reboots or
//! hot-plugs. HAL queries are always live, so there is no cache to reset.

use std::ffi::c_void;
use std::io::{self, BufRead, Write};
use std::ptr::{NonNull, null};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use objc2_core_foundation::{CFRetained, CFString, CFType};

use crate::recorder::check;
use crate::util::lock;

/// kAudioObjectSystemObject, the root HAL object for system-wide queries.
pub const SYSTEM_OBJECT: u32 = 1;

/// A 4-char CoreAudio code; trailing spaces count.
pub const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

/// Selectors and scopes from AudioHardwareBase.h / AudioHardware.h.
pub(crate) const SCOPE_GLOBAL: u32 = fourcc(b"glob");
pub(crate) const SCOPE_INPUT: u32 = fourcc(b"inpt");
pub(crate) const SCOPE_OUTPUT: u32 = fourcc(b"outp");
const PROP_DEVICES: u32 = fourcc(b"dev#");
const PROP_DEFAULT_IN: u32 = fourcc(b"dIn ");
const PROP_RUN_LOOP: u32 = fourcc(b"rnlp"); // a CFRunLoopRef; NULL = HAL's own thread
const PROP_NAME: u32 = fourcc(b"lnam");
const PROP_UID: u32 = fourcc(b"uid ");
pub(crate) const STREAMS: u32 = fourcc(b"stm#");
const PROP_STREAM_CONFIG: u32 = fourcc(b"slay");
const PROP_IS_ALIVE: u32 = fourcc(b"livn");

#[repr(C)]
#[derive(Clone, Copy)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32, // 0 = the whole device
}

type ListenerProc = unsafe extern "C" fn(u32, u32, *const Address, *mut c_void) -> i32;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        obj: u32,
        addr: *const Address,
        qsize: u32,
        q: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        obj: u32,
        addr: *const Address,
        qsize: u32,
        q: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        obj: u32,
        addr: *const Address,
        qsize: u32,
        q: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
    fn AudioObjectAddPropertyListener(obj: u32, addr: *const Address, f: ListenerProc, ctx: *mut c_void) -> i32;
    fn AudioObjectRemovePropertyListener(obj: u32, addr: *const Address, f: ListenerProc, ctx: *mut c_void) -> i32;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputDevice {
    /// CoreAudio AudioDeviceID
    pub id: u32,
    pub name: String,
    pub channels: u32,
    pub is_default: bool,
    /// CoreAudio persistent device UID
    pub uid: String,
}

// ---------------------------------------------------------------- HAL properties

/// A property as u32 words, however many there are.
pub(crate) fn property_words(obj: u32, selector: u32, scope: u32) -> Option<Vec<u32>> {
    let addr = Address { selector, scope, element: 0 };
    let mut size = 0u32;
    if unsafe { AudioObjectGetPropertyDataSize(obj, &addr, 0, null(), &mut size) } != 0 {
        return None;
    }
    // u64 storage keeps the pointers inside an AudioBufferList aligned.
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    if unsafe { AudioObjectGetPropertyData(obj, &addr, 0, null(), &mut size, buf.as_mut_ptr().cast()) } != 0 {
        return None;
    }
    // By the returned size: a device may have disappeared between the two calls.
    let words = buf.iter().flat_map(|w| [*w as u32, (*w >> 32) as u32]);
    Some(words.take(size as usize / 4).collect())
}

/// Read a fixed-size POD property; returns Err on CoreAudio failure or short read.
pub(crate) fn property_struct<T: Copy>(obj: u32, selector: u32, scope: u32) -> Result<T, String> {
    let addr = Address { selector, scope, element: 0 };
    let expected = size_of::<T>() as u32;
    let mut size = expected;
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let status = unsafe { AudioObjectGetPropertyData(obj, &addr, 0, null(), &mut size, value.as_mut_ptr().cast()) };
    check(status, "AudioObjectGetPropertyData")?;
    if size != expected {
        return Err(format!("AudioObjectGetPropertyData returned {size} bytes, expected {expected}"));
    }
    Ok(unsafe { value.assume_init() })
}

/// Write raw property bytes to an audio object.
pub(crate) fn set_property_bytes(obj: u32, selector: u32, scope: u32, data: &[u8]) -> Result<(), String> {
    let addr = Address { selector, scope, element: 0 };
    let size = u32::try_from(data.len()).map_err(|_| "too much property data")?;
    let status = unsafe { AudioObjectSetPropertyData(obj, &addr, 0, null(), size, data.as_ptr().cast()) };
    check(status, "AudioObjectSetPropertyData")
}

/// A UInt32 property in the global scope; None on error.
pub fn property_u32(obj: u32, selector: u32) -> Option<u32> {
    property_words(obj, selector, SCOPE_GLOBAL)?.first().copied()
}

/// A Float64 property in the global scope; None on error.
pub fn property_f64(obj: u32, selector: u32) -> Option<f64> {
    f64_from_words(&property_words(obj, selector, SCOPE_GLOBAL)?)
}

/// As `property_words` splits it: the low half first.
fn f64_from_words(words: &[u32]) -> Option<f64> {
    match *words {
        [low, high] => Some(f64::from_bits(u64::from(high) << 32 | u64::from(low))),
        _ => None,
    }
}

fn property_string(obj: u32, selector: u32) -> Option<String> {
    let addr = Address { selector, scope: SCOPE_GLOBAL, element: 0 };
    let mut size = size_of::<*const CFString>() as u32;
    let mut s: *mut CFString = std::ptr::null_mut();
    if unsafe { AudioObjectGetPropertyData(obj, &addr, 0, null(), &mut size, (&raw mut s).cast()) } != 0 {
        return None;
    }
    // CoreAudio hands back a retained string even though the function is a Get.
    let s: CFRetained<CFString> = unsafe { CFRetained::from_raw(NonNull::new(s)?) };
    Some(s.to_string())
}

/// Read a property that is an object, and write it back as it is.
///
/// The object needn't be a CF type: a tap's description is a `CATapDescription`, a plain Objective-C
/// object without a toll-free bridged counterpart. `CFRelease`, all that `CFRetained` does with it here,
/// takes any `NSObject` (as `CFBridgingRetain` relies on). Don't call anything type-specific on it.
pub fn rewrite_object(obj: u32, selector: u32) -> Result<(), String> {
    let addr = Address { selector, scope: SCOPE_GLOBAL, element: 0 };
    let expected = size_of::<*const CFType>() as u32;
    let mut size = expected;
    let mut value: *mut CFType = std::ptr::null_mut();
    let read = unsafe { AudioObjectGetPropertyData(obj, &addr, 0, null(), &mut size, (&raw mut value).cast()) };
    check(read, "AudioObjectGetPropertyData")?;
    if size != expected {
        return Err(format!("AudioObjectGetPropertyData returned {size} bytes, expected {expected}"));
    }
    // Retained, as a string is.
    let kept: CFRetained<CFType> = unsafe { CFRetained::from_raw(NonNull::new(value).ok_or("nothing there")?) };
    let written = unsafe { AudioObjectSetPropertyData(obj, &addr, 0, null(), expected, (&raw const value).cast()) };
    drop(kept); // `value` had to live until it was written
    check(written, "AudioObjectSetPropertyData")
}

/// HAL stream usage has one flag per stream. A non-interleaved stream can span
/// multiple buffers in the input AudioBufferList.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct InputCounts {
    pub streams: usize,
    pub buffers: usize,
}

pub(crate) fn input_counts(id: u32) -> Option<InputCounts> {
    input_counts_from_words(
        &property_words(id, STREAMS, SCOPE_INPUT)?,
        &property_words(id, PROP_STREAM_CONFIG, SCOPE_INPUT)?,
    )
}

fn input_counts_from_words(stream_ids: &[u32], config: &[u32]) -> Option<InputCounts> {
    let streams = stream_ids.len();
    let buffers = *config.first()? as usize;
    // A missing, truncated or inconsistent configuration must never make a duplex
    // device look output-only, even if the device changes between the two reads.
    if (streams == 0) != (buffers == 0) || streams > buffers || buffers > config.len().saturating_sub(2) / 4 {
        return None;
    }
    Some(InputCounts { streams, buffers })
}

/// Input channels from raw `AudioBufferList` words: buffer count, padding, then 16-byte buffers
/// that start with their channel count.
fn input_channels_from_words(words: &[u32]) -> u32 {
    let Some(&buffers) = words.first() else { return 0 };
    words[2.min(words.len())..].as_chunks::<4>().0.iter().take(buffers as usize).map(|b| b[0]).sum()
}

/// Input channels over all streams.
fn input_channels(id: u32) -> u32 {
    let words = property_words(id, PROP_STREAM_CONFIG, SCOPE_INPUT).unwrap_or_default();
    input_channels_from_words(&words)
}

// ---------------------------------------------------------------- public API

/// Connected input devices.
pub fn list_inputs() -> Vec<InputDevice> {
    let default_in = property_u32(SYSTEM_OBJECT, PROP_DEFAULT_IN).unwrap_or(0);
    let ids = property_words(SYSTEM_OBJECT, PROP_DEVICES, SCOPE_GLOBAL).unwrap_or_default();
    ids.into_iter()
        .filter(|&id| property_u32(id, PROP_IS_ALIVE) != Some(0))
        .filter_map(|id| {
            let channels = input_channels(id);
            let name = (channels > 0).then(|| property_string(id, PROP_NAME)).flatten().filter(|n| !n.is_empty())?;
            let uid = property_string(id, PROP_UID).unwrap_or_default();
            Some(InputDevice { id, name, channels, is_default: id == default_in, uid })
        })
        .collect()
}

/// The device for a UID, a name (exact, then substring) or a device id.
pub fn find<'a>(spec: &str, devices: &'a [InputDevice]) -> Option<&'a InputDevice> {
    if spec.is_empty() {
        return None;
    }
    if spec.bytes().all(|b| b.is_ascii_digit()) {
        return devices.iter().find(|d| spec.parse() == Ok(d.id));
    }
    let s = spec.to_lowercase();
    let by = |f: &dyn Fn(&InputDevice) -> bool| devices.iter().find(|d| f(d));
    by(&|d| !d.uid.is_empty() && d.uid.to_lowercase() == s)
        .or_else(|| by(&|d| d.name.to_lowercase() == s))
        .or_else(|| by(&|d| d.name.to_lowercase().contains(&s)))
}

/// An output device suitable as the clock subdevice of a process-tap aggregate device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClockOutput {
    pub id: u32,
    pub uid: String,
    pub in_buffers: usize,
    pub in_streams: usize,
}

#[derive(Clone, Debug)]
struct OutputCandidate {
    id: u32,
    uid: String,
    inputs: InputCounts,
    transport: Option<u32>,
    source: Option<u32>,
    is_default: bool,
}

/// Non-aggregate output devices suitable for clocking a process tap, best first: built-in speakers,
/// other built-in outputs, non-Bluetooth default output, other wired/virtual outputs, headphone
/// jack, then Bluetooth outputs. Aggregate devices cannot be nested inside another aggregate device.
pub fn clock_outputs() -> Vec<ClockOutput> {
    let default_out = property_u32(SYSTEM_OBJECT, fourcc(b"dOut"));
    let ids = property_words(SYSTEM_OBJECT, PROP_DEVICES, SCOPE_GLOBAL).unwrap_or_default();
    let candidates: Vec<OutputCandidate> = ids
        .into_iter()
        .filter(|&id| {
            property_u32(id, PROP_IS_ALIVE) != Some(0)
                && property_words(id, STREAMS, SCOPE_OUTPUT).is_some_and(|streams| !streams.is_empty())
        })
        .filter_map(|id| {
            let uid = property_string(id, PROP_UID).filter(|u| !u.is_empty())?;
            let transport = property_u32(id, fourcc(b"tran"));
            let source = property_words(id, fourcc(b"ssrc"), SCOPE_OUTPUT).and_then(|s| s.first().copied());
            Some(OutputCandidate {
                id,
                uid,
                inputs: input_counts(id)?,
                transport,
                source,
                is_default: Some(id) == default_out,
            })
        })
        .collect();
    rank_clock_outputs(candidates)
}

/// The UID of the best output device that stays: the Mac's speakers, else the best usable output.
pub fn clock_output() -> Option<String> {
    clock_outputs().into_iter().next().map(|d| d.uid)
}

fn is_bluetooth(transport: Option<u32>) -> bool {
    matches!(transport, Some(t) if t == fourcc(b"blue") || t == fourcc(b"blea"))
}

/// Rank output candidates for clocking an aggregate device, dropping aggregate devices (which
/// CoreAudio cannot nest inside another aggregate device).
fn rank_clock_outputs(mut candidates: Vec<OutputCandidate>) -> Vec<ClockOutput> {
    candidates.retain(|c| !c.uid.is_empty() && c.transport != Some(fourcc(b"grup")));
    let rank = |c: &OutputCandidate| {
        let built_in = c.transport == Some(fourcc(b"bltn"));
        let bt = is_bluetooth(c.transport);
        match (built_in, c.source, c.is_default, bt) {
            (true, Some(s), _, _) if s == fourcc(b"ispk") => 0,
            (true, Some(s), _, _) if s == fourcc(b"hdpn") => 4,
            (true, _, _, _) => 1,
            (false, _, true, false) => 2,
            (false, _, false, false) => 3,
            (false, _, true, true) => 5,
            (false, _, false, true) => 6,
        }
    };
    candidates.sort_by_key(rank);
    candidates
        .into_iter()
        .map(|c| ClockOutput { id: c.id, uid: c.uid, in_buffers: c.inputs.buffers, in_streams: c.inputs.streams })
        .collect()
}

/// Whether another process has an output stream running, silent or not. macOS 14 and newer.
pub fn others_playing() -> bool {
    let processes = property_words(SYSTEM_OBJECT, fourcc(b"prs#"), SCOPE_GLOBAL).unwrap_or_default();
    processes.into_iter().any(|p| {
        property_u32(p, fourcc(b"piro")) == Some(1) && property_u32(p, fourcc(b"ppid")) != Some(std::process::id())
    })
}

/// None for "use the system default", or when the device isn't present.
pub fn resolve(spec: Option<&str>) -> Option<InputDevice> {
    let spec = spec.filter(|s| !is_default_spec(s))?;
    find(spec, &list_inputs()).cloned()
}

/// Whether a device setting means the system default.
pub fn is_default_spec(spec: &str) -> bool {
    spec.is_empty() || spec.eq_ignore_ascii_case("default")
}

pub fn format_list(devices: &[InputDevice], selected: Option<&str>) -> String {
    let chosen = selected.filter(|s| !is_default_spec(s)).and_then(|s| find(s, devices)).map(|d| d.id);
    let line = |(n, d): (usize, &InputDevice)| {
        let is_chosen = chosen == Some(d.id);
        let tags: Vec<&str> = [(d.is_default, "system default"), (is_chosen, "whisperer default")]
            .iter()
            .filter(|t| t.0)
            .map(|t| t.1)
            .collect();
        let mark = if is_chosen || (chosen.is_none() && d.is_default) { "*" } else { " " };
        let tags = if tags.is_empty() { String::new() } else { format!("  ({})", tags.join(", ")) };
        format!(" {mark} {}) {}{tags}", n + 1, d.name)
    };
    devices.iter().enumerate().map(line).collect::<Vec<_>>().join("\n")
}

/// Ask for a device on the terminal. Its name, "default" for the system default, or None if
/// cancelled.
pub fn choose_interactive(
    devices: &[InputDevice],
    selected: Option<&str>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> io::Result<Option<String>> {
    writeln!(out, "Input devices:\n{}\n  0) follow system default", format_list(devices, selected))?;
    loop {
        write!(out, "Choose input (Enter keeps current): ")?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            writeln!(out)?;
            return Ok(None);
        }
        match line.trim() {
            "" => return Ok(None),
            "0" => return Ok(Some("default".into())),
            raw => match raw.parse::<usize>().ok().filter(|n| (1..=devices.len()).contains(n)) {
                Some(n) => return Ok(Some(devices[n - 1].name.clone())),
                None => writeln!(out, "  enter a number 0-{}", devices.len())?,
            },
        }
    }
}

// ---------------------------------------------------------------- watching

struct Watch {
    on_change: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    stopped: AtomicBool,
}

/// Listens for input devices coming and going and for changes of the default input, until dropped.
pub struct DeviceWatcher {
    watch: Arc<Watch>,
    registered: Vec<Address>,
}

/// `on_change` runs on CoreAudio's notification thread: keep it fast, and never call back into
/// CoreAudio from inside it (hand over to your own thread first).
pub fn watch_inputs(on_change: impl Fn() + Send + Sync + 'static) -> DeviceWatcher {
    let watch = Arc::new(Watch { on_change: Mutex::new(Some(Box::new(on_change))), stopped: AtomicBool::new(false) });
    let global = |selector| Address { selector, scope: SCOPE_GLOBAL, element: 0 };
    // Notifications on HAL's own thread instead of the main run loop, which a CLI doesn't run.
    let no_loop: *const c_void = null();
    unsafe {
        AudioObjectSetPropertyData(
            SYSTEM_OBJECT,
            &global(PROP_RUN_LOOP),
            0,
            null(),
            size_of_val(&no_loop) as u32,
            (&raw const no_loop).cast(),
        );
    }
    // The listeners' reference is never given back once registered: a notification may still be in
    // flight after they are removed. `on_change` is dropped on Drop so captured state is freed.
    let ctx = Arc::into_raw(watch.clone()) as *mut c_void;
    let registered: Vec<Address> = [PROP_DEVICES, PROP_DEFAULT_IN]
        .map(global)
        .into_iter()
        .filter(|addr| unsafe { AudioObjectAddPropertyListener(SYSTEM_OBJECT, addr, changed, ctx) } == 0)
        .collect();
    if registered.is_empty() {
        drop(unsafe { Arc::from_raw(ctx.cast::<Watch>()) });
    }
    DeviceWatcher { watch, registered }
}

unsafe extern "C" fn changed(_obj: u32, _n: u32, _addrs: *const Address, ctx: *mut c_void) -> i32 {
    let watch = unsafe { &*(ctx as *const Watch) };
    if !watch.stopped.load(Ordering::Acquire) {
        // A panic must not unwind into CoreAudio.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(f) = lock(&watch.on_change).as_ref() {
                f();
            }
        }));
    }
    0
}

impl DeviceWatcher {
    pub fn active(&self) -> bool {
        !self.registered.is_empty()
    }
}

impl Drop for DeviceWatcher {
    fn drop(&mut self) {
        self.watch.stopped.store(true, Ordering::Release);
        let ctx = Arc::as_ptr(&self.watch) as *mut c_void;
        for addr in &self.registered {
            unsafe { AudioObjectRemovePropertyListener(SYSTEM_OBJECT, addr, changed, ctx) };
        }
        lock(&self.watch.on_change).take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> Vec<InputDevice> {
        let dev = |id, name: &str, is_default, uid: &str| InputDevice {
            id,
            name: name.into(),
            channels: 1,
            is_default,
            uid: uid.into(),
        };
        vec![
            dev(70, "MacBook Pro Microphone", true, "BuiltIn"),
            dev(81, "Topias’s AirPods", false, "AA-BB:input"),
            dev(90, "Air", false, ""),
        ]
    }

    #[test]
    fn a_device_is_found_by_uid_name_part_of_the_name_or_id() {
        let d = devices();
        let id = |spec: &str| find(spec, &d).map(|d| d.id);
        assert_eq!(id(""), None, "empty spec never matches");
        assert_eq!(id("aa-bb:INPUT"), Some(81));
        assert_eq!(id("air"), Some(90), "an exact name wins over an earlier partial match");
        assert_eq!(id("airpods"), Some(81));
        assert_eq!(id("70"), Some(70));
        assert_eq!(id("7"), None);
        assert_eq!(id("usb"), None);
    }

    #[test]
    fn the_speakers_are_preferred_and_aggregate_devices_are_excluded() {
        let duplex = InputCounts { streams: 1, buffers: 2 };
        let cand = |id, tran: Option<&[u8; 4]>, src: Option<&[u8; 4]>, is_default| OutputCandidate {
            id,
            uid: format!("uid-{id}"),
            inputs: if id == 4 { duplex } else { InputCounts::default() },
            transport: tran.map(fourcc),
            source: src.map(fourcc),
            is_default,
        };
        let ranked = rank_clock_outputs(vec![
            cand(1, Some(b"grup"), None, true),           // aggregate default: dropped
            cand(2, Some(b"blue"), None, true),           // Bluetooth default
            cand(3, Some(b"bltn"), Some(b"hdpn"), false), // headphone jack
            cand(4, Some(b"usb "), None, false),          // wired USB headset, with a microphone
            cand(5, Some(b"hdmi"), None, true),           // wired default
            cand(6, Some(b"bltn"), None, false),          // built-in unknown source
            cand(7, Some(b"bltn"), Some(b"ispk"), false), // built-in speakers
            cand(8, Some(b"blea"), None, false),          // Bluetooth LE
        ]);
        let expected = [7, 6, 5, 4, 3, 2, 8].map(|id| {
            let (in_buffers, in_streams) = if id == 4 { (2, 1) } else { (0, 0) };
            ClockOutput { id, uid: format!("uid-{id}"), in_buffers, in_streams }
        });
        assert_eq!(ranked, expected);
        assert!(rank_clock_outputs(vec![cand(1, Some(b"grup"), None, true)]).is_empty());
        assert!(rank_clock_outputs(vec![]).is_empty());
    }

    #[test]
    fn a_float_property_is_two_words_with_the_low_one_first() {
        assert_eq!(f64_from_words(&[0, 0x40E7_7000]), Some(48_000.0));
        assert_eq!(f64_from_words(&[0x5444_2D18, 0x4009_21FB]), Some(std::f64::consts::PI));
        for words in [&[][..], &[0x40E7_7000], &[0, 0x40E7_7000, 0]] {
            assert_eq!(f64_from_words(words), None, "{words:?}");
        }
    }

    #[test]
    fn default_spec_and_format_list_with_default_named_device() {
        assert!(is_default_spec(""));
        assert!(is_default_spec("default"));
        assert!(is_default_spec("DEFAULT"));
        assert!(!is_default_spec("Default Audio Device"));
        assert!(!is_default_spec("BuiltIn"));

        let devs = vec![
            InputDevice { id: 1, name: "Built-in Mic".into(), channels: 1, is_default: true, uid: "b".into() },
            InputDevice { id: 2, name: "Default Audio Device".into(), channels: 2, is_default: false, uid: "d".into() },
        ];
        let listed = format_list(&devs, Some("default"));
        assert_eq!(listed, " * 1) Built-in Mic  (system default)\n   2) Default Audio Device");
        assert_eq!(format_list(&devs, Some("DEFAULT")), listed);
    }

    #[test]
    fn address_abi_layout_and_stream_config_channels() {
        assert_eq!(std::mem::size_of::<Address>(), 12);
        assert_eq!(std::mem::offset_of!(Address, selector), 0);
        assert_eq!(std::mem::offset_of!(Address, scope), 4);
        assert_eq!(std::mem::offset_of!(Address, element), 8);

        assert_eq!(input_channels_from_words(&[]), 0);
        assert_eq!(input_channels_from_words(&[1]), 0);
        assert_eq!(input_channels_from_words(&[0, 0, 2, 0, 0, 0]), 0);
        assert_eq!(input_channels_from_words(&[1, 0, 1, 0, 0, 0]), 1);
        assert_eq!(input_channels_from_words(&[2, 0, 1, 0, 0, 0, 2, 0, 0, 0]), 3);
        assert_eq!(input_channels_from_words(&[1, 0, 2, 0, 0, 0, 4, 0, 0, 0]), 2);
        assert_eq!(input_channels_from_words(&[5, 0, 2, 0, 0, 0]), 2, "truncated buffer list");
    }

    #[test]
    fn only_a_complete_consistent_stream_configuration_identifies_a_clock() {
        let stereo = [2, 0, 1, 0, 0, 0, 1, 0, 0, 0];
        assert_eq!(input_counts_from_words(&[], &[0, 0]), Some(InputCounts::default()));
        assert_eq!(input_counts_from_words(&[1], &stereo), Some(InputCounts { streams: 1, buffers: 2 }));
        assert_eq!(input_counts_from_words(&[1, 2], &stereo), Some(InputCounts { streams: 2, buffers: 2 }));
        assert_eq!(input_counts_from_words(&[], &[]), None);
        assert_eq!(input_counts_from_words(&[1], &[0, 0]), None);
        assert_eq!(input_counts_from_words(&[], &stereo), None);
        assert_eq!(input_counts_from_words(&[1], &stereo[..9]), None);
        assert_eq!(input_counts_from_words(&[1, 2, 3], &stereo), None);
    }

    #[test]
    fn device_watcher_drop_releases_callback_and_stops_notifications() {
        let token = Arc::new(());
        let weak = Arc::downgrade(&token);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_cb = calls.clone();
        let watch = Arc::new(Watch {
            on_change: Mutex::new(Some(Box::new(move || {
                let _keep = &token;
                calls_cb.fetch_add(1, Ordering::Relaxed);
            }))),
            stopped: AtomicBool::new(false),
        });
        let watcher = DeviceWatcher { watch: watch.clone(), registered: vec![] };
        assert!(!watcher.active());
        unsafe { changed(0, 0, null(), Arc::as_ptr(&watch) as *mut c_void) };
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        drop(watcher);
        assert!(weak.upgrade().is_none(), "callback captures must be dropped");
        unsafe { changed(0, 0, null(), Arc::as_ptr(&watch) as *mut c_void) };
        assert_eq!(calls.load(Ordering::Relaxed), 1, "stopped watcher must not fire");
    }

    #[test]
    fn the_list_marks_the_default_and_the_chosen_device() {
        assert_eq!(
            format_list(&devices(), Some("airpods")),
            "   1) MacBook Pro Microphone  (system default)\n * 2) Topias’s AirPods  (whisperer default)\n   3) Air"
        );
        assert!(format_list(&devices(), None).starts_with(" * 1) MacBook"));
        assert!(format_list(&devices(), Some("unplugged")).starts_with(" * 1) MacBook"));
    }

    #[test]
    fn choosing_accepts_a_number_and_asks_again_after_nonsense() {
        let choose = |typed: &str| {
            let mut out = vec![];
            let got = choose_interactive(&devices(), None, &mut typed.as_bytes(), &mut out).unwrap();
            (got, String::from_utf8(out).unwrap())
        };
        let (got, out) = choose("9\n2\n");
        assert_eq!(got.as_deref(), Some("Topias’s AirPods"));
        assert!(out.contains("  enter a number 0-3\n"));
        assert_eq!(choose("0\n").0.as_deref(), Some("default"));
        assert_eq!(choose("\n").0, None);
        assert_eq!(choose("").0, None);
    }
}
