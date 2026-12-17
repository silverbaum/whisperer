"""Engine tests with a fake recorder, transcriber, cleanup and inserter."""

import argparse
import threading

import pytest

from whisperer.audio import encode_wav
from whisperer.engine import (Dictation, Engine, Notice, Phase, PhaseChanged, RecordingStarted,
                              RecordingStopped, Settings)
from whisperer.openrouter import Result, TranscriptionError


def wav(seconds=0.2, freq=440.0):
    """A real 16 kHz mono WAV, so the engine encodes it like a recording."""
    import numpy as np
    s = np.arange(int(16000 * seconds)) / 16000
    return encode_wav((np.sin(2 * np.pi * freq * s) * 8000).astype(np.int16), 16000)


CLIP = wav()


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
        return CLIP, self.seconds


class Fakes:
    def __init__(self, text="um hello world", cost=0.001, transcribe_error=None,
                 cleanup_result=("Hello world.", None), cleanup_cost=0.0002, insert_error=None):
        self.events, self.inserted, self.copied, self.sounds = [], [], [], []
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
                      cleanup=self.cleanup, insert=self.insert, copy=self.copied.append,
                      recorder=recorder or FakeRecorder(),
                      resolve_device=lambda spec: None,
                      sound=lambda name, enabled: self.sounds.append(name) if enabled else None)

    def of(self, kind):
        return [e for e in self.events if isinstance(e, kind)]


def test_plain_dictation_inserts_raw_text():
    f = Fakes()
    d = f.engine().process(CLIP, seconds=2.0)
    assert d.text == "um hello world" and d.inserted and d.cleanup_model is None
    assert f.transcribe_calls[0]["audio_format"] == "flac"  # the default upload
    assert f.of(Notice) == []
    assert f.inserted == [("um hello world", "paste")]
    assert f.cleanup_calls == []
    assert [e.phase for e in f.of(PhaseChanged)] == [Phase.TRANSCRIBING, Phase.IDLE]
    assert d.cost == pytest.approx(0.001)


def test_cleanup_applies_text_and_sums_cost():
    f = Fakes()
    e = f.engine(cleanup=True, cleanup_reasoning="low", keyterms=["Unisport"], trailing_space=True)
    d = e.process(CLIP)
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
    f.engine(cleanup=True, cleanup_guide=enabled, cleanup_guide_text=text).process(CLIP)
    assert f.cleanup_calls[0]["guide"] == (DEFAULT_GUIDE if sent == "builtin" else sent)


def test_cleanup_problem_falls_back_with_warning():
    f = Fakes(cleanup_result=("um hello world", "timed out after 6s"))
    d = f.engine(cleanup=True).process(CLIP)
    assert d.text == "um hello world"
    assert any("timed out" in n.message and n.level == "warn" for n in f.of(Notice))


def test_settings_change_applies_to_next_dictation():
    f = Fakes()
    e = f.engine()
    e.process(CLIP)
    e.settings.cleanup = True  # what pressing "c" does
    d = e.process(CLIP)
    assert len(f.cleanup_calls) == 1 and d.text == "Hello world."


def test_transcription_error_notifies_and_returns_none():
    f = Fakes(transcribe_error=TranscriptionError("HTTP 429: busy", 429))
    assert f.engine().process(CLIP) is None
    assert f.inserted == [] and "error" in f.sounds
    assert any(n.level == "error" and "429" in n.message for n in f.of(Notice))
    assert f.of(PhaseChanged)[-1].phase is Phase.IDLE


def test_empty_transcript_is_not_inserted():
    f = Fakes(text="")
    assert f.engine().process(CLIP) is None
    assert f.inserted == []


def test_insert_failure_still_reports_dictation():
    f = Fakes(insert_error=RuntimeError("no accessibility"))
    d = f.engine().process(CLIP)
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
    made["on"]()  # the hotkey only posts to the audio thread
    e.wait_idle()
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
    d = f.engine().process(CLIP)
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
    assert not e.recording  # at once, before the stream is actually stopped
    e.wait_idle()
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
    e.enqueue(wav(freq=440), 2.0)
    assert started.wait(2)
    old = e._worker
    assert e.cancel() is True
    e.enqueue(wav(freq=660), 2.0)  # the next dictation runs at once on a new worker
    e.wait_idle()
    assert f.inserted == [("fresh text", "paste")]
    release.set()  # the abandoned request finally returns: nothing inserted or emitted
    old.join(2)
    assert not old.is_alive()  # the abandoned worker exits instead of taking more jobs
    assert f.inserted == [("fresh text", "paste")]
    assert [d.text for d in f.of(Dictation)] == ["fresh text"]


