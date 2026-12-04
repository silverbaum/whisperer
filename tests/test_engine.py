"""Engine tests with a fake recorder, transcriber, cleanup and inserter."""

import argparse
import threading

import pytest

from whisperer.engine import (Dictation, Engine, Notice, Phase, PhaseChanged, RecordingStarted,
                              RecordingStopped, Settings)
from whisperer.openrouter import Result, TranscriptionError


class FakeRecorder:
    def __init__(self, seconds=1.5):
        self.recording = False
        self.device = None
        self.level = 0.1
        self.seconds = seconds

    def start(self):
        self.recording = True

    def stop(self):
        self.recording = False
        return b"WAV", self.seconds


class Fakes:
    def __init__(self, text="um hello world", cost=0.001, transcribe_error=None,
                 cleanup_result=("Hello world.", None), cleanup_cost=0.0002, insert_error=None):
        self.events, self.inserted, self.sounds = [], [], []
        self.transcribe_calls, self.cleanup_calls = [], []
        self.text, self.cost, self.transcribe_error = text, cost, transcribe_error
        self.cleanup_result, self.cleanup_cost = cleanup_result, cleanup_cost
        self.insert_error = insert_error

    def transcribe(self, audio, **kw):
        self.transcribe_calls.append(kw)
        if self.transcribe_error:
            raise self.transcribe_error
        return Result(self.text, {"cost": self.cost})

    def cleanup(self, text, *, usage, **kw):
        self.cleanup_calls.append(kw)
        usage["cost"] = self.cleanup_cost
        return self.cleanup_result

    def insert(self, text, method):
        if self.insert_error:
            raise self.insert_error
        self.inserted.append((text, method))

    def engine(self, recorder=None, **settings):
        s = Settings(model="stt/model", cleanup_model="chat/model", **settings)
        return Engine(s, self.events.append, transcribe=lambda *a, **k: self.transcribe(*a, **k),
                      cleanup=self.cleanup, insert=self.insert, recorder=recorder or FakeRecorder(),
                      resolve_device=lambda spec: None,
                      sound=lambda name, enabled: self.sounds.append(name) if enabled else None)

    def of(self, kind):
        return [e for e in self.events if isinstance(e, kind)]


def test_plain_dictation_inserts_raw_text():
    f = Fakes()
    d = f.engine().process(b"WAV", seconds=2.0)
    assert d.text == "um hello world" and d.inserted and d.cleanup_model is None
    assert f.inserted == [("um hello world", "paste")]
    assert f.cleanup_calls == []
    assert [e.phase for e in f.of(PhaseChanged)] == [Phase.TRANSCRIBING, Phase.IDLE]
    assert d.cost == pytest.approx(0.001)


def test_cleanup_applies_text_and_sums_cost():
    f = Fakes()
    e = f.engine(cleanup=True, cleanup_reasoning="low", keyterms=["Unisport"], trailing_space=True)
    d = e.process(b"WAV")
    assert d.raw == "um hello world" and d.text == "Hello world."
    assert f.inserted == [("Hello world. ", "paste")]
    call = f.cleanup_calls[0]
    assert (call["model"], call["reasoning"], call["keyterms"]) == ("chat/model", "low", ["Unisport"])
    assert [e.phase for e in f.of(PhaseChanged)] == [Phase.TRANSCRIBING, Phase.CLEANING, Phase.IDLE]
    assert d.cost == pytest.approx(0.0012) and e.session_cost == pytest.approx(0.0012)


@pytest.mark.parametrize("enabled, text, sent", [
    (True, None, "builtin"), (True, "my examples", "my examples"), (False, "my examples", None)])
def test_cleanup_guide_setting_is_passed_through(enabled, text, sent):
    from whisperer.cleanup import DEFAULT_GUIDE

    f = Fakes()
    f.engine(cleanup=True, cleanup_guide=enabled, cleanup_guide_text=text).process(b"WAV")
    assert f.cleanup_calls[0]["guide"] == (DEFAULT_GUIDE if sent == "builtin" else sent)


def test_cleanup_problem_falls_back_with_warning():
    f = Fakes(cleanup_result=("um hello world", "timed out after 6s"))
    d = f.engine(cleanup=True).process(b"WAV")
    assert d.text == "um hello world"
    assert any("timed out" in n.message and n.level == "warn" for n in f.of(Notice))


def test_settings_change_applies_to_next_dictation():
    f = Fakes()
    e = f.engine()
    e.process(b"WAV")
    e.settings.cleanup = True  # what pressing "c" does
    d = e.process(b"WAV")
    assert len(f.cleanup_calls) == 1 and d.text == "Hello world."


