"""Audio input device listing, selection and resolution via macOS CoreAudio HAL.

Devices are remembered by name, not CoreAudio device ID: IDs can change across
reboots or hot-plugs, and CoreAudio queries are always live (no cache to reset).
"""

from __future__ import annotations

import ctypes
import functools
import sys
from dataclasses import dataclass
from typing import Callable

IS_MAC = sys.platform == "darwin"

_SYSTEM_OBJECT = 1  # kAudioObjectSystemObject (root HAL object for system-wide queries)
_ELEMENT_MAIN = 0  # kAudioObjectPropertyElementMain (whole device, not a single channel)
_UTF8 = 0x08000100  # kCFStringEncodingUTF8


def fourcc(code: str) -> int:
    """Pack a 4-char CoreAudio FourCC (e.g. 'dIn ') into a big-endian UInt32.
    Trailing spaces are significant in CoreAudio property selectors."""
    return int.from_bytes(code.encode("ascii"), "big")


# CoreAudio HAL property selectors and scopes (AudioHardwareBase.h / AudioHardware.h).
_SCOPE_GLOBAL = fourcc("glob")  # kAudioObjectPropertyScopeGlobal
_SCOPE_INPUT = fourcc("inpt")  # kAudioObjectPropertyScopeInput
_PROP_DEVICES = fourcc("dev#")  # kAudioHardwarePropertyDevices (array of AudioDeviceID)
_PROP_DEFAULT_IN = fourcc("dIn ")  # kAudioHardwarePropertyDefaultInputDevice (AudioDeviceID)
_PROP_RUN_LOOP = fourcc("rnlp")  # kAudioHardwarePropertyRunLoop (CFRunLoopRef; NULL = HAL's own thread)
_PROP_NAME = fourcc("lnam")  # kAudioObjectPropertyName (retained CFStringRef)
_PROP_UID = fourcc("uid ")  # kAudioDevicePropertyDeviceUID (retained CFStringRef)
_PROP_STREAM_CONFIG = fourcc("slay")  # kAudioDevicePropertyStreamConfiguration (AudioBufferList)
_PROP_IS_ALIVE = fourcc("livn")  # kAudioDevicePropertyDeviceIsAlive (UInt32, 0 = disconnected)


class AudioObjectPropertyAddress(ctypes.Structure):
    """C struct identifying a CoreAudio property by (selector, scope, element).

    Shared with sounds.py via property_uint32() so both modules bind the same
    ctypes POINTER type to CoreAudio.AudioObjectGetPropertyData.argtypes.
    """

    _fields_ = [
        ("mSelector", ctypes.c_uint32),  # which property (FourCC)
        ("mScope", ctypes.c_uint32),     # global / input / output (FourCC)
        ("mElement", ctypes.c_uint32),   # 0 = main element, 1..N = specific channel
    ]


@dataclass
class InputDevice:
    index: int  # CoreAudio AudioDeviceID
    name: str
    channels: int
    is_default: bool
    uid: str = ""  # CoreAudio persistent device UID (kAudioDevicePropertyDeviceUID)


# OSStatus (*AudioObjectPropertyListenerProc)(
#     AudioObjectID inObjectID, UInt32 inNumberAddresses,
#     const AudioObjectPropertyAddress *inAddresses, void *inClientData)
_LISTENER_PROC = ctypes.CFUNCTYPE(
    ctypes.c_int32,
    ctypes.c_uint32,
    ctypes.c_uint32,
    ctypes.POINTER(AudioObjectPropertyAddress),
    ctypes.c_void_p,
)


# ------------------------------------------------------------ CoreAudio / CF