def test_keyterms_switch_off_sends_none_anywhere():
    f = Fakes()
    f.engine(keyterms=["Kvasir"], use_keyterms=False, cleanup=True).process(CLIP, seconds=1.0)
    assert f.transcribe_calls[0]["keyterms"] == [] and f.cleanup_calls[0]["keyterms"] == []
    f = Fakes()
    f.engine(keyterms=["Kvasir"], cleanup=True).process(CLIP, seconds=1.0)
    assert f.transcribe_calls[0]["keyterms"] == ["Kvasir"] and f.cleanup_calls[0]["keyterms"] == ["Kvasir"]


@pytest.mark.parametrize("policy", ["zdr", "deny", "any"])
def test_data_policy_reaches_both_requests(policy):
    f = Fakes()
    f.engine(data_policy=policy, cleanup=True).process(CLIP, seconds=1.0)
    assert f.transcribe_calls[0]["data_policy"] == f.cleanup_calls[0]["data_policy"] == policy


def test_warns_when_model_rejects_keyterms():
    f = Fakes()
    f.transcribe = lambda audio, **kw: Result("hello", {}, keyterms_dropped=True)
    d = f.engine(keyterms=["Kvasir"]).process(CLIP, seconds=1.0)
    assert d.text == "hello"
    warn = [n for n in f.of(Notice) if n.level == "warn"]
    assert len(warn) == 1 and "doesn't accept key terms" in warn[0].message and "off" in warn[0].message


# ---------------------------------------------------------------- optional steps never lose text

def test_cleanup_that_raises_still_inserts_raw_text():
    f = Fakes()

    def boom(text, *, usage, **kw):
        raise ValueError("bad routing")
    f.cleanup = boom
    d = f.engine(cleanup=True).process(CLIP, seconds=1.0)
    assert f.inserted == [("um hello world", "paste")] and d.text == "um hello world"
    assert any("cleanup failed unexpectedly" in n.message for n in f.of(Notice))


def test_unwritable_save_dir_still_inserts(tmp_path):
    blocker = tmp_path / "not-a-dir"
    blocker.write_text("x")
    f = Fakes()
    f.engine(save_dir=blocker / "clips").process(CLIP, seconds=1.0)
    assert f.inserted == [("um hello world", "paste")]
    assert any("could not save the recording" in n.message for n in f.of(Notice))


def test_failed_transcription_keeps_the_audio():
    import stat

    from whisperer.engine import failed_dir
    f = Fakes(transcribe_error=TranscriptionError("HTTP 500: boom", 500))
    assert f.engine().process(CLIP, seconds=1.0) is None
    saved = list(failed_dir().glob("*.wav"))
    assert len(saved) == 1 and saved[0].read_bytes() == CLIP
    assert stat.S_IMODE(saved[0].stat().st_mode) == 0o600
    assert str(saved[0]) in [n for n in f.of(Notice) if n.level == "error"][0].message


def test_save_dir_keeps_the_clip_even_when_transcription_fails(tmp_path):
    f = Fakes(transcribe_error=TranscriptionError("timeout"))
    f.engine(save_dir=tmp_path / "clips").process(CLIP, seconds=1.0)
    assert len(list((tmp_path / "clips").glob("*.wav"))) == 1
    assert not (tmp_path / "data" / "failed").exists()  # already kept in save_dir


def test_settings_changed_mid_dictation_apply_from_the_next_one():
    f = Fakes()
    e = f.engine(keyterms=["Kvasir"])

    def transcribe(audio, **kw):
        e.settings.model = "other/model"  # the UI changes the model while we wait
        e.settings.keyterms.append("Later")
        f.transcribe_calls.append(kw)
        return Result("hello", {"cost": 0.0})
    e._transcribe = transcribe
    d = e.process(CLIP, seconds=1.0)
    assert d.model == "stt/model" and f.transcribe_calls[0]["keyterms"] == ["Kvasir"]


def test_pure_silence_returns_the_ui_to_idle():
    f = Fakes()
    rec = FakeRecorder()
    rec.peak = 0
    e = f.engine(recorder=rec, sounds=False)
    e.start_recording()
    e.stop_recording()
    assert f.of(PhaseChanged)[-1].phase is Phase.IDLE and f.transcribe_calls == []


def test_job_queued_before_a_cancel_is_dropped_even_if_already_taken():
    f = Fakes()
    e = f.engine()
    e._jobs.put((CLIP, 1.0, e._epoch - 1, 0.0))  # as if cancel() ran right after the worker took it
    e.start_worker()
    e.wait_idle()
    assert f.transcribe_calls == [] and f.inserted == []


