"""Microphone capture to in-memory 16 kHz mono WAV via macOS AudioQueue (AudioToolbox).

AudioQueue runs on its own internal non-realtime thread, lets CoreAudio resample
from whatever rate the hardware is currently locked to (48 kHz built-in, 16/24 kHz
Bluetooth HFP, FaceTime VoiceProcessingIO), and avoids PortAudio's AUHAL stop
deadlock when another app is playing audio or on a call.
"""

from __future__ import annotations

import ctypes
import functools
import io
import sys
import threading
import wave
from typing import Callable

import numpy as np

from .devices import cf_release, device_uid, fourcc, str_to_cfstring

SAMPLE_RATE = 16_000
# Four 50 ms buffers give 200 ms of ring headroom against CPU spikes while
# still refreshing the dashboard volume meter at ~20 Hz.
_NUM_BUFFERS = 4
_BUFFER_MS = 50

_FORMAT_LPCM = fourcc("lpcm")  # kAudioFormatLinearPCM
# Signed packed little-endian PCM (IsBigEndian bit left 0 = standard WAV int16).
_LPCM_FLAGS = (1 << 2) | (1 << 3)  # kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked
_PROP_CURRENT_DEVICE = fourcc("aqcd")  # kAudioQueueProperty_CurrentDevice (CFStringRef UID)


class AudioError(RuntimeError):
    """Raised when CoreAudio / AudioToolbox rejects a microphone call."""


def format_osstatus(status: int) -> str:
    """Format a macOS OSStatus, showing its 4-char FourCC when printable
    (e.g. 560227702 -> '!dev'; older errors like -50 stay numeric)."""
    raw = (status & 0xFFFFFFFF).to_bytes(4, "big")
    if all(0x20 <= b <= 0x7E for b in raw):
        return f"OSStatus {status} ('{raw.decode('ascii')}')"
    return f"OSStatus {status}"


def _check(status: int, action: str) -> None:
    if status != 0:
        raise AudioError(f"{action} failed: {format_osstatus(status)}")


class AudioStreamBasicDescription(ctypes.Structure):
    """CoreAudio format descriptor (CoreAudioBaseTypes.h, 40 bytes on 64-bit).

    For uncompressed 16-bit mono PCM, 1 packet == 1 frame == 2 bytes.
    """

    _fields_ = [
        ("mSampleRate", ctypes.c_double),      # Hz (e.g. 16000.0)
        ("mFormatID", ctypes.c_uint32),        # FourCC format ('lpcm')
        ("mFormatFlags", ctypes.c_uint32),     # sign / packing / endianness flags
        ("mBytesPerPacket", ctypes.c_uint32),  # 2 for mono int16
        ("mFramesPerPacket", ctypes.c_uint32), # 1 for uncompressed PCM
        ("mBytesPerFrame", ctypes.c_uint32),   # 2 for mono int16
        ("mChannelsPerFrame", ctypes.c_uint32),
        ("mBitsPerChannel", ctypes.c_uint32),  # 16
        ("mReserved", ctypes.c_uint32),        # required struct padding, always 0
    ]


class AudioQueueBuffer(ctypes.Structure):
    """Header of a buffer owned by AudioQueue (AudioQueue.h, 56 bytes on 64-bit).

    ctypes inserts the same 4-byte alignment padding before each pointer field
    as C. On input callbacks, mAudioData points to mAudioDataByteSize bytes of
    newly recorded PCM.
    """

    _fields_ = [
        ("mAudioDataBytesCapacity", ctypes.c_uint32),
        ("mAudioData", ctypes.c_void_p),
        ("mAudioDataByteSize", ctypes.c_uint32),
        ("mUserData", ctypes.c_void_p),
        ("mPacketDescriptionCapacity", ctypes.c_uint32),
        ("mPacketDescriptions", ctypes.c_void_p),
        ("mPacketDescriptionCount", ctypes.c_uint32),
    ]


# C function-pointer prototype invoked by AudioQueue each time an input buffer fills.
# Packet description arguments are only populated for VBR/compressed formats.
AudioQueueInputCallback = ctypes.CFUNCTYPE(
    None,
    ctypes.c_void_p,                  # inUserData
    ctypes.c_void_p,                  # inAQ (AudioQueueRef)
    ctypes.POINTER(AudioQueueBuffer), # inBuffer (AudioQueueBufferRef)
    ctypes.c_void_p,                  # inStartTime (const AudioTimeStamp *)
    ctypes.c_uint32,                  # inNumberPacketDescriptions
    ctypes.c_void_p,                  # inPacketDescs
)