@functools.cache
def _coreaudio():
    """Bind CoreAudio HAL property getters, setters and listener functions (OSStatus: 0 = noErr)."""
    from .permissions import _framework

    ca = _framework("CoreAudio")
    # OSStatus AudioObjectGetPropertyDataSize(
    #     AudioObjectID inObjectID, const AudioObjectPropertyAddress *inAddress,
    #     UInt32 inQualifierDataSize, const void *inQualifierData, UInt32 *outDataSize)
    ca.AudioObjectGetPropertyDataSize.argtypes = [
        ctypes.c_uint32, ctypes.POINTER(AudioObjectPropertyAddress),
        ctypes.c_uint32, ctypes.c_void_p, ctypes.POINTER(ctypes.c_uint32),
    ]
    ca.AudioObjectGetPropertyDataSize.restype = ctypes.c_int32
    # OSStatus AudioObjectGetPropertyData(
    #     AudioObjectID inObjectID, const AudioObjectPropertyAddress *inAddress,
    #     UInt32 inQualifierDataSize, const void *inQualifierData,
    #     UInt32 *ioDataSize, void *outData)
    ca.AudioObjectGetPropertyData.argtypes = [
        ctypes.c_uint32, ctypes.POINTER(AudioObjectPropertyAddress),
        ctypes.c_uint32, ctypes.c_void_p, ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p,
    ]
    ca.AudioObjectGetPropertyData.restype = ctypes.c_int32
    # OSStatus AudioObjectSetPropertyData(
    #     AudioObjectID inObjectID, const AudioObjectPropertyAddress *inAddress,
    #     UInt32 inQualifierDataSize, const void *inQualifierData,
    #     UInt32 inDataSize, const void *inData)
    ca.AudioObjectSetPropertyData.argtypes = [
        ctypes.c_uint32, ctypes.POINTER(AudioObjectPropertyAddress),
        ctypes.c_uint32, ctypes.c_void_p, ctypes.c_uint32, ctypes.c_void_p,
    ]
    ca.AudioObjectSetPropertyData.restype = ctypes.c_int32
    # OSStatus AudioObjectAddPropertyListener(
    #     AudioObjectID inObjectID, const AudioObjectPropertyAddress *inAddress,
    #     AudioObjectPropertyListenerProc inListener, void *inClientData)
    ca.AudioObjectAddPropertyListener.argtypes = [
        ctypes.c_uint32, ctypes.POINTER(AudioObjectPropertyAddress), _LISTENER_PROC, ctypes.c_void_p,
    ]
    ca.AudioObjectAddPropertyListener.restype = ctypes.c_int32
    # OSStatus AudioObjectRemovePropertyListener(
    #     AudioObjectID inObjectID, const AudioObjectPropertyAddress *inAddress,
    #     AudioObjectPropertyListenerProc inListener, void *inClientData)
    ca.AudioObjectRemovePropertyListener.argtypes = [
        ctypes.c_uint32, ctypes.POINTER(AudioObjectPropertyAddress), _LISTENER_PROC, ctypes.c_void_p,
    ]
    ca.AudioObjectRemovePropertyListener.restype = ctypes.c_int32
    return ca


@functools.cache
def _cf():
    """Bind the minimal CoreFoundation CFString helpers needed for device names and UIDs."""
    from .permissions import _framework

    cf = _framework("CoreFoundation")
    cf.CFStringGetLength.argtypes = [ctypes.c_void_p]
    cf.CFStringGetLength.restype = ctypes.c_long
    cf.CFStringGetMaximumSizeForEncoding.argtypes = [ctypes.c_long, ctypes.c_uint32]
    cf.CFStringGetMaximumSizeForEncoding.restype = ctypes.c_long
    # Boolean CFStringGetCString(CFStringRef, char *buffer, CFIndex bufferSize, CFStringEncoding)
    cf.CFStringGetCString.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_long, ctypes.c_uint32]
    cf.CFStringGetCString.restype = ctypes.c_uint8
    # CFStringRef CFStringCreateWithCString(CFAllocatorRef, const char *cStr, CFStringEncoding)
    cf.CFStringCreateWithCString.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_uint32]
    cf.CFStringCreateWithCString.restype = ctypes.c_void_p
    cf.CFRelease.argtypes = [ctypes.c_void_p]
    cf.CFRelease.restype = None
    return cf


def cfstring_to_str(ptr: int) -> str | None:
    """Copy a CFStringRef into a Python str (does not release `ptr`)."""
    if not ptr:
        return None
    cf = _cf()
    # Ask CF for the worst-case UTF-8 byte count (+1 for NUL) so non-ASCII names
    # like smart apostrophes in "Topias’s AirPods" never truncate.
    length = cf.CFStringGetLength(ptr)
    max_size = cf.CFStringGetMaximumSizeForEncoding(length, _UTF8) + 1
    buf = ctypes.create_string_buffer(max_size)
    if not cf.CFStringGetCString(ptr, buf, max_size, _UTF8):
        return None
    return buf.value.decode("utf-8", errors="replace")


def str_to_cfstring(text: str) -> int:
    """Create a retained CFStringRef from `text`; caller must release it via cf_release()."""
    ptr = _cf().CFStringCreateWithCString(None, text.encode("utf-8"), _UTF8)
    if not ptr:
        raise RuntimeError(f"CFStringCreateWithCString failed for {text!r}")
    return ptr


def cf_release(ptr: int) -> None:
    """Release a CoreFoundation object returned by Create/Copy or CoreAudio Get rules."""
    if ptr:
        _cf().CFRelease(ptr)


def property_uint32(obj: int, selector: int | str, scope: int = _SCOPE_GLOBAL) -> int | None:
    """Read a UInt32 CoreAudio HAL property (None on error)."""
    if not IS_MAC:
        return None
    sel = fourcc(selector) if isinstance(selector, str) else selector
    addr = AudioObjectPropertyAddress(sel, scope, _ELEMENT_MAIN)
    size = ctypes.c_uint32(4)
    val = ctypes.c_uint32(0)
    if _coreaudio().AudioObjectGetPropertyData(
        obj, ctypes.byref(addr), 0, None, ctypes.byref(size), ctypes.byref(val)
    ):
        return None
    return val.value