def test_shutdown_drops_queued_work():
    f = Fakes()
    e = f.engine()
    e.enqueue(CLIP, 1.0)
    e.shutdown()
    e.start_worker()
    e.wait_idle()
    assert f.inserted == []


def test_save_clip_never_overwrites_and_is_private(tmp_path):
    import stat

    from whisperer.engine import save_clip
    paths = {save_clip(tmp_path / "c", b"a"), save_clip(tmp_path / "c", b"b"), save_clip(tmp_path / "c", b"c")}
    assert len(paths) == 3
    assert all(stat.S_IMODE(p.stat().st_mode) == 0o600 for p in paths)
    assert stat.S_IMODE((tmp_path / "c").stat().st_mode) == 0o700


# ---------------------------------------------------------------- timings

def test_dictation_records_stage_timings_outcome_and_providers():
    from whisperer.engine import timing_text
    f = Fakes()
    f.transcribe = lambda audio, **kw: Result("um hello world", {"cost": 0.001}, provider="Azure")

    def cleanup(text, *, usage, **kw):
        usage.update(cost=0.0002, provider="DeepInfra")
        return "Hello world.", None
    f.cleanup = cleanup
    d = f.engine(cleanup=True).process(CLIP, seconds=1.0, queued_at=__import__("time").monotonic() - 0.5)
    assert d.queue_s >= 0.5 and d.stt_s >= 0 and d.cleanup_s >= 0 and d.insert_s >= 0
    assert d.total_s >= d.queue_s + d.stt_s
    assert d.cleanup_outcome == "changed" and d.stt_provider == "Azure" and d.cleanup_provider == "DeepInfra"
    assert timing_text(d).startswith(f"{d.total_s:.2f} s (queue")


@pytest.mark.parametrize("result, outcome", [
    (("um hello world", None), "unchanged"),
    (("um hello world", "timed out after 6s"), "fallback: timed out after 6s"),
])
def test_cleanup_outcome(result, outcome):
    f = Fakes(cleanup_result=result)
    assert f.engine(cleanup=True).process(CLIP, seconds=1.0).cleanup_outcome == outcome


def test_no_cleanup_means_no_cleanup_timing():
    d = Fakes().engine().process(CLIP, seconds=1.0)
    assert d.cleanup_s is None and d.cleanup_outcome is None and d.queue_s is None


class HangingRecorder(FakeRecorder):
    """stop() blocks like Pa_StopStream deadlocked in CoreAudio."""

    def __init__(self):
        super().__init__()
        self.release = threading.Event()
        self.abandoned = False

    def stop(self):
        self.release.wait(10)
        return super().stop()

    def abandon(self):
        self.abandoned = True


def stuck_engine(monkeypatch):
    from whisperer import engine
    monkeypatch.setattr(engine, "STOP_DEADLINE", 0.1)
    f = Fakes()
    rec = HangingRecorder()
    e = f.engine(recorder=rec)
    e.start_worker()
    return f, rec, e


def test_hung_stop_is_reported_and_releases_the_caller(monkeypatch):
    f, rec, e = stuck_engine(monkeypatch)
    e.start_recording()
    e.stop_recording()  # returns once the deadline passes
    assert e.audio_stuck and not e.recording and rec.abandoned
    assert any("stuck while stopping" in n.message and n.level == "error" for n in f.of(Notice))
    assert f.of(PhaseChanged)[-1].phase is Phase.IDLE
    e.toggle()  # further presses explain instead of queueing behind the stuck call
    assert f.of(Notice)[-1].message.startswith("Recording is unavailable")
    e.shutdown()  # doesn't hang either
    rec.release.set()


def test_cancel_during_hung_stop_does_not_block(monkeypatch):
    f, rec, e = stuck_engine(monkeypatch)
    monkeypatch.setattr("whisperer.engine.STOP_DEADLINE", 5.0)
    e.start_recording()
    e._post(e._toggle)  # what the hotkey does: post and return
    import time
    t = time.monotonic()
    e.cancel()  # Esc while the stop hangs
    assert time.monotonic() - t < 0.5
    rec.release.set()
    e.wait_idle()
    assert not e.audio_stuck and f.inserted == []