def test_transcription_error_notifies_and_returns_none():
    f = Fakes(transcribe_error=TranscriptionError("HTTP 429: busy", 429))
    assert f.engine().process(b"WAV") is None
    assert f.inserted == [] and "error" in f.sounds
    assert any(n.level == "error" and "429" in n.message for n in f.of(Notice))
    assert f.of(PhaseChanged)[-1].phase is Phase.IDLE


def test_empty_transcript_is_not_inserted():
    f = Fakes(text="")
    assert f.engine().process(b"WAV") is None
    assert f.inserted == []


def test_insert_failure_still_reports_dictation():
    f = Fakes(insert_error=RuntimeError("no accessibility"))
    d = f.engine().process(b"WAV")
    assert d is not None and not d.inserted
    assert any("no accessibility" in n.message for n in f.of(Notice))


def test_transcribe_mode_does_not_insert():
    f = Fakes()
    d = f.engine().process(b"MP3", audio_format="mp3", insert=False)
    assert d.text == "um hello world" and not d.inserted and f.inserted == []
    assert f.transcribe_calls[0]["audio_format"] == "mp3"


def test_toggle_records_then_processes_on_worker():
    f = Fakes()
    e = f.engine()
    e.start_worker()
    e.toggle()
    assert e.recording and isinstance(f.events[0], RecordingStarted)
    e.toggle()
    e.wait_idle()
    assert not e.recording
    assert f.of(RecordingStopped)[0].accepted
    assert f.of(Dictation)[0].seconds == 1.5
    assert f.sounds[:2] == ["start", "stop"]


def test_too_short_recording_is_discarded():
    f = Fakes()
    e = f.engine(recorder=FakeRecorder(seconds=0.1))
    e.start_worker()
    e.toggle()
    e.toggle()
    e.wait_idle()
    assert f.of(RecordingStopped) == [RecordingStopped(0.1, False)]
    assert f.transcribe_calls == []


def test_recordings_are_processed_in_order():
    f = Fakes()
    gate = threading.Event()
    texts = iter(["first", "second"])

    def slow_transcribe(audio, **kw):
        gate.wait(2)
        return Result(next(texts), {})

    f.transcribe = slow_transcribe
    e = f.engine()
    e.start_worker()
    e.toggle()
    e.toggle()  # first recording queued, worker blocked
    e.toggle()
    e.toggle()  # second queued while the first is still busy
    gate.set()
    e.wait_idle()
    assert [t for t, _ in f.inserted] == ["first", "second"]


def test_missing_device_warns_and_uses_default():
    f = Fakes()
    e = f.engine(device="USB Mic")
    e.start_recording()
    assert e.recording
    assert any("USB Mic" in n.message and n.level == "warn" for n in f.of(Notice))


def test_mic_failure_reports_error():
    class Broken(FakeRecorder):
        def start(self):
            raise RuntimeError("permission denied")

    f = Fakes()
    e = f.engine(recorder=Broken())
    e.start_recording()
    assert not e.recording and "error" in f.sounds
    assert not f.of(RecordingStarted)


def test_worker_survives_unexpected_exception():
    f = Fakes()
    errors = iter([ValueError("boom"), None])

    def flaky(audio, **kw):
        err = next(errors)
        if err:
            raise err
        return Result("ok", {})

    f.transcribe = flaky
    e = f.engine()
    e.start_worker()
    for _ in range(2):
        e.toggle()
        e.toggle()
    e.wait_idle()
    assert any("boom" in n.message for n in f.of(Notice))
    assert f.inserted == [("ok", "paste")]


def test_hold_mode_wires_press_and_release():
    f = Fakes()
    made = {}

    def factory(spec, on_activate, on_deactivate=None):
        made.update(spec=spec, on=on_activate, off=on_deactivate)

        class L:
            def start(self):
                pass
        return L()

    e = f.engine(mode="hold", hotkey="<f13>")
    e._listener_factory = factory
    e.start()
    assert made["spec"] == "<f13>"
    made["on"]()
    assert e.recording
    made["off"]()
    e.wait_idle()
    assert not e.recording and f.of(Dictation)


def test_settings_from_args_ignores_missing_fields():
    ns = argparse.Namespace(model="m", cleanup=True, unrelated=1)
    s = Settings.from_args(ns, ["kt"])
    assert s.model == "m" and s.cleanup and s.keyterms == ["kt"] and s.mode == "toggle"


# ---------------------------------------------------------------- permissions


