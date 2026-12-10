import io
import wave

from whisperer import config, sounds


def _seconds(data: bytes) -> float:
    with wave.open(io.BytesIO(data)) as w:
        assert (w.getnchannels(), w.getsampwidth()) == (1, 2)
        return w.getnframes() / w.getframerate()


def test_chime_is_short_and_lead_in_adds_quiet_noise():
    plain, padded = sounds.start_chime(), sounds.start_chime(0.3)
    assert 0.3 < _seconds(plain) < 0.5
    assert abs(_seconds(padded) - _seconds(plain) - 0.3) < 0.01
    lead = padded[44:44 + int(0.3 * sounds.RATE) * 2]
    assert max(abs(int.from_bytes(lead[i:i + 2], "little", signed=True)) for i in range(0, len(lead), 2)) < 40


def test_start_sound_is_cached_per_output_kind(monkeypatch):
    played = []
    monkeypatch.setattr(sounds.sys, "platform", "darwin")
    monkeypatch.setattr(sounds.subprocess, "Popen", lambda args, **kw: played.append(args[1]))
    for bt in (False, True, True):
        monkeypatch.setattr(sounds, "idle_bluetooth_output", lambda bt=bt: bt)
        sounds.play("start")
    assert [p.rsplit("/", 1)[1] for p in played] == ["start-v1.wav", "start-v1-bt.wav", "start-v1-bt.wav"]
    assert {p.name for p in (config.CACHE_DIR / "sounds").iterdir()} == {"start-v1.wav", "start-v1-bt.wav"}
    sounds.play("start", enabled=False)
    assert len(played) == 3


def test_a_broken_sound_never_raises(monkeypatch):
    monkeypatch.setattr(sounds.sys, "platform", "darwin")
    monkeypatch.setattr(sounds, "_path", lambda name: 1 / 0)
    sounds.play("start")
