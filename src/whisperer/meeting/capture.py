"""ScreenCaptureKit capture of system audio and the microphone (macOS 15+).

One ``SCStream`` delivers both channels: output type 1 is system audio, type 2
the microphone. The recipe was verified with a spike and has sharp edges:

- The content filter must be display-scoped
  (``initWithDisplay_excludingApplications_exceptingWindows_``).
  ``initWithDisplayId_`` returns None and ``initWithDisplayId_bundleIds_`` has
  an empty audio scope: video and mic flow, system audio silently doesn't.
- ``SCDisplay`` is built from a dict with the serialized key names.
- The sample handler queue must be ``None`` (delivery through the main run
  loop, which ``pump`` runs). A ctypes-made dispatch queue segfaults SCK or
  silently drops all delivery.
"""

from __future__ import annotations

import platform
import sys
import time
from typing import Callable

import numpy as np

MIN_MACOS = (15, 0)
SAMPLE_RATE = 16000

# channel ("system" | "mic"), float32 mono 16 kHz samples in [-1, 1], PTS seconds
BufferCallback = Callable[[str, np.ndarray, float], None]

_TYPE_SCREEN, _TYPE_AUDIO, _TYPE_MIC = 0, 1, 2
_CHANNEL = {_TYPE_AUDIO: "system", _TYPE_MIC: "mic"}
_FLAG_IS_FLOAT = 0x1
_FLAG_NON_INTERLEAVED = 0x20


class CaptureError(RuntimeError):
    pass


def available() -> bool:
    if sys.platform != "darwin":
        return False
    try:
        parts = [int(p) for p in platform.mac_ver()[0].split(".")[:2]]
    except ValueError:
        return False
    parts = tuple((parts + [0, 0])[:2])
    return parts >= MIN_MACOS


def to_float32(
    raw: bytes, *, is_float: bool, channels: int = 1, interleaved: bool = True
) -> np.ndarray:
    """One buffer's bytes (float32 or int16) as mono float32 in [-1, 1]."""
    if is_float:
        data = np.frombuffer(raw, dtype=np.float32)
    else:
        data = np.frombuffer(raw, dtype=np.int16).astype(np.float32) / 32768.0
    if channels > 1:
        usable = len(data) - len(data) % channels
        data = data[:usable]
        if interleaved:
            data = data.reshape(-1, channels).mean(axis=1)
        else:  # planar: one block per channel
            data = data.reshape(channels, -1).mean(axis=0)
    return np.ascontiguousarray(data, dtype=np.float32)