def _property_cfstring(obj: int, selector: int, scope: int = _SCOPE_GLOBAL) -> str | None:
    """Read a CFStringRef CoreAudio property and convert it to str.

    CoreAudio hands back a retained CFStringRef even though the function is
    named *Get*PropertyData, so we must CFRelease it to avoid leaking on polls.
    """
    addr = AudioObjectPropertyAddress(selector, scope, _ELEMENT_MAIN)
    size = ctypes.c_uint32(ctypes.sizeof(ctypes.c_void_p))
    ref = ctypes.c_void_p(0)
    if _coreaudio().AudioObjectGetPropertyData(
        obj, ctypes.byref(addr), 0, None, ctypes.byref(size), ctypes.byref(ref)
    ):
        return None
    if not ref.value:
        return None
    try:
        return cfstring_to_str(ref.value)
    finally:
        cf_release(ref.value)


def _input_channels(dev_id: int) -> int:
    """Count total input channels from kAudioDevicePropertyStreamConfiguration.

    Uses CoreAudio's two-step pattern (query byte size, allocate raw buffer,
    fetch) because AudioBufferList is a variable-length C struct. On 64-bit
    macOS it has UInt32 mNumberBuffers at offset 0, 4 bytes of struct padding,
    then mNumberBuffers AudioBuffer entries (16 bytes each: UInt32
    mNumberChannels, UInt32 mDataByteSize, void *mData) starting at offset 8.
    Summing across buffers handles multi-stream/non-interleaved devices.
    """
    ca = _coreaudio()
    addr = AudioObjectPropertyAddress(_PROP_STREAM_CONFIG, _SCOPE_INPUT, _ELEMENT_MAIN)
    size = ctypes.c_uint32(0)
    if ca.AudioObjectGetPropertyDataSize(dev_id, ctypes.byref(addr), 0, None, ctypes.byref(size)):
        return 0
    if size.value < 8:
        return 0
    buf = ctypes.create_string_buffer(size.value)
    if ca.AudioObjectGetPropertyData(dev_id, ctypes.byref(addr), 0, None, ctypes.byref(size), buf):
        return 0
    n_bufs = ctypes.c_uint32.from_buffer(buf, 0).value
    total = 0
    for i in range(n_bufs):
        off = 8 + i * 16
        if off + 16 > size.value:
            break
        total += ctypes.c_uint32.from_buffer(buf, off).value
    return total