def test_hotkey_callbacks_never_block(monkeypatch):
    f, rec, e = stuck_engine(monkeypatch)
    made = {}

    def factory(spec, on_activate, on_deactivate=None):
        made["on"] = on_activate

        class L:
            def start(self):
                pass
        return L()

    e._listener_factory = factory
    e.start()
    made["on"]()
    e.wait_idle()
    import time
    t = time.monotonic()
    made["on"]()  # stop: hangs on the audio thread, not here
    assert time.monotonic() - t < 0.05
    rec.release.set()
    e.wait_idle()


def test_failing_stop_reports_and_leaves_engine_usable():
    class Flaky(FakeRecorder):
        fail = True

        def stop(self):
            self.recording = False
            if self.fail:
                self.fail = False
                raise RuntimeError("device vanished")
            return super().stop()

    f = Fakes()
    e = f.engine(recorder=Flaky())
    e.start_worker()
    e.toggle()
    e.toggle()
    assert any("device vanished" in n.message for n in f.of(Notice)) and not e.recording
    e.toggle()
    e.toggle()
    e.wait_idle()
    assert f.inserted


def test_hotkey_listener_survives_a_raising_callback():
    from whisperer.hotkey import ComboListener
    calls = []

    def boom():
        calls.append(1)
        raise RuntimeError("boom")

    ComboListener._run(boom)  # logged, not raised into pynput
    assert calls == [1]


def test_cancel_during_slow_start_discards_cleanly():
    class SlowStartRecorder(FakeRecorder):
        def __init__(self):
            super().__init__()
            self.entered = threading.Event()
            self.release = threading.Event()
            self.stops = 0

        def start(self):
            self.entered.set()
            self.release.wait(5)
            self.recording = True

        def stop(self):
            self.stops += 1
            return super().stop()

    f = Fakes()
    rec = SlowStartRecorder()
    e = f.engine(recorder=rec, sounds=False)
    e.start_worker()
    e._post(e._start_recording)
    assert rec.entered.wait(2)
    assert e.cancel() is True
    rec.release.set()
    e.wait_idle()
    assert not rec.recording and not e.recording and rec.stops == 1
    assert f.of(RecordingStarted) == []
    assert f.of(PhaseChanged)[-1].phase is Phase.IDLE


def test_max_record_seconds_auto_stops_and_transcribes():
    import time

    f = Fakes()
    e = f.engine(max_record_seconds=0.05, sounds=False)
    e.start_worker()
    e.start_recording()
    deadline = time.monotonic() + 2.0
    while e.recording and time.monotonic() < deadline:
        time.sleep(0.01)
    e.wait_idle()
    assert not e.recording
    assert any("recording limit" in n.message and n.level == "warn" for n in f.of(Notice))
    assert f.inserted == [("um hello world", "paste")]


def test_enqueue_reemits_phase_with_queued_count():
    f = Fakes()
    started, release = threading.Event(), threading.Event()

    def slow(audio, **kw):
        started.set()
        release.wait(2)
        return Result("ok", {})

    f.transcribe = slow
    e = f.engine(sounds=False)
    e.start_worker()
    e.enqueue(CLIP, 1.0)
    assert started.wait(2)
    e.enqueue(CLIP, 1.0)
    assert any(p.phase is Phase.TRANSCRIBING and p.queued == 1 for p in f.of(PhaseChanged))
    release.set()
    e.wait_idle()


def test_retry_last_failed_copies_instead_of_inserting(capsys):
    from whisperer.plain import PlainUI

    f = Fakes(text="fix", transcribe_error=TranscriptionError("HTTP 503: down", 503))
    e = f.engine(insert="type", sounds=False)
    e.start_worker()
    assert e.process(CLIP, seconds=1.2) is None
    assert e.last_failed is not None and e.last_failed[0].exists()
    err_notice = [n for n in f.of(Notice) if n.level == "error"][0]
    # Engine itself stays free of dashboard shortcuts (--plain and transcribe must not show shift+r).
    assert err_notice.retryable is True and "shift+r" not in err_notice.message
    ui = PlainUI()
    ui.handle(err_notice)
    assert "shift+r" not in capsys.readouterr().err

    f.transcribe_error = None
    assert e.retry_last_failed() is True
    e.wait_idle()
    # Retried transcript is copied to the clipboard, never typed/pasted into the dashboard.
    assert f.inserted == [] and f.copied == ["fix"]
    assert any("copied to the clipboard" in n.message for n in f.of(Notice))
    assert e.last_failed is None
    assert e.retry_last_failed() is False