def test_missing_accessibility_copies_and_warns():
    from whisperer.permissions import NeedsPermission

    f = Fakes(insert_error=NeedsPermission("accessibility", "Copied to the clipboard, press ⌘V."))
    d = f.engine().process(b"WAV")
    assert d is not None and not d.inserted
    notes = f.of(Notice)
    assert notes[-1].level == "warn" and "⌘V" in notes[-1].message
    assert "error" not in f.sounds  # it's a heads-up, not a failure


def test_default_insert_copies_instead_of_pasting_without_accessibility(monkeypatch):
    import pytest as _pytest

    from whisperer import engine, permissions, typer
    from whisperer.permissions import NeedsPermission

    copied, pasted = [], []
    monkeypatch.setattr(permissions, "accessibility", lambda prompt=False: False)
    monkeypatch.setattr(typer, "copy_to_clipboard", copied.append)
    monkeypatch.setattr(typer, "insert_text", lambda text, method: pasted.append(text))
    with _pytest.raises(NeedsPermission) as err:
        engine._default_insert("Hei.", "paste")
    assert copied == ["Hei."] and pasted == []
    assert "TestTerm" in str(err.value)

    monkeypatch.setattr(permissions, "accessibility", lambda prompt=False: True)
    engine._default_insert("Moi.", "paste")
    assert pasted == ["Moi."]


def test_pure_silence_is_not_sent_for_transcription():
    class SilentRecorder(FakeRecorder):
        peak = 0

    f = Fakes()
    e = f.engine(recorder=SilentRecorder())
    e.start_worker()
    e.toggle()
    e.toggle()
    e.wait_idle()
    assert f.transcribe_calls == []
    assert any("pure silence" in n.message and "TestTerm" in n.message for n in f.of(Notice))


def test_quiet_but_real_audio_is_transcribed():
    class QuietRecorder(FakeRecorder):
        peak = 3  # room noise, not a permission problem

    f = Fakes()
    e = f.engine(recorder=QuietRecorder())
    e.start_worker()
    e.toggle()
    e.toggle()
    e.wait_idle()
    assert len(f.transcribe_calls) == 1


def test_cancel_while_recording_discards_it():
    f = Fakes()
    rec = FakeRecorder()
    e = f.engine(recorder=rec)
    e.start_worker()
    e.start_recording()
    assert e.cancel() is True
    assert not rec.recording and f.transcribe_calls == [] and f.inserted == []
    assert f.of(PhaseChanged)[-1].phase is Phase.IDLE
    assert e.cancel() is False  # nothing left to stop


def test_cancel_during_slow_transcription_drops_result_and_frees_worker():
    f = Fakes()
    release, started = threading.Event(), threading.Event()
    calls = []

    def slow_then_fast(audio, **kw):
        calls.append(audio)
        if len(calls) == 1:  # first request hangs, like an endpoint that never answers
            started.set()
            release.wait(5)
            return Result("stale text", {"cost": 0.001})
        return Result("fresh text", {"cost": 0.001})

    e = f.engine()
    e._transcribe = slow_then_fast
    e.start_worker()
    e._jobs.put((b"WAV1", 2.0))
    assert started.wait(2)
    old = e._worker
    assert e.cancel() is True
    e._jobs.put((b"WAV2", 2.0))  # the next dictation runs at once on a new worker
    e.wait_idle()
    assert f.inserted == [("fresh text", "paste")]
    release.set()  # the abandoned request finally returns: nothing inserted or emitted
    old.join(2)
    assert not old.is_alive()  # the abandoned worker exits instead of taking more jobs
    assert f.inserted == [("fresh text", "paste")]
    assert [d.text for d in f.of(Dictation)] == ["fresh text"]


def test_keyterms_switch_off_sends_none_anywhere():
    f = Fakes()
    f.engine(keyterms=["Kvasir"], use_keyterms=False, cleanup=True).process(b"WAV", seconds=1.0)
    assert f.transcribe_calls[0]["keyterms"] == [] and f.cleanup_calls[0]["keyterms"] == []
    f = Fakes()
    f.engine(keyterms=["Kvasir"], cleanup=True).process(b"WAV", seconds=1.0)
    assert f.transcribe_calls[0]["keyterms"] == ["Kvasir"] and f.cleanup_calls[0]["keyterms"] == ["Kvasir"]


def test_warns_when_model_rejects_keyterms():
    f = Fakes()
    f.transcribe = lambda audio, **kw: Result("hello", {}, keyterms_dropped=True)
    d = f.engine(keyterms=["Kvasir"]).process(b"WAV", seconds=1.0)
    assert d.text == "hello"
    warn = [n for n in f.of(Notice) if n.level == "warn"]
    assert len(warn) == 1 and "doesn't accept key terms" in warn[0].message and "off" in warn[0].message