def _device_ids() -> list[int]:
    """Return every CoreAudio AudioDeviceID currently registered with the HAL."""
    ca = _coreaudio()
    addr = AudioObjectPropertyAddress(_PROP_DEVICES, _SCOPE_GLOBAL, _ELEMENT_MAIN)
    size = ctypes.c_uint32(0)
    if ca.AudioObjectGetPropertyDataSize(_SYSTEM_OBJECT, ctypes.byref(addr), 0, None, ctypes.byref(size)):
        return []
    count = size.value // 4  # each AudioDeviceID is a 4-byte UInt32
    if count <= 0:
        return []
    arr = (ctypes.c_uint32 * count)()
    if ca.AudioObjectGetPropertyData(_SYSTEM_OBJECT, ctypes.byref(addr), 0, None, ctypes.byref(size), arr):
        return []
    # Slice by the returned size in case a device disappeared between the two calls.
    return list(arr[: size.value // 4])


def device_uid(device_id: int) -> str | None:
    """Look up the persistent CoreAudio UID for an AudioDeviceID."""
    if not IS_MAC or device_id <= 0:
        return None
    try:
        return _property_cfstring(device_id, _PROP_UID)
    except Exception:
        return None


# ------------------------------------------------------------ public API


def list_inputs(refresh: bool = False) -> list[InputDevice]:  # noqa: ARG001
    """List live CoreAudio input devices. `refresh` is kept for callers; HAL queries are always live."""
    if not IS_MAC:
        return []
    default_in = property_uint32(_SYSTEM_OBJECT, _PROP_DEFAULT_IN) or 0
    out: list[InputDevice] = []
    for dev_id in _device_ids():
        alive = property_uint32(dev_id, _PROP_IS_ALIVE)
        if alive == 0:
            continue
        channels = _input_channels(dev_id)
        if channels <= 0:
            continue
        name = _property_cfstring(dev_id, _PROP_NAME)
        if not name:
            continue
        uid = _property_cfstring(dev_id, _PROP_UID) or ""
        out.append(InputDevice(dev_id, name, channels, dev_id == default_in, uid))
    return out


def _match(spec: str, devices: list[InputDevice]) -> InputDevice | None:
    if spec.isdigit():
        return next((d for d in devices if d.index == int(spec)), None)
    s = spec.casefold()
    return (
        next((d for d in devices if d.uid and d.uid.casefold() == s), None)
        or next((d for d in devices if d.name.casefold() == s), None)
        or next((d for d in devices if s in d.name.casefold()), None)
    )


def resolve(spec: str | None) -> InputDevice | None:
    """Find the input device for a name (exact, then substring), UID, or device ID.
    Returns None for "use system default" or when the device isn't present."""
    if not spec or spec.casefold() == "default":
        return None
    return _match(spec, list_inputs())


def format_list(devices: list[InputDevice], selected: str | None = None) -> str:
    chosen = _match(selected, devices) if selected else None
    lines = []
    for n, d in enumerate(devices, 1):
        tags = []
        if d.is_default:
            tags.append("system default")
        if chosen and d.index == chosen.index:
            tags.append("whisperer default")
        mark = "*" if (chosen and d.index == chosen.index) or (not chosen and d.is_default) else " "
        lines.append(f" {mark} {n}) {d.name}" + (f"  ({', '.join(tags)})" if tags else ""))
    return "\n".join(lines)


def choose_interactive(selected: str | None = None) -> str | None:
    """Prompt for a device. Returns its name, "default" for the system default,
    or None if cancelled."""
    devices = list_inputs(refresh=True)
    print("Input devices:")
    print(format_list(devices, selected))
    print("  0) follow system default")
    while True:
        try:
            raw = input("Choose input (Enter keeps current): ").strip()
        except (EOFError, KeyboardInterrupt):
            print()
            return None
        if not raw:
            return None
        if raw == "0":
            return "default"
        if raw.isdigit() and 1 <= int(raw) <= len(devices):
            return devices[int(raw) - 1].name
        print(f"  enter a number 0-{len(devices)}")


def _detach_hal_runloop(ca) -> None:
    """Tell CoreAudio HAL to deliver property notifications on its own internal thread
    instead of CFRunLoopGetMain(), which is not running in a CLI/Textual process."""
    addr = AudioObjectPropertyAddress(_PROP_RUN_LOOP, _SCOPE_GLOBAL, _ELEMENT_MAIN)
    null_rl = ctypes.c_void_p(0)
    ca.AudioObjectSetPropertyData(
        _SYSTEM_OBJECT, ctypes.byref(addr), 0, None, ctypes.sizeof(null_rl), ctypes.byref(null_rl),
    )


class DeviceWatcher:
    """Listens for CoreAudio input device connect/disconnect and default-input changes.

    `on_change` is invoked on CoreAudio's internal notification thread; keep it
    fast and never call back into CoreAudio from inside it (hop to your own thread
    or UI event loop first). Call `stop()` when done to unregister.
    """

    def __init__(self, on_change: Callable[[], None]) -> None:
        self._on_change = on_change
        self._stopped = False
        self._registered: list[AudioObjectPropertyAddress] = []
        self._ca = None
        # Keep the CFUNCTYPE trampoline strongly referenced for the watcher's lifetime.
        self._cb = _LISTENER_PROC(self._handle)
        if not IS_MAC:
            return
        try:
            ca = _coreaudio()
            self._ca = ca
            _detach_hal_runloop(ca)
            for selector in (_PROP_DEVICES, _PROP_DEFAULT_IN):
                addr = AudioObjectPropertyAddress(selector, _SCOPE_GLOBAL, _ELEMENT_MAIN)
                if ca.AudioObjectAddPropertyListener(_SYSTEM_OBJECT, ctypes.byref(addr), self._cb, None) == 0:
                    self._registered.append(addr)
        except Exception:
            self.stop()

    @property
    def active(self) -> bool:
        return not self._stopped and bool(self._registered)

    def _handle(self, _obj: int, _n: int, _addrs, _ctx) -> int:
        if not self._stopped:
            try:
                self._on_change()
            except Exception:
                pass  # never let a Python exception propagate into CoreAudio's C thread
        return 0  # noErr

    def stop(self) -> None:
        if self._stopped:
            return
        self._stopped = True
        ca, addrs = self._ca, self._registered
        self._registered = []
        if ca is not None:
            for addr in addrs:
                try:
                    ca.AudioObjectRemovePropertyListener(_SYSTEM_OBJECT, ctypes.byref(addr), self._cb, None)
                except Exception:
                    pass


def watch_inputs(on_change: Callable[[], None]) -> DeviceWatcher:
    """Watch macOS CoreAudio for microphone connect/disconnect and default-input changes."""
    return DeviceWatcher(on_change)