def test_last_failed_survives_other_dictations_and_cancelled_retry():
    f = Fakes(transcribe_error=TranscriptionError("HTTP 503: down", 503))
    e = f.engine(sounds=False)
    e.start_worker()
    assert e.process(CLIP, seconds=1.0) is None
    failed_clip = e.last_failed
    assert failed_clip is not None

    # A subsequent successful normal dictation must NOT wipe out last_failed.
    f.transcribe_error = None
    assert e.process(CLIP, seconds=1.0) is not None
    assert e.last_failed == failed_clip

    # Cancelling a retry mid-flight must NOT wipe out last_failed either.
    started, release = threading.Event(), threading.Event()

    def slow(audio, **kw):
        started.set()
        release.wait(5)
        return Result("late", {})

    orig_transcribe = e._transcribe
    e._transcribe = slow
    assert e.retry_last_failed() is True
    assert started.wait(2)
    assert e.cancel() is True
    release.set()
    assert e.last_failed == failed_clip

    # Once that same failed clip succeeds, last_failed is cleared.
    e._transcribe = orig_transcribe
    assert e.retry_last_failed() is True
    e.wait_idle()
    assert f.copied == ["um hello world"]
    assert e.last_failed is None


def test_repeated_failed_retries_reuse_file_instead_of_piling_up():
    from whisperer.engine import failed_dir

    f = Fakes(transcribe_error=TranscriptionError("HTTP 503: down", 503))
    e = f.engine(sounds=False)
    e.start_worker()
    assert e.process(CLIP, seconds=1.0) is None
    first_path = e.last_failed[0]
    assert list(failed_dir().glob("*.wav")) == [first_path]

    for _ in range(2):
        assert e.retry_last_failed() is True
        e.wait_idle()
        assert e.last_failed is not None and e.last_failed[0] == first_path
    assert list(failed_dir().glob("*.wav")) == [first_path]


def test_stt_timeout_scales_with_duration():
    from whisperer.openrouter import stt_timeout

    assert stt_timeout(0.0) == 120.0
    assert stt_timeout(10.0) == 30.0
    assert stt_timeout(300.0) == 120.0
    f = Fakes()
    f.engine().process(CLIP, seconds=10.0)
    assert f.transcribe_calls[0]["timeout"] == 30.0


def test_combo_listener_exact_modifiers_fast_press_and_dropped_keyup_recovery(monkeypatch):
    import sys

    from pynput import keyboard

    from whisperer.hotkey import ComboListener

    events = []
    ev_mods: set = set()
    c = ComboListener(
        "<ctrl>+<alt>+<space>",
        on_activate=lambda: events.append("on"),
        on_deactivate=lambda: events.append("off"),
        event_modifiers=lambda: set(ev_mods),
    )

    # Extra modifier (Shift) must not trigger Ctrl+Alt+Space.
    ev_mods = {keyboard.Key.ctrl, keyboard.Key.alt, keyboard.Key.shift}
    c._press(keyboard.Key.space)
    assert events == []
    c._release(keyboard.Key.space)

    # Exact modifiers on the event itself trigger cleanly, even with no prior FlagsChanged
    # (fast press / macro where modifiers were already released before Python ran).
    ev_mods = {keyboard.Key.ctrl, keyboard.Key.alt}
    c._press(keyboard.Key.space)
    assert events == ["on"]

    # Simulate dropped key-ups (sleep / Secure Input): next event carries only Ctrl.
    ev_mods = {keyboard.Key.ctrl}
    c._press(keyboard.Key.ctrl)
    assert events == ["on", "off"]
    ev_mods = {keyboard.Key.ctrl, keyboard.Key.alt}
    c._press(keyboard.Key.alt)
    assert events == ["on", "off"]

    # Now pressing Space with Ctrl+Alt activates again.
    c._press(keyboard.Key.space)
    assert events == ["on", "off", "on"]
    c._release(keyboard.Key.space)
    assert events == ["on", "off", "on", "off"]

    if sys.platform == "darwin":
        import Quartz

        fast_hits = []
        c2 = ComboListener("<ctrl>+<alt>+<space>", on_activate=lambda: fast_hits.append("hit"))
        # Stays listen-only (no Accessibility-requiring intercept tap).
        assert c2._listener._intercept is None and not c2._listener.suppress
        # Feed a KeyDown(space) whose CGEvent flags carry Ctrl+Alt even though no real
        # modifiers are currently held on the machine.
        monkeypatch.setattr(Quartz, "CGEventGetFlags", lambda _ev: 0x00040000 | 0x00080000)
        monkeypatch.setattr(c2._listener, "_event_to_key", lambda _ev: keyboard.Key.space)
        c2._listener._handle_message(None, Quartz.kCGEventKeyDown, object(), None, False)
        assert fast_hits == ["hit"]
        assert c2._listener.event_flags is None  # cleared after dispatch