class Resampler:
    """Brings one channel's buffers to 16 kHz, keeping state across buffers.

    SCK ignores ``sampleRate`` for some streams (the spike saw 48 kHz buffers), so
    don't trust the configuration. For an integer ratio the ``len % k`` leftover input
    samples are carried into the next buffer; for other ratios (44.1 kHz) the carry is
    the unconsumed tail plus the fractional ``phase`` of the next output sample, so
    interpolation is continuous and the timeline doesn't drift.

    State belongs to one rate. SCK doesn't change a stream's rate mid-capture; if it
    ever does, the carried samples (and phase) were measured at the old rate and cannot
    be prepended to buffers at the new one, so they are discarded explicitly.
    """

    def __init__(self) -> None:
        self.rate: float | None = None
        self.carry = np.zeros(0, dtype=np.float32)
        self.phase = 0.0  # position of the next output sample, in carry-relative input samples
        self.discarded = 0  # samples dropped by a rate change (diagnostics)

    def process(self, samples: np.ndarray, rate: float) -> np.ndarray:
        if self.rate is not None and abs(rate - self.rate) >= 1:
            self.discarded += len(self.carry)
            self.carry = np.zeros(0, dtype=np.float32)
            self.phase = 0.0
        self.rate = rate
        if abs(rate - SAMPLE_RATE) < 1:
            return samples  # nothing to carry at 16 kHz; any same-rate carry is untouched
        if len(self.carry):
            samples = np.concatenate([self.carry, samples])
        if len(samples) == 0:
            return samples
        ratio = rate / SAMPLE_RATE
        if abs(ratio - round(ratio)) < 1e-6 and ratio > 1:  # e.g. 48k: box-filter decimate
            k = int(round(ratio))
            usable = len(samples) - len(samples) % k
            self.carry = samples[usable:].copy()
            return samples[:usable].reshape(-1, k).mean(axis=1).astype(np.float32)
        # e.g. 44.1k: linear interpolation at phase + j * ratio, as far as the buffer reaches
        n = int((len(samples) - 1 - self.phase) // ratio) + 1 if len(samples) - 1 >= self.phase else 0
        x = self.phase + np.arange(n) * ratio
        out = np.interp(x, np.arange(len(samples)), samples).astype(np.float32)
        nxt = self.phase + n * ratio
        consumed = min(int(nxt), len(samples))
        self.carry = samples[consumed:].copy()
        self.phase = nxt - consumed
        return out


def resample(
    samples: np.ndarray, rate: float, carry: np.ndarray | None = None
) -> tuple[np.ndarray, np.ndarray]:
    """One-shot form of `Resampler`: returns (output, carry); pass the carry back with the
    next buffer of the same channel. (The fractional phase for non-integer ratios is only
    kept by a `Resampler`; the capture delegate uses one per channel.)"""
    r = Resampler()
    r.rate = rate
    if carry is not None:
        r.carry = carry
    return r.process(samples, rate), r.carry


def _describe(sbuf) -> tuple[bool, int, bool, float]:
    """(is_float, channels, interleaved, rate) from the buffer's format description.

    pyobjc returns the ASBD as a plain tuple: (rate, format id, flags,
    bytes/packet, frames/packet, bytes/frame, channels, bits, reserved).
    """
    import CoreMedia as cm

    fmt = cm.CMSampleBufferGetFormatDescription(sbuf)
    asbd = cm.CMAudioFormatDescriptionGetStreamBasicDescription(fmt)
    if asbd is None:
        return True, 1, True, float(SAMPLE_RATE)
    rate, _fmt, flags, _bpp, _fpp, _bpf, channels = asbd[:7]
    return (
        bool(flags & _FLAG_IS_FLOAT),
        max(1, int(channels)),
        not flags & _FLAG_NON_INTERLEAVED,
        float(rate),
    )


def _buffer_bytes(sbuf) -> bytes | None:
    """Copy the sample data out; the buffer is only valid during the callback."""
    import CoreMedia as cm

    block = cm.CMSampleBufferGetDataBuffer(sbuf)
    if block is None:
        return None
    size = cm.CMBlockBufferGetDataLength(block)
    if size <= 0:
        return None
    status, data = cm.CMBlockBufferCopyDataBytes(block, 0, size, None)
    return bytes(data) if status == 0 else None


def _pts_seconds(sbuf) -> float:
    import CoreMedia as cm

    t = cm.CMSampleBufferGetPresentationTimeStamp(sbuf)
    return t.value / t.timescale if t.timescale else 0.0


class CaptureState:
    """Shared between the SCK delegates (any thread) and the run loop (plain attribute reads)."""

    def __init__(self) -> None:
        self.error: str | None = None  # the stream died (display unplugged, permission revoked…)
        self.last_buffer: float | None = None  # time.monotonic() of the latest audio buffer
        self.callback_errors = 0
        self.callback_error: str | None = None


def _make_stream_delegate(state: CaptureState):
    from Foundation import NSObject

    class _StreamDelegate(NSObject):
        def stream_didStopWithError_(self, stream, error):
            state.error = str(error) if error is not None else "the capture stream stopped"

    return _StreamDelegate.alloc().init()


_warning_filtered = False


def _silence_pointer_warning() -> None:
    """CMSampleBufferRef arrives as an opaque pointer; CoreMedia accepts it fine. Installed
    once per process so repeated starts don't pile up duplicate filters."""
    global _warning_filtered
    if _warning_filtered:
        return
    import warnings

    import objc

    warnings.filterwarnings("ignore", category=objc.ObjCPointerWarning)
    _warning_filtered = True


def _make_delegate(on_buffer: BufferCallback, state: CaptureState | None = None):
    from Foundation import NSObject

    _silence_pointer_warning()
    resamplers: dict[str, Resampler] = {}  # per channel: the two may differ in rate

    class _Delegate(NSObject):
        def stream_didOutputSampleBuffer_ofType_(self, stream, sbuf, kind):
            channel = _CHANNEL.get(kind)
            if channel is None:
                return
            if state is not None:
                state.last_buffer = time.monotonic()
            try:
                raw = _buffer_bytes(sbuf)
                if raw is None:
                    return
                is_float, channels, interleaved, rate = _describe(sbuf)
                samples = resamplers.setdefault(channel, Resampler()).process(
                    to_float32(
                        raw, is_float=is_float, channels=channels, interleaved=interleaved
                    ),
                    rate,
                )
                if not len(samples):  # e.g. a 3-sample buffer at 48 kHz: all carried
                    return
                on_buffer(channel, samples, _pts_seconds(sbuf))
            except Exception as e:  # never let an exception cross into SCK
                if state is not None:
                    state.callback_errors += 1
                    state.callback_error = f"{type(e).__name__}: {e}"

    return _Delegate.alloc().init()


def select_microphone(cfg, uid: str | None) -> None:
    """Record from the input device with this CoreAudio UID (what AVCaptureDevice calls its
    uniqueID); None leaves SCK on the system default."""
    if uid:
        cfg.setMicrophoneCaptureDeviceID_(uid)


class SCKCapture:
    def __init__(self, on_buffer: BufferCallback, mic_uid: str | None = None):
        self._on_buffer = on_buffer
        self._mic_uid = mic_uid
        self._stream = None
        self._delegate = None
        self._stream_delegate = None
        self.state = CaptureState()

    @property
    def error(self) -> str | None:
        return self.state.error

    @property
    def last_buffer(self) -> float | None:
        return self.state.last_buffer

    @property
    def callback_errors(self) -> int:
        return self.state.callback_errors

    @property
    def callback_error(self) -> str | None:
        return self.state.callback_error

    def start(self) -> None:
        import Quartz
        import ScreenCaptureKit as sck

        display_id = Quartz.CGMainDisplayID()
        bounds = Quartz.CGDisplayBounds(display_id)
        display = sck.SCDisplay.alloc().initWithDict_(
            {
                "SCDisplayID": display_id,
                "SCDisplayWidth": int(bounds.size.width),
                "SCDisplayHeight": int(bounds.size.height),
                "_frame": bounds,
            }
        )
        flt = sck.SCContentFilter.alloc().initWithDisplay_excludingApplications_exceptingWindows_(
            display, [], []
        )
        cfg = sck.SCStreamConfiguration.alloc().init()
        cfg.setCapturesAudio_(True)
        cfg.setCaptureMicrophone_(True)
        select_microphone(cfg, self._mic_uid)
        cfg.setSampleRate_(SAMPLE_RATE)
        cfg.setChannelCount_(1)
        cfg.setExcludesCurrentProcessAudio_(False)
        cfg.setWidth_(320)  # video is unused; keep it tiny
        cfg.setHeight_(240)

        self._delegate = _make_delegate(self._on_buffer, self.state)
        self._stream_delegate = _make_stream_delegate(self.state)
        stream = sck.SCStream.alloc().initWithFilter_configuration_delegate_(
            flt, cfg, self._stream_delegate
        )
        for kind in (_TYPE_AUDIO, _TYPE_MIC):
            ok, err = stream.addStreamOutput_type_sampleHandlerQueue_error_(
                self._delegate, kind, None, None
            )
            if not ok:
                raise CaptureError(str(err))

        result: list = []
        stream.startCaptureWithCompletionHandler_(lambda err: result.append(err))
        self.pump(0.0)
        for _ in range(50):  # up to ~10 s for the completion handler
            if result:
                break
            self.pump(0.2)
        if not result:
            try:  # the start may still complete later; don't leave the stream running unmanaged
                stream.stopCaptureWithCompletionHandler_(lambda err: None)
            except Exception:
                pass
            raise CaptureError("timed out starting capture")
        if result[0] is not None:
            raise CaptureError(str(result[0]))
        self._stream = stream

    def pump(self, seconds: float) -> None:
        """Run the main run loop, which is where SCK delivers buffers."""
        from Foundation import NSDate, NSRunLoop

        loop = NSRunLoop.currentRunLoop()
        end = NSDate.dateWithTimeIntervalSinceNow_(seconds)
        while True:
            remaining = end.timeIntervalSinceNow()
            if remaining <= 0:
                break
            loop.runUntilDate_(NSDate.dateWithTimeIntervalSinceNow_(min(0.2, remaining)))

    def stop(self) -> None:
        stream, self._stream = self._stream, None
        if stream is None:
            return
        stream.stopCaptureWithCompletionHandler_(lambda err: None)
        self.pump(0.5)
