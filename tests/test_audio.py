"""Silence trimming and upload compression."""

import io
import wave

import numpy as np
import pytest

from whisperer import audio
from whisperer.engine import Notice
from whisperer.openrouter import Result, TranscriptionError

RATE = 16_000


def noise(seconds, level=30):
    return (np.random.default_rng(0).normal(0, level, int(RATE * seconds))).astype(np.int16)


def tone(seconds, amp=8000):
    t = np.arange(int(RATE * seconds)) / RATE
    return (amp * np.sin(2 * np.pi * 220 * t)).astype(np.int16)


def clip(*parts):
    return np.concatenate(parts)


def seconds(x):
    return len(x) / RATE


def test_trim_cuts_edges_and_shortens_long_pauses():
    x = clip(noise(1.5), tone(1), noise(3), tone(1), noise(2))
    y = audio.trim_silence(x, RATE)
    # 0.3 pad + 1 speech + 1.0 pause + 1 speech + 0.3 pad
    assert seconds(y) == pytest.approx(3.6, abs=0.1)


def test_short_pauses_are_kept():
    x = clip(noise(0.3), tone(1), noise(0.8), tone(1), noise(0.3))
    assert seconds(audio.trim_silence(x, RATE)) == pytest.approx(seconds(x), abs=0.05)


def test_quiet_speech_in_a_clean_recording_is_kept():
    """A second voice far below -55 dBFS but well above a very low noise floor
    (seen in a real clip: speech at -65 dBFS over a -95 dBFS floor)."""
    x = clip(noise(1, level=1), tone(1), noise(4, level=1), tone(1, amp=20), noise(4, level=1), tone(1))
    # 0.3 pad + 1 + 1.0 pause + 1 quiet + 1.0 pause + 1 (no pad after: the clip ends there)
    assert seconds(audio.trim_silence(x, RATE)) == pytest.approx(5.3, abs=0.1)


def test_digital_silence_at_the_start_is_not_the_noise_floor():
    x = clip(np.zeros(RATE, np.int16), noise(1), tone(1), noise(1))
    assert seconds(audio.trim_silence(x, RATE)) == pytest.approx(1.6, abs=0.1)


def test_a_key_click_at_the_end_is_not_speech():
    x = clip(noise(1), tone(1), noise(2), tone(0.03), noise(0.5))
    assert seconds(audio.trim_silence(x, RATE)) == pytest.approx(1.6, abs=0.1)


def test_no_speech_returns_the_recording_unchanged():
    x = noise(2)
    assert audio.trim_silence(x, RATE) is x
    assert len(audio.trim_silence(np.zeros(0, np.int16), RATE)) == 0


def test_flac_is_lossless_and_smaller():
    import soundfile as sf

    x = clip(noise(1), tone(2), noise(1))
    wav = audio.encode_wav(x, RATE)
    data, fmt, secs = audio.prepare(wav, "flac")
    assert fmt == "flac" and len(data) < len(wav) and secs == pytest.approx(4)
    back, rate = sf.read(io.BytesIO(data), dtype="int16")
    assert rate == RATE and np.array_equal(back, x)


def test_opus_is_ogg_and_much_smaller():
    wav = audio.encode_wav(clip(noise(1), tone(2), noise(1)), RATE)
    data, fmt, _ = audio.prepare(wav, "opus")
    assert fmt == "ogg" and data[:4] == b"OggS" and len(data) < len(wav) / 5


def test_plain_wav_passes_through_untouched():
    wav = audio.encode_wav(tone(1), RATE)
    data, fmt, _ = audio.prepare(wav, "wav", trim=False)
    assert data is wav and fmt == "wav"


# ------------------------------------------------------------ engine


def engine_with(transcribe, **settings):
    from test_engine import Fakes

    f = Fakes()
    e = f.engine(**settings)
    e._transcribe = transcribe
    return f, e


def test_engine_uploads_the_chosen_format():
    calls = []
    f, e = engine_with(lambda a, **k: calls.append((a[:4], k["audio_format"])) or Result("hi", {}),
                       audio_format="opus", trim_silence=True)
    e.process(audio.encode_wav(clip(noise(1), tone(1), noise(1)), RATE))
    assert calls == [(b"OggS", "ogg")]


def test_engine_falls_back_to_wav_when_the_format_is_rejected():
    calls = []

    def transcribe(a, **k):
        calls.append(k["audio_format"])
        if k["audio_format"] != "wav":
            raise TranscriptionError("HTTP 400: unsupported format", 400)
        return Result("hi", {})

    f, e = engine_with(transcribe, audio_format="flac")
    d = e.process(audio.encode_wav(tone(1), RATE))
    assert calls == ["flac", "wav"] and d.text == "hi"
    assert sum("sent WAV" in n.message for n in f.of(Notice)) == 1
    e.process(audio.encode_wav(tone(1), RATE))  # the next one goes straight to WAV, no new warning
    assert calls == ["flac", "wav", "wav"]
    assert sum("sent WAV" in n.message for n in f.of(Notice)) == 1


def test_engine_keeps_compressing_when_the_400_was_not_about_the_format():
    calls = []

    def transcribe(a, **k):
        calls.append(k["audio_format"])
        raise TranscriptionError("HTTP 400: audio too long", 400)

    f, e = engine_with(transcribe, audio_format="flac")
    assert e.process(audio.encode_wav(tone(1), RATE)) is None
    e.process(audio.encode_wav(tone(1), RATE))
    assert calls == ["flac", "wav", "flac", "wav"]


def test_engine_sends_wav_when_encoding_fails(monkeypatch):
    def broken(*a):
        raise OSError("libsndfile not found")
    monkeypatch.setattr(audio, "encode", broken)
    calls = []
    wav = audio.encode_wav(tone(1), RATE)
    f, e = engine_with(lambda a, **k: calls.append((a, k["audio_format"])) or Result("hi", {}),
                       audio_format="flac")
    e.process(wav)
    assert calls == [(wav, "wav")]
    assert any("libsndfile not found" in n.message for n in f.of(Notice))


def test_engine_sends_other_files_untouched_and_quietly():
    stereo = io.BytesIO()
    with wave.open(stereo, "wb") as w:
        w.setnchannels(2), w.setsampwidth(2), w.setframerate(44100), w.writeframes(bytes(4 * 4410))
    calls = []
    f, e = engine_with(lambda a, **k: calls.append((a, k["audio_format"])) or Result("hi", {}),
                       audio_format="flac")
    for data in (stereo.getvalue(), b"not a wav"):
        e.process(data)
    assert calls == [(stereo.getvalue(), "wav"), (b"not a wav", "wav")]
    assert f.of(Notice) == []


def test_flac_is_the_default_upload_format():
    from whisperer import config
    from whisperer.engine import Settings
    assert Settings(model="m").audio_format == config.OPTIONS["audio_format"].default == "flac"
