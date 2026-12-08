"""Shrink a recording before upload: trim silence and compress it.

Both steps are optional and can only help: if anything goes wrong, the
original WAV is sent. Encoding uses libsndfile (the `soundfile` package),
imported only when a compressed format is asked for.

Formats are open and royalty-free: FLAC (lossless), and Opus or Vorbis in an
Ogg container (lossy).
"""

from __future__ import annotations

import io
import wave

import numpy as np

FORMATS = ("wav", "flac", "opus", "vorbis")
# What the STT API calls each format (Opus and Vorbis travel in an Ogg container).
API_FORMAT = {"wav": "wav", "flac": "flac", "opus": "ogg", "vorbis": "ogg"}

FRAME_S = 0.02  # loudness is measured per 20 ms frame
PAD_S = 0.3  # silence kept before the first and after the last speech
MAX_PAUSE_S = 1.0  # longer pauses inside the speech are shortened to this
MIN_SPEECH_S = 0.06  # louder bursts shorter than this (a key click) aren't speech
OPUS_LEVEL = 0.9  # libsndfile compression level for Opus: 0.9 ≈ 32 kbit/s mono
VORBIS_LEVEL = 0.7  # Vorbis: 0.7 ≈ 36 kbit/s mono


class NotARecording(ValueError):
    """The input isn't a 16-bit mono WAV like the recorder writes (e.g. a file
    given to `whisperer transcribe`): it is sent as it is."""


def decode_wav(wav: bytes) -> tuple[np.ndarray, int]:
    try:
        with wave.open(io.BytesIO(wav)) as w:
            if w.getsampwidth() != 2 or w.getnchannels() != 1:
                raise NotARecording("expected 16-bit mono WAV")
            return np.frombuffer(w.readframes(w.getnframes()), dtype=np.int16), w.getframerate()
    except (wave.Error, EOFError) as e:
        raise NotARecording(str(e)) from e


def encode_wav(samples: np.ndarray, sample_rate: int) -> bytes:
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(sample_rate)
        w.writeframes(np.ascontiguousarray(samples, dtype=np.int16).tobytes())
    return buf.getvalue()


def _speech_frames(samples: np.ndarray, sample_rate: int) -> tuple[np.ndarray, int]:
    """(speech flag per frame, samples per frame). A frame is speech when it is
    12 dB over the recording's noise floor, or louder than -55 dBFS whatever the
    floor: the threshold only errs towards keeping audio. Quiet speech in a very
    clean recording (a second voice at -65 dBFS over a -95 dBFS floor) counts."""
    n = max(1, int(sample_rate * FRAME_S))
    count = len(samples) // n
    if count == 0:
        return np.zeros(0, bool), n
    frames = samples[: count * n].astype(np.float32).reshape(count, n)
    db = 10 * np.log10((frames ** 2).mean(axis=1) + 1e-9) - 20 * np.log10(32768)
    # Digital zeros (the first moments after the mic opens) aren't the noise floor.
    real = db[db > -150]
    if len(real) == 0:
        return np.zeros(count, bool), n
    threshold = min(float(np.percentile(real, 10)) + 12, -55.0)
    loud = db > threshold
    # Drop short bursts (the hotkey's click, a bump): they aren't speech.
    min_run = max(1, round(MIN_SPEECH_S / FRAME_S))
    edges = np.flatnonzero(np.diff(np.concatenate(([0], loud.astype(np.int8), [0]))))
    for start, end in zip(edges[::2], edges[1::2]):
        if end - start < min_run:
            loud[start:end] = False
    return loud, n


def trim_silence(samples: np.ndarray, sample_rate: int, *, pad: float = PAD_S,
                 max_pause: float | None = MAX_PAUSE_S) -> np.ndarray:
    """Cut silence before and after the speech (keeping `pad` seconds) and
    shorten pauses longer than `max_pause`. Returns the input unchanged when
    no speech is found, so a quiet recording is never emptied."""
    speech, n = _speech_frames(samples, sample_rate)
    idx = np.flatnonzero(speech)
    if len(idx) == 0:
        return samples
    p = round(pad / FRAME_S)
    keep = np.zeros(len(speech), bool)
    keep[max(idx[0] - p, 0): idx[-1] + p + 1] = True
    if max_pause:
        half = round(max_pause / 2 / FRAME_S)
        for a, b in zip(idx[:-1], idx[1:]):
            if (b - a - 1) * FRAME_S > max_pause:
                keep[a + 1 + half: b - half] = False
    mask = np.repeat(keep, n)
    tail = np.full(len(samples) - len(mask), bool(keep[-1]))  # the last partial frame
    return samples[np.concatenate((mask, tail))]


def encode(samples: np.ndarray, sample_rate: int, fmt: str) -> bytes:
    if fmt == "wav":
        return encode_wav(samples, sample_rate)
    import soundfile as sf

    buf = io.BytesIO()
    if fmt == "flac":
        sf.write(buf, samples, sample_rate, format="FLAC", subtype="PCM_16")
    elif fmt == "opus":
        sf.write(buf, samples, sample_rate, format="OGG", subtype="OPUS", compression_level=OPUS_LEVEL)
    elif fmt == "vorbis":
        sf.write(buf, samples, sample_rate, format="OGG", subtype="VORBIS", compression_level=VORBIS_LEVEL)
    else:
        raise ValueError(f"audio format must be one of {', '.join(FORMATS)}, not {fmt!r}")
    return buf.getvalue()


def prepare(wav: bytes, fmt: str = "wav", trim: bool = False) -> tuple[bytes, str, float]:
    """(audio to upload, its API format name, seconds of audio in it).
    Raises on bad input; callers fall back to the original WAV."""
    if fmt == "wav" and not trim:
        samples, rate = decode_wav(wav)
        return wav, "wav", len(samples) / rate
    samples, rate = decode_wav(wav)
    if trim:
        samples = trim_silence(samples, rate)
    return encode(samples, rate, fmt), API_FORMAT[fmt], len(samples) / rate
