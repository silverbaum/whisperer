"""Microphone capture to in-memory 16 kHz mono WAV."""

from __future__ import annotations

import io
import threading
import wave

import numpy as np
import sounddevice as sd

SAMPLE_RATE = 16_000


class Recorder:
    def __init__(self, sample_rate: int = SAMPLE_RATE, device: int | None = None) -> None:
        self.sample_rate = sample_rate
        self.device = device  # sounddevice index; None = system default
        self._chunks: list[np.ndarray] = []
        self._lock = threading.Lock()
        self._stream: sd.InputStream | None = None
        self.level = 0.0  # loudness of the latest audio block, 0..1 (for meters)
        self.peak = 0  # loudest sample this recording; stays 0 if macOS feeds silence

    @property
    def recording(self) -> bool:
        return self._stream is not None

    def _callback(self, indata, frames, time, status) -> None:  # noqa: ARG002
        self.level = float(np.sqrt(np.mean(indata.astype(np.float32) ** 2))) / 32768
        self.peak = max(self.peak, int(np.abs(indata.astype(np.int32)).max(initial=0)))
        with self._lock:
            self._chunks.append(indata.copy())

    def start(self) -> None:
        if self._stream is not None:
            return
        self._chunks = []
        self.peak = 0
        stream = sd.InputStream(
            samplerate=self.sample_rate,
            device=self.device,
            channels=1,
            dtype="int16",
            callback=self._callback,
        )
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
            data = np.concatenate(self._chunks) if self._chunks else np.zeros((0, 1), np.int16)
            self._chunks = []
        return to_wav(data, self.sample_rate), len(data) / self.sample_rate


    def abandon(self) -> None:
        """Give up on PortAudio after a call into CoreAudio never returned.
        The stuck stream is left alone (touching it would hang the caller too)."""
        from .devices import mark_stuck
        mark_stuck()


def to_wav(samples: np.ndarray, sample_rate: int) -> bytes:
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(sample_rate)
        w.writeframes(samples.astype(np.int16).tobytes())
    return buf.getvalue()