@functools.cache
def _audiotoolbox():
    """Bind AudioQueue C entry points from AudioToolbox.framework (OSStatus: 0 = noErr)."""
    from .permissions import _framework

    at = _framework("AudioToolbox")
    # AudioQueueNewInput(inFormat, inCallbackProc, inUserData, inCallbackRunLoop,
    #                    inCallbackRunLoopMode, inFlags, outAQ)
    at.AudioQueueNewInput.argtypes = [
        ctypes.POINTER(AudioStreamBasicDescription),
        AudioQueueInputCallback,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_uint32,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    at.AudioQueueNewInput.restype = ctypes.c_int32

    # AudioQueueSetProperty(inAQ, inID, inData, inDataSize)
    at.AudioQueueSetProperty.argtypes = [
        ctypes.c_void_p, ctypes.c_uint32, ctypes.c_void_p, ctypes.c_uint32,
    ]
    at.AudioQueueSetProperty.restype = ctypes.c_int32

    # AudioQueueAllocateBuffer(inAQ, inBufferByteSize, outBuffer) — outBuffer is AudioQueueBuffer**
    at.AudioQueueAllocateBuffer.argtypes = [
        ctypes.c_void_p, ctypes.c_uint32, ctypes.POINTER(ctypes.POINTER(AudioQueueBuffer)),
    ]
    at.AudioQueueAllocateBuffer.restype = ctypes.c_int32

    # AudioQueueEnqueueBuffer(inAQ, inBuffer, inNumPacketDescs, inPacketDescs)
    at.AudioQueueEnqueueBuffer.argtypes = [
        ctypes.c_void_p, ctypes.POINTER(AudioQueueBuffer), ctypes.c_uint32, ctypes.c_void_p,
    ]
    at.AudioQueueEnqueueBuffer.restype = ctypes.c_int32

    # AudioQueueStart(inAQ, inStartTime) — NULL start time starts immediately
    at.AudioQueueStart.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
    at.AudioQueueStart.restype = ctypes.c_int32

    # AudioQueueStop(inAQ, Boolean inImmediate) — Boolean is 1-byte UInt8; 1 = synchronous
    at.AudioQueueStop.argtypes = [ctypes.c_void_p, ctypes.c_uint8]
    at.AudioQueueStop.restype = ctypes.c_int32

    # AudioQueueDispose(inAQ, Boolean inImmediate) — frees the queue and all its buffers
    at.AudioQueueDispose.argtypes = [ctypes.c_void_p, ctypes.c_uint8]
    at.AudioQueueDispose.restype = ctypes.c_int32
    return at


# Streams abandoned after a deadline miss stay referenced here so their
# CFUNCTYPE callback trampolines can never be garbage-collected while CoreAudio
# might still invoke them.
_ABANDONED: list[object] = []


class _AudioQueueStream:
    """One active AudioToolbox AudioQueue input session."""

    def __init__(self, sample_rate: int, device_uid_str: str | None,
                 on_pcm: Callable[[bytes], None]) -> None:
        if sys.platform != "darwin":
            raise AudioError("AudioQueue recording is only supported on macOS")
        at = _audiotoolbox()
        self._at = at
        self._queue: int | None = None
        self._stopping = False
        self._on_pcm = on_pcm

        def _callback(_user, aq, buf_ptr, _start_time, _num_packets, _packet_descs) -> None:
            try:
                if not buf_ptr:
                    return
                buf = buf_ptr.contents
                nbytes = int(buf.mAudioDataByteSize)
                if nbytes > 0 and buf.mAudioData:
                    # Copy out immediately: CoreAudio overwrites the buffer once re-enqueued.
                    # Still deliver bytes when stopping so the final partial buffer isn't clipped.
                    self._on_pcm(ctypes.string_at(buf.mAudioData, nbytes))
                if not self._stopping:
                    at.AudioQueueEnqueueBuffer(aq, buf_ptr, 0, None)
            except Exception:
                # Never let a Python exception cross back into the C callback ABI.
                pass

        # Keep the CFUNCTYPE trampoline alive until AudioQueueDispose returns;
        # close() clears it to break the self -> _cb -> _callback -> self cycle.
        self._cb: AudioQueueInputCallback | None = AudioQueueInputCallback(_callback)

        asbd = AudioStreamBasicDescription(
            mSampleRate=float(sample_rate),
            mFormatID=_FORMAT_LPCM,
            mFormatFlags=_LPCM_FLAGS,
            mBytesPerPacket=2,
            mFramesPerPacket=1,
            mBytesPerFrame=2,
            mChannelsPerFrame=1,
            mBitsPerChannel=16,
            mReserved=0,
        )
        queue_ref = ctypes.c_void_p(0)
        # NULL runloop: AudioQueue invokes the callback on its own non-realtime internal thread.
        _check(
            at.AudioQueueNewInput(ctypes.byref(asbd), self._cb, None, None, None, 0, ctypes.byref(queue_ref)),
            "AudioQueueNewInput",
        )
        self._queue = queue_ref.value

        try:
            if device_uid_str:
                # CurrentDevice takes a pointer *to* a CFStringRef (sizeof(void *)),
                # not the CFStringRef itself; AudioQueue retains it, so we release ours.
                cf_uid = str_to_cfstring(device_uid_str)
                try:
                    uid_ptr = ctypes.c_void_p(cf_uid)
                    _check(
                        at.AudioQueueSetProperty(
                            self._queue, _PROP_CURRENT_DEVICE,
                            ctypes.byref(uid_ptr), ctypes.sizeof(uid_ptr),
                        ),
                        "AudioQueueSetProperty(CurrentDevice)",
                    )
                finally:
                    cf_release(cf_uid)

            # Pre-allocate and enqueue the ring of empty buffers before starting.
            buf_bytes = max(2, int(sample_rate * _BUFFER_MS / 1000) * 2)
            for _ in range(_NUM_BUFFERS):
                buf_ptr = ctypes.POINTER(AudioQueueBuffer)()
                _check(
                    at.AudioQueueAllocateBuffer(self._queue, buf_bytes, ctypes.byref(buf_ptr)),
                    "AudioQueueAllocateBuffer",
                )
                _check(
                    at.AudioQueueEnqueueBuffer(self._queue, buf_ptr, 0, None),
                    "AudioQueueEnqueueBuffer",
                )
        except Exception:
            self.close()
            raise

    def start(self) -> None:
        if self._queue is None:
            raise AudioError("AudioQueue is closed")
        _check(self._at.AudioQueueStart(self._queue, None), "AudioQueueStart")

    def stop(self) -> None:
        if self._queue is None:
            return
        self._stopping = True
        # Synchronous stop: flushes any partially filled buffer to _callback before returning.
        # ctypes releases the GIL during this call, and Recorder.stop() holds no lock across it.
        _check(self._at.AudioQueueStop(self._queue, 1), "AudioQueueStop")

    def close(self) -> None:
        q, self._queue = self._queue, None
        self._stopping = True
        if q is not None:
            # Synchronous dispose frees the queue + all allocated AudioQueueBuffers
            # and guarantees no callbacks can fire after it returns.
            self._at.AudioQueueDispose(q, 1)
        self._cb = None


def _open_stream(sample_rate: int, device_uid_str: str | None,
                 on_pcm: Callable[[bytes], None]) -> _AudioQueueStream:
    """Thin factory seam so tests can stub AudioQueue without touching CoreAudio."""
    return _AudioQueueStream(sample_rate, device_uid_str, on_pcm)


class Recorder:
    def __init__(self, sample_rate: int = SAMPLE_RATE, device: int | str | None = None) -> None:
        self.sample_rate = sample_rate
        self.device = device  # CoreAudio device ID (int), device UID (str), or None for system default
        self._chunks: list[bytes] = []
        self._lock = threading.Lock()
        self._stream: _AudioQueueStream | None = None
        self.level = 0.0  # loudness of the latest audio block, 0..1 (for meters)
        self.peak = 0  # loudest sample this recording; stays 0 if macOS feeds silence

    @property
    def recording(self) -> bool:
        return self._stream is not None

    def _on_pcm(self, raw: bytes) -> None:
        # Round down to complete 2-byte int16 samples before viewing as little-endian PCM.
        n = len(raw) & ~1
        if n <= 0:
            return
        if n != len(raw):
            raw = raw[:n]
        samples = np.frombuffer(raw, dtype="<i2")
        self.level = float(np.sqrt(np.mean(samples.astype(np.float32) ** 2))) / 32768
        self.peak = max(self.peak, int(np.abs(samples.astype(np.int32)).max(initial=0)))
        with self._lock:
            self._chunks.append(raw)

    def _resolve_uid(self) -> str | None:
        if self.device is None:
            return None
        if isinstance(self.device, str):
            return self.device
        uid = device_uid(self.device)
        if not uid:
            raise AudioError(f"input device {self.device} is no longer available")
        return uid

    def start(self) -> None:
        if self._stream is not None:
            return
        self._chunks = []
        self.level = 0.0
        self.peak = 0
        uid = self._resolve_uid()
        stream = _open_stream(self.sample_rate, uid, self._on_pcm)
        try:
            stream.start()
        except Exception:
            stream.close()
            raise
        self._stream = stream  # only now does `recording` turn true

    def stop(self) -> tuple[bytes, float]:
        """Stop recording; return (wav_bytes, duration_seconds)."""
        if self._stream is None:
            return b"", 0.0
        # Forget the stream first: if stop() or close() raises, the recorder
        # must not stay "recording" with a broken stream.
        stream, self._stream = self._stream, None
        try:
            stream.stop()
        finally:
            stream.close()
        with self._lock:
            pcm = b"".join(self._chunks)
            self._chunks = []
        samples = np.frombuffer(pcm, dtype="<i2") if pcm else np.zeros(0, dtype="<i2")
        return to_wav(samples, self.sample_rate), len(samples) / self.sample_rate

    def abandon(self) -> None:
        """Give up on a stream after a CoreAudio call never returned.
        The stuck queue is kept referenced (so its callback trampoline isn't freed)
        and left untouched (stopping or disposing it would hang the caller too)."""
        stream, self._stream = self._stream, None
        if stream is not None:
            _ABANDONED.append(stream)


def to_wav(samples: np.ndarray, sample_rate: int) -> bytes:
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(sample_rate)
        w.writeframes(samples.astype("<i2", copy=False).tobytes())
    return buf.getvalue()
