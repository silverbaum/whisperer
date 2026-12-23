import argparse
import datetime
import os
import signal
import sys
import threading

import numpy as np
import pytest

from whisperer import config, credentials, openrouter, permissions
from whisperer.meeting import capture, cli as mcli, speakers, store, summary, voices
from whisperer.meeting import cleanup as tcleanup
from whisperer.meeting.chunker import Chunk
from whisperer.meeting.pipeline import Pipeline

WHEN = datetime.datetime(2026, 12, 21, 10, 0, 0)


def _fake_chat(messages, **kw):
    if "clean up a raw meeting transcript" in messages[0]["content"]:
        body = messages[1]["content"].split("<transcript>\n", 1)[1].split("\n</transcript>", 1)[0]
        return "<clean>" + body.replace("hello there", "Hello there.") + "</clean>", {"cost": 0.003}
    if "mapping" in messages[0]["content"]:
        return '{"mapping": {"c1:0": "G1"}}', {"cost": 0.001}
    return "# Budget and hiring\n\n## Summary\nok\n", {"cost": 0.002}


def _stt(calls=None):
    def fake(audio, **kw):
        if calls is not None:
            calls.append(audio)
        return openrouter.DiarizedResult([openrouter.Segment(0.0, 1.0, 0, "hello there")], {"cost": 0.01}, False)
    return fake


def _deps(calls=None):
    return dict(
        pipeline_factory=lambda m, **kw: Pipeline(m, transcribe=_stt(calls), **kw),
        reconcile=lambda chunks, **kw: speakers.reconcile(chunks, chat=_fake_chat, **kw),
        summarize=lambda t, **kw: summary.summarize(t, chat=_fake_chat, **kw),
        clean=lambda t, **kw: tcleanup.clean_transcript(t, chat=_fake_chat, **kw),
    )


@pytest.fixture(autouse=True)
def env(monkeypatch):
    monkeypatch.setattr(capture, "available", lambda: True)
    monkeypatch.setattr(permissions, "screen_recording", lambda: True)
    monkeypatch.setattr(permissions, "microphone", lambda: True)
    monkeypatch.setattr(openrouter, "summary_model_warning", lambda *a, **k: None)
    monkeypatch.setattr(openrouter, "meeting_model_problem", lambda *a, **k: None)
    monkeypatch.setattr(credentials, "get_api_key", lambda: "k")

    def no_roll_call(*a, **k):  # most tests here are about the fallback, matching by text
        raise openrouter.TranscriptionError("no roll call in this test")

    monkeypatch.setattr(voices, "match", no_roll_call)


class FakeCapture:
    mic_uid = None

    def __init__(self, on_buffer, mic_uid=None):
        self.on_buffer, self.sent = on_buffer, False
        FakeCapture.mic_uid = mic_uid
        self.stop_event = FakeCapture.stop_event

    def start(self):
        pass

    def pump(self, seconds):
        if not self.sent:
            self.sent = True
            self.on_buffer("system", np.full(16000, 0.1, np.float32), 0.0)
            self.stop_event.set()

    def stop(self):
        pass


def _runner(out, **over):
    FakeCapture.stop_event = threading.Event()
    return mcli.Runner(capture_factory=FakeCapture, play=lambda *a: None, out=out.append, **{**_deps(), **over})


def test_meeting_run_flow(monkeypatch):
    out = []
    monkeypatch.setattr(mcli, "STATUS_EVERY_S", 0.0)
    r = _runner(out)
    assert r.run("Sync", FakeCapture.stop_event) == 0
    (m,) = store.list_meetings()
    assert m.title == "Sync" and m.summary_status == "ok" and m.ended
    assert "Hello there." in m.transcript_path().read_text() and m.cleanup_status == "ok"
    assert m.summary_path().read_text().startswith("## Summary")
    assert m.speakers == {"c1:0": "Speaker 1"}
    assert m.cost_summary == pytest.approx(0.003) and m.cost_stt == 0.01  # merge 0.001 + summary 0.002
    text = "\n".join(out)
    assert "recording " in text and f"saved to {m.path}" in text


def test_meeting_refuses_without_screen_recording(monkeypatch):
    monkeypatch.setattr(permissions, "screen_recording", lambda: False)
    out = []
    assert _runner(out).run(None, threading.Event()) == 1
    assert "Screen & System Audio Recording" in "\n".join(out)
    assert store.list_meetings() == []


def test_meeting_refuses_old_macos_and_missing_key(monkeypatch):
    out = []
    monkeypatch.setattr(capture, "available", lambda: False)
    assert _runner(out).run(None, threading.Event()) == 1 and "macOS 15" in out[0]
    monkeypatch.setattr(capture, "available", lambda: True)
    monkeypatch.setattr(credentials, "get_api_key", lambda: None)
    assert _runner(out).run(None, threading.Event()) == 1 and "API key" in out[-1]


def test_meeting_refuses_without_diarization(monkeypatch):
    monkeypatch.setattr(openrouter, "meeting_model_problem", lambda *a, **k: "no ZDR endpoint diarizes")
    out = []
    assert _runner(out).run(None, threading.Event()) == 1
    assert "no ZDR endpoint" in out[0]
    assert store.list_meetings() == []


def test_meeting_lock_contention():
    from whisperer.cli import _lock

    held = _lock("meeting.lock")
    try:
        out = []
        assert _runner(out).run(None, threading.Event()) == 1
        assert "another meeting is already running" in out
        assert store.list_meetings() == []
    finally:
        held.close()


def test_capture_start_failure_removes_empty_meeting():
    class Broken(FakeCapture):
        def start(self):
            raise capture.CaptureError("denied")

    out = []
    r = _runner(out)
    r._capture_factory = Broken
    assert r.run(None, threading.Event()) == 1
    assert "denied" in "\n".join(out) and store.list_meetings() == []


def _crashed_meeting():
    """chunk1 done (with segments), chunk2 failed with audio, chunk3 pending with no part."""
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    for i in (1, 2):
        store.save_chunk(m, Chunk(i, (i - 1) * 10.0, np.full(16000, 0.1, np.float32)))
    store.save_chunk(m, Chunk(3, 20.0, np.full(16000, 0.1, np.float32)))
    m.chunk_path(3).unlink()
    m.chunks[0].status = "done"
    m.chunks[0].segments = [{"start": 0.0, "end": 1.0, "speaker": 0, "text": "first chunk"}]
    m.chunks[1].status, m.chunks[1].error = "failed", "HTTP 402"
    store.save_meta(m)
    return store.load_meta(m.path)  # as after a restart


def test_finalize_retries_only_failed_and_missing_chunks():
    m = _crashed_meeting()
    calls, out = [], []
    rc = mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", api_key="k",
                       out=out.append, **_deps(calls))
    assert len(calls) == 1  # chunk 2 re-sent; chunk 1 was done; chunk 3 has no audio
    again = store.load_meta(m.path)
    assert [c.status for c in again.chunks] == ["done", "done", "failed"]
    assert "unreadable" in again.chunks[2].error and rc == 1
    assert any("chunk 3" in line for line in out)
    transcript = m.transcript_path().read_text()
    assert "first chunk" in transcript and "hello there" in transcript
    assert "00:10" in transcript or "Speaker" in transcript
    assert m.summary_path().exists() and again.summary_status == "ok"
    assert set(again.speakers) == {"c1:0", "c2:0"}


def test_finalize_reports_failed_speaker_merge():
    m = _crashed_meeting()
    m.chunks[1].status = "done"
    m.chunks[2].status = "done"
    out = []

    def bad(chunks, **kw):
        return {(1, 0): "Speaker c1-1"}, False, {}

    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=out.append,
                  **{**_deps(), "reconcile": bad})
    assert "speaker merge failed; kept per-chunk labels" in out
    assert m.speakers == {"c1:0": "Speaker c1-1"}


def test_finalize_summary_failure_is_recorded():
    m = _crashed_meeting()
    m.chunks[1].status = m.chunks[2].status = "done"
    out = []

    def boom(t, **kw):
        raise openrouter.TranscriptionError("HTTP 500")

    assert mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=out.append,
                         **{**_deps(), "summarize": boom}) == 1
    assert store.load_meta(m.path).summary_status == "failed: HTTP 500"
    assert any("summary failed" in line for line in out)


def _args(action="list", n=None, **kw):
    return argparse.Namespace(action=action, n=n, **kw)


def test_meetings_finalize_on_reloaded_meeting():
    m = _crashed_meeting()
    out = []
    assert mcli.cmd_meetings(_args("finalize", "1"), out=out.append, **_deps()) == 1
    assert "first chunk" in m.transcript_path().read_text()
    assert f"saved to {m.path}" in out


def test_summarize_only_does_not_reconcile():
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    m.transcript_path().write_text("# Meeting transcript\n\n**Speaker 1** (00:00) hi\n")
    before = m.transcript_path().stat().st_mtime_ns
    out = []

    def no_reconcile(*a, **k):
        raise AssertionError("summarize must not reconcile")

    deps = {**_deps(), "reconcile": no_reconcile}
    assert mcli.cmd_meetings(_args("summarize", "1"), out=out.append, **deps) == 0
    assert m.summary_path().read_text().startswith("## Summary")
    assert m.transcript_path().stat().st_mtime_ns == before
    again = store.load_meta(m.path)
    assert again.summary_status == "ok" and again.cost_summary == 0.002


def test_summarize_needs_transcript():
    store.create(WHEN, title=None, model="m", summary_model="s")
    out = []
    assert mcli.cmd_meetings(_args("summarize", "1"), out=out.append, **_deps()) == 1
    assert "transcript.md" in out[0]


def test_meetings_list_summary_transcript_delete():
    out = []
    assert mcli.cmd_meetings(_args(), out=out.append) == 0 and "no meetings yet" in out[0]
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    m.duration_s, m.cost_stt, m.cost_summary = 754.0, 0.1, 0.02
    store.save_meta(m)
    m.summary_path().write_text("## Summary\nWe shipped it.\n")
    m.transcript_path().write_text("# Meeting transcript\n")
    out.clear()
    mcli.cmd_meetings(_args(), out=out.append)
    assert out[0].split()[:2] == ["1", "2026-12-21"] and "12:34" in out[0] and "$0.12" in out[0]
    assert "We shipped it." in out[0]
    out.clear()
    mcli.cmd_meetings(_args("summary", "1"), out=out.append)
    mcli.cmd_meetings(_args("transcript", "1"), out=out.append)
    assert out == ["## Summary\nWe shipped it.", "# Meeting transcript"]
    m.summary_path().unlink()
    out.clear()
    assert mcli.cmd_meetings(_args("summary", "1"), out=out.append) == 1 and "no summary.md" in out[0]
    assert mcli.cmd_meetings(_args("summary", "9"), out=out.append) == 1 and "no meeting matches" in out[-1]
    out.clear()
    assert mcli.cmd_meetings(_args("delete", "1", yes=True), out=out.append) == 0
    assert out == [f"deleted {m.path}"] and not m.path.exists()


def test_parser_wiring():
    from whisperer.cli import build_parser

    p = build_parser()
    a = p.parse_args(["meetings", "start", "--title", "x"])
    assert (a.action, a.title) == ("start", "x")
    a = p.parse_args(["meetings", "finalize", "2"])
    assert (a.action, a.n) == ("finalize", "2")
    a = p.parse_args(["meetings", "delete", "2", "--yes"])
    assert (a.action, a.n, a.yes) == ("delete", "2", True)
    assert p.parse_args(["meetings"]).action == "list"


def test_meeting_singular_command_is_gone():
    from whisperer import cli

    with pytest.raises(SystemExit):
        cli.build_parser().parse_args(["meeting", "--title", "x"])
    assert "meeting" not in cli.COMMANDS
    assert "meetings" in cli.COMMANDS


def test_meetings_unknown_action_is_an_argparse_error():
    from whisperer.cli import build_parser

    with pytest.raises(SystemExit):
        build_parser().parse_args(["meetings", "record"])


def test_meetings_start_dispatches_to_recorder(monkeypatch):
    from whisperer import cli

    seen = []
    monkeypatch.setattr(mcli, "cmd_meeting", lambda args: seen.append(args.title) or 0)
    assert cli.main(["meetings", "start", "--title", "standup"]) == 0
    assert seen == ["standup"]


def test_finalize_marks_failed_chunk_in_transcript_and_rebuilds_raw():
    m = _crashed_meeting()
    m.raw_transcript_path().write_text("[c1 sp0] first chunk\n[c2 GAP] HTTP 402\n")
    out = []
    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=out.append, **_deps())
    transcript = m.transcript_path().read_text()
    assert "*[00:20–00:21 not transcribed — run `whisperer meetings finalize N`]*" in transcript  # chunk 3
    assert "hello there" in transcript and "first chunk" in transcript
    raw = m.raw_transcript_path().read_text()
    assert "c2 GAP" not in raw and raw.count("[c2 sp0] hello there") == 1
    assert raw.count("[c1 sp0] first chunk") == 1 and "[c3 GAP]" in raw


def test_finalize_crashed_meeting_gets_duration_and_merge_cost():
    m = _crashed_meeting()
    assert m.ended is None and m.duration_s == 0.0
    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=lambda *_: None, **_deps())
    assert m.duration_s == 21.0  # last chunk: offset 20 + 1 s
    assert m.cost_summary == pytest.approx(0.003)  # merge call 0.001 + summary 0.002


def test_status_line_sanitizes_and_reports_stall_and_errors():
    st = {"done": 1, "pending": 0, "failed": 0, "last_text": "two\nlines\r\nhere", "last_age_s": 3.0,
          "lost": 2, "error": "chunk 4 not saved: OSError: disk full"}
    line = mcli._status_line(65.0, st, stall_s=12.4)
    assert "\n" not in line and "\r" not in line and '"two lines here"' in line
    assert "2 LOST" in line and "disk full" in line and "no audio for 12s" in line
    assert "no audio" not in mcli._status_line(65.0, st, stall_s=3.0)


def test_status_redraws_in_place_on_a_tty(monkeypatch):
    import io

    class Tty(io.StringIO):
        def isatty(self):
            return True

    buf = Tty()
    monkeypatch.setattr(mcli.sys, "stdout", buf)
    out = []
    r = mcli.Runner(out=out.append)
    r._status("recording 0:02")
    r._status("recording 0:04")
    r._say("done")
    assert buf.getvalue() == "\rrecording 0:02\x1b[K\rrecording 0:04\x1b[K\n" and out == ["done"]


def test_capture_error_flag_stops_loop_and_finalizes():
    class Dying(FakeCapture):
        error = None

        def pump(self, seconds):
            if not self.sent:
                self.sent = True
                self.on_buffer("system", np.full(16000, 0.1, np.float32), 0.0)
            else:
                self.error = "display was disconnected"  # stop is never set

    out = []
    r = _runner(out)
    r._capture_factory = Dying
    assert r.run(None, FakeCapture.stop_event) == 0
    text = "\n".join(out)
    assert "capture stopped: display was disconnected" in text
    (m,) = store.list_meetings()
    assert m.ended and m.summary_status == "ok"


def test_refuses_without_microphone(monkeypatch):
    opened = []
    monkeypatch.setattr(permissions, "microphone", lambda: False)
    monkeypatch.setattr(permissions, "request", opened.append)
    out = []
    assert _runner(out).run(None, threading.Event()) == 1
    assert "Microphone" in "\n".join(out) and opened == ["microphone"]
    assert store.list_meetings() == []


def test_warns_about_summary_model_without_zdr(monkeypatch):
    monkeypatch.setattr(openrouter, "summary_model_warning", lambda *a, **k: "warning: no ZDR for summary")
    out = []
    assert _runner(out).run(None, FakeCapture.stop_event) == 0  # warns, doesn't block
    assert out[0] == "warning: no ZDR for summary"


def test_stopped_before_start_creates_no_folder():
    out = []
    r = _runner(out)
    FakeCapture.stop_event.set()
    assert r.run(None, FakeCapture.stop_event) == 1
    assert store.list_meetings() == []


def test_empty_meeting_folder_is_removed():
    class Silent(FakeCapture):
        def pump(self, seconds):
            self.stop_event.set()  # stopped before any audio arrived

    out = []
    r = _runner(out)
    r._capture_factory = Silent
    assert r.run(None, FakeCapture.stop_event) == 1
    assert store.list_meetings() == [] and "nothing was recorded" in "\n".join(out)


def test_second_ctrl_c_keeps_audio_and_prints_hint(monkeypatch, capsys):
    class Interrupted(FakeCapture):
        def pump(self, seconds):
            if not self.sent:
                self.sent = True
                self.on_buffer("system", np.full(16000, 0.1, np.float32), 0.0)
                return
            raise KeyboardInterrupt

        def stop(self):
            raise RuntimeError("stream already gone")  # must not skip saving the rest

    r = _runner([])
    r._capture_factory = Interrupted
    monkeypatch.setattr(mcli, "Runner", lambda: r)
    assert mcli.cmd_meeting(argparse.Namespace(title=None)) == 130
    (m,) = store.list_meetings()
    assert m.ended and len(m.chunks) == 1 and m.chunk_path(1).exists()
    printed = capsys.readouterr().out
    assert f"audio kept in {m.path}" in printed and "whisperer meetings finalize 1" in printed
    assert "Traceback" not in printed


def test_meetings_refuses_one_in_use_by_another_process():
    m = _crashed_meeting()
    held = store.acquire(m)
    try:
        for ended, why in ((None, "still recording"), ("2026-12-21T11:00:00", "still being processed")):
            m.ended = ended
            store.save_meta(m)
            for action in ("finalize", "summarize", "clean", "delete"):
                out = []
                assert mcli.cmd_meetings(_args(action, "1", yes=True), out=out.append, **_deps()) == 1
                assert out == [f"meeting 1 is {why}"]
        assert m.path.exists() and not m.transcript_path().exists()
    finally:
        held.close()
    assert mcli.cmd_meetings(_args("finalize", "1"), out=lambda *_: None, **_deps()) == 1
    assert m.transcript_path().exists()


def test_other_meetings_stay_usable_while_one_records():
    held = store.acquire(_crashed_meeting())
    try:
        done = store.create(WHEN - datetime.timedelta(days=1), title=None, model="m", summary_model="s")
        assert mcli.cmd_meetings(_args("delete", "2", yes=True), out=lambda *_: None) == 0
        assert not done.path.exists()
    finally:
        held.close()


def test_meeting_is_held_from_recording_through_the_summary():
    states = []

    def spy(t, **kw):
        (m,) = store.list_meetings()
        out = []
        states.append((mcli.cmd_meetings(_args("delete", "1", yes=True), out=out.append), out[0]))
        return summary.summarize(t, chat=_fake_chat, **kw)

    def ask(default):  # everything is written: nothing may wait for the user to type a name
        (m,) = store.list_meetings()
        states.append((store.busy(m), store.recording_now()))
        return ""

    assert _runner([], summarize=spy, ask=ask).run(None, FakeCapture.stop_event) == 0
    assert states == [(1, "meeting 1 is still being processed"), (False, False)]


def test_finalize_gives_a_crashed_meeting_an_end():
    m = _crashed_meeting()
    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=lambda *_: None, **_deps())
    assert store.load_meta(m.path).ended == "2026-12-21T10:00:21"


@pytest.mark.parametrize("answer, gone", [("y", True), ("", False), ("n", False)])
def test_delete_asks_first(answer, gone):
    m = store.create(WHEN, title="Sync", model="m", summary_model="s")
    asked, out = [], []
    rc = mcli.cmd_meetings(_args("delete", "1"), out=out.append, ask=lambda q: asked.append(q) or answer)
    assert "Sync" in asked[0] and "2026-12-21 10:00" in asked[0]
    assert m.path.exists() is not gone and rc == (0 if gone else 1)


def test_delete_without_a_terminal_needs_yes():
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    out = []
    assert mcli.cmd_meetings(_args("delete", "1"), out=out.append) == 1
    assert "--yes" in out[0] and m.path.exists()


def test_summarize_skips_call_when_no_speech():
    calls = []
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    out = []
    ok = mcli._summarize(m, "# Meeting transcript\n\n*[00:00–00:10 not transcribed]*\n",
                         summary_model="s", summary_instructions=None, data_policy="zdr", api_key="k",
                         summarize=lambda *a, **k: calls.append(1), out=out.append)
    assert not ok and calls == [] and m.summary_status == "failed: no speech transcribed"


def test_start_chime_only_after_capture_starts():
    class Broken(FakeCapture):
        def start(self):
            raise capture.CaptureError("denied")

    played = []
    r = _runner([])
    r._capture_factory = Broken
    r._play = lambda name, on: played.append(name)
    assert r.run(None, threading.Event()) == 1
    assert played == ["error"]


def test_status_line_shows_capture_errors_and_skew():
    line = mcli._status_line(5.0, {"done": 0, "pending": 0, "failed": 0, "last_text": None,
                                   "last_age_s": None}, capture_errors=3, capture_error="ValueError: x",
                             skew_dropped=32000)
    assert "capture errors: 3 (last: ValueError: x)" in line and "2.0s of late audio dropped" in line
    assert "capture errors" not in mcli._status_line(5.0, {"done": 0, "pending": 0, "failed": 0,
                                                           "last_text": None, "last_age_s": None})


def _done_meeting():
    m = _crashed_meeting()
    m.chunks[1].status = m.chunks[2].status = "done"
    m.chunks[1].segments = m.chunks[2].segments = [{"start": 0.0, "end": 1.0, "speaker": 0, "text": "hello there"}]
    return m


def test_finalize_writes_cleaned_transcript_and_summarizes_it():
    m = _done_meeting()
    seen = []

    def spy(t, **kw):
        seen.append(t)
        return summary.summarize(t, chat=_fake_chat, **kw)

    out = []
    rc = mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", cleanup_model="c",
                       out=out.append, **{**_deps(), "summarize": spy})
    assert rc == 0
    text = m.transcript_path().read_text()
    assert "Hello there." in text and "hello there" not in text
    assert seen == [text]
    again = store.load_meta(m.path)
    assert again.cleanup_status == "ok" and again.cost_cleanup == 0.003
    assert again.cleanup_model == "c" and again.summary_model == "s"
    mcli.finalize(again, model="m", data_policy="zdr", summary_model="s2", out=out.append, **_deps())
    again = store.load_meta(m.path)  # rendered again without cleanup
    assert (again.cleanup_model, again.cleanup_status, again.summary_model) == (None, None, "s2")


def _clean_with(reply):
    return lambda t, **kw: tcleanup.clean_transcript(t, chat=lambda messages, **k: (reply, {"cost": 0.004}), **kw)


def test_finalize_cleanup_failure_keeps_raw_counts_cost_and_still_summarizes():
    m = _done_meeting()
    seen, out = [], []

    def spy(t, **kw):
        seen.append(t)
        return summary.summarize(t, chat=_fake_chat, **kw)

    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", cleanup_model="c", out=out.append,
                  **{**_deps(), "clean": _clean_with("<clean></clean>"), "summarize": spy})
    text = m.transcript_path().read_text()
    assert "hello there" in text and seen == [text]
    again = store.load_meta(m.path)
    assert again.cleanup_status.startswith("failed: ") and again.cost_cleanup == 0.004  # billed either way
    assert again.cleanup_model is None
    assert again.summary_status == "ok"
    assert any("cleanup failed" in line for line in out)


def test_partly_cleaned_transcript_is_kept_and_reported():
    m = _done_meeting()
    m.chunks[1].segments = [{"start": 0.0, "end": 1.0, "speaker": 1, "text": "hello there"}]
    out = []
    merge = lambda chunks, **kw: ({(1, 0): "Speaker 1", (2, 1): "Speaker 2", (3, 0): "Speaker 1"}, True, {})  # noqa: E731
    reply = "<clean>[1] First chunk.\n[2] " + "way too long " * 20 + "\n[3] Hello there.</clean>"
    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", cleanup_model="c", out=out.append,
                  **{**_deps(), "reconcile": merge, "clean": _clean_with(reply)})
    text = m.transcript_path().read_text()
    assert "First chunk." in text and "Hello there." in text and "hello there" in text
    assert store.load_meta(m.path).cleanup_status.startswith("partial: 1 of 3 turns")
    assert any("1 of 3 turns" in line for line in out)


def test_meetings_clean_rerenders_without_resummarizing():
    m = _done_meeting()
    m.speakers = {"c1:0": "Speaker 1", "c2:0": "Speaker 2", "c3:0": "Speaker 1"}
    store.save_meta(m)
    calls = []

    def chat(messages, **kw):
        calls.append(messages)
        return _fake_chat(messages, **kw)

    def no(*a, **k):
        raise AssertionError("clean must only clean")

    deps = {**_deps(), "reconcile": no, "summarize": no, "pipeline_factory": no,
            "clean": lambda t, **kw: tcleanup.clean_transcript(t, chat=chat, **kw)}
    out = []
    assert mcli.cmd_meetings(_args("clean", "1"), out=out.append, **deps) == 0
    assert len(calls) == 1
    text = m.transcript_path().read_text()
    assert "**Speaker 2**" in text and "Hello there." in text
    again = store.load_meta(m.path)
    assert again.cleanup_status == "ok" and again.cost_cleanup == 0.003 and again.summary_status is None


def test_meetings_clean_refuses_without_speech():
    store.create(WHEN, title=None, model="m", summary_model="s")
    out = []
    assert mcli.cmd_meetings(_args("clean", "1"), out=out.append, **_deps()) == 1
    assert "no transcribed speech" in out[0]


def test_meetings_help_lists_actions_and_explains_one():
    out = []
    assert mcli.cmd_meetings(_args("help"), out=out.append) == 0
    text = "\n".join(out)
    for name in ("start", "list", "show", "search", "summary", "transcript", "clean", "summarize",
                 "finalize", "you", "delete", "help"):
        assert name in text
    out.clear()
    assert mcli.cmd_meetings(_args("help", "finalize"), out=out.append) == 0
    assert "Re-transcribes" in out[0] and "cleanup" in out[0]
    out.clear()
    assert mcli.cmd_meetings(_args("help", "nope"), out=out.append) == 1


def test_meetings_subparsers_have_help_texts():
    import argparse as ap

    from whisperer.cli import build_parser

    p = build_parser()
    mts = next(a for a in p._subparsers._group_actions[0].choices.values() if a.prog.endswith("meetings"))
    sub = next(a for a in mts._actions if isinstance(a, ap._SubParsersAction))
    helps = {a.dest: a.help for a in sub._choices_actions}
    assert set(helps) == set(mcli.HELP) and all(helps.values())
    a = p.parse_args(["meetings", "help", "finalize"])
    assert (a.action, a.n) == ("help", "finalize")
    assert p.parse_args(["meetings", "clean", "2"]).action == "clean"


def _ns(**kw):
    base = dict(action="list", n=None, since=None, from_=None, to_=None, speaker=None, query=None, limit=10)
    base.update(kw)
    return argparse.Namespace(**base)


TRANSCRIPT = """# Meeting transcript

**Speaker 1** (00:05) hello there
**Speaker 2** (10:30) event schedule talk
*[11:00–11:30 not transcribed — run `whisperer meetings finalize N`]*
**Speaker 1** (12:00) wrapping up
"""


def _transcript_meeting(text=TRANSCRIPT, **over):
    m = store.create(WHEN, title="Sync", model="m", summary_model="s")
    m.transcript_path().write_text(text)
    return m


def test_list_since_filters_and_keeps_numbers():
    now = datetime.datetime.now()
    store.create(now - datetime.timedelta(days=10), title="old", model="m", summary_model="s")
    store.create(now - datetime.timedelta(days=2), title="mid", model="m", summary_model="s")
    store.create(now - datetime.timedelta(minutes=1), title="new", model="m", summary_model="s")
    out = []
    assert mcli.cmd_meetings(_ns(action="list", since="7d"), out=out.append) == 0
    assert len(out) == 2
    assert out[0].startswith("  1  ") and "new" in out[0]
    assert out[1].startswith("  2  ") and "mid" in out[1]
    out.clear()
    assert mcli.cmd_meetings(_ns(action="list", since="1h"), out=out.append) == 0
    assert len(out) == 1 and out[0].startswith("  1  ")
    out.clear()
    yesterday = (now - datetime.timedelta(days=1)).date().isoformat()
    assert mcli.cmd_meetings(_ns(action="list", since=yesterday), out=out.append) == 0
    assert len(out) == 1 and "new" in out[0]
    out.clear()
    assert mcli.cmd_meetings(_ns(action="list", since="soon"), out=out.append) == 1
    assert "bad --since" in out[0]


def test_list_since_no_matches_says_so():
    store.create(WHEN - datetime.timedelta(days=30), title="old", model="m", summary_model="s")
    out = []
    assert mcli.cmd_meetings(_ns(action="list", since="1d"), out=out.append) == 0
    assert out == ["no meetings since 1d"]


def test_show_latest_from_to_and_speaker():
    _transcript_meeting()
    out = []
    assert mcli.cmd_meetings(_ns(action="show", n="latest", from_="10:30"), out=out.append) == 0
    assert out == [
        "**Speaker 2** (10:30) event schedule talk",
        "*[11:00–11:30 not transcribed — run `whisperer meetings finalize N`]*",
        "**Speaker 1** (12:00) wrapping up",
    ]
    out.clear()
    assert mcli.cmd_meetings(_ns(action="show", n="1", to_="600"), out=out.append) == 0
    assert out == ["**Speaker 1** (00:05) hello there"]
    out.clear()
    assert mcli.cmd_meetings(_ns(action="show", n="1", speaker="speaker 2"), out=out.append) == 0
    assert out == ["**Speaker 2** (10:30) event schedule talk"]
    out.clear()
    assert mcli.cmd_meetings(_ns(action="show", n="1", from_="later"), out=out.append) == 1
    assert "bad time" in out[0]


def test_show_missing_transcript_and_empty_range():
    store.create(WHEN, title=None, model="m", summary_model="s")
    out = []
    assert mcli.cmd_meetings(_ns(action="show", n="latest"), out=out.append) == 1
    assert "no transcript.md" in out[0]
    _transcript_meeting()
    out.clear()
    assert mcli.cmd_meetings(_ns(action="show", n="latest", from_="99:00"), out=out.append) == 0
    assert "no turns" in out[0]


def test_search_finds_meetings_and_numbers():
    _transcript_meeting()
    other = store.create(WHEN + datetime.timedelta(minutes=5), title="Other", model="m", summary_model="s")
    other.transcript_path().write_text("# Meeting transcript\n\n**Speaker 1** (00:01) event schedule again\n")
    out = []
    assert mcli.cmd_meetings(_ns(action="search", query=["event", "schedule"]), out=out.append) == 0
    assert out[0].startswith("  1  ") and "Other" in out[0]
    assert "event schedule again" in out[1]
    assert any(line.startswith("  2  ") and "Sync" in line for line in out)
    out.clear()
    assert mcli.cmd_meetings(_ns(action="search", query=["event", "schedule"], limit=1), out=out.append) == 0
    assert len(out) == 2
    out.clear()
    assert mcli.cmd_meetings(_ns(action="search", query=["zzzz"]), out=out.append) == 0
    assert "no matches" in out[0]
    out.clear()
    assert mcli.cmd_meetings(_ns(action="search", query=[""]), out=out.append) == 1
    assert "empty query" in out[0]
    out.clear()
    assert mcli.cmd_meetings(_ns(action="search", query=["event"], since="nope"), out=out.append) == 1
    assert "bad --since" in out[0]


def test_meeting_run_asks_for_name_and_reports_number(monkeypatch):
    out = []
    monkeypatch.setattr(mcli, "STATUS_EVERY_S", 0.0)
    r = _runner(out, ask=lambda default: "Retro")
    assert r.run(None, FakeCapture.stop_event) == 0
    (m,) = store.list_meetings()
    assert m.title == "Retro" and store.load_meta(m.path).title == "Retro"
    assert out[-1].startswith("saved as meeting 1: Retro") and f"saved to {m.path}" in out[-1]


def test_meeting_run_saves_the_summary_models_title(monkeypatch):
    out, asked = [], []
    monkeypatch.setattr(mcli, "STATUS_EVERY_S", 0.0)
    r = _runner(out, ask=lambda default: asked.append(default) or "")
    assert r.run(None, FakeCapture.stop_event) == 0
    (m,) = store.list_meetings()
    assert asked == ["Budget and hiring"] and m.title == "Budget and hiring"
    assert "saved as meeting 1: Budget and hiring" in out[-1]
    assert m.summary_path().read_text() == "## Summary\nok\n"  # the title lives in meta.json only


def test_summary_never_replaces_a_title():
    m = _done_meeting()
    m.title = "Mine"
    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=lambda *_: None, **_deps())
    assert store.load_meta(m.path).title == "Mine"


def test_open_chunk_survives_a_hard_crash(monkeypatch):
    monkeypatch.setattr(mcli, "CHECKPOINT_EVERY_S", 0.0)

    class Killed(BaseException):
        pass

    class Capture(FakeCapture):
        def pump(self, seconds):
            if not self.sent:
                self.sent = True
                self.on_buffer("system", np.full(16000, 0.1, np.float32), 0.0)
                return
            (m,) = store.list_meetings()  # what a kill -9 here would leave behind
            assert [c.status for c in m.chunks] == ["open"] and m.chunks[0].duration_s == 1.0
            assert store.chunk_audio(m, 1)
            self.stop_event.set()

    r = _runner([])
    r._capture_factory = Capture
    assert r.run(None, FakeCapture.stop_event) == 0
    (m,) = store.list_meetings()
    assert [c.status for c in m.chunks] == ["done"]


def test_finalize_transcribes_a_chunk_left_open():
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    store.save_chunk(m, Chunk(1, 0.0, np.full(16000, 0.1, np.float32)), status="open")
    assert mcli.finalize(store.load_meta(m.path), model="m", data_policy="zdr", summary_model="s",
                         out=lambda *_: None, **_deps()) == 0
    assert "hello there" in m.transcript_path().read_text()


@pytest.mark.parametrize("signum", [signal.SIGTERM, signal.SIGHUP])
def test_closing_the_terminal_finishes_the_meeting(signum, monkeypatch):
    class Closed(FakeCapture):
        def pump(self, seconds):
            if not self.sent:
                self.sent = True
                self.on_buffer("system", np.full(16000, 0.1, np.float32), 0.0)
                os.kill(os.getpid(), signum)

    r = _runner([])
    r._capture_factory = Closed
    streams, before = (sys.stdin, sys.stdout, sys.stderr), signal.getsignal(signum)
    monkeypatch.setattr(mcli, "Runner", lambda: r)
    assert mcli.cmd_meeting(argparse.Namespace(title=None)) == 0
    (m,) = store.list_meetings()
    assert m.ended and m.chunks[0].status == "done" and m.summary_status == "ok"
    assert (sys.stdin, sys.stdout, sys.stderr) == streams and signal.getsignal(signum) == before


def test_hangup_stops_writing_to_the_dead_terminal(monkeypatch):
    """A closed terminal makes every print fail; that must not cost the transcript."""
    class Dead:
        def write(self, *_):
            raise OSError(5, "Input/output error")
        flush = write

        def isatty(self):
            return True

    class Closed(FakeCapture):
        def pump(self, seconds):
            if not self.sent:
                self.sent = True
                self.on_buffer("system", np.full(16000, 0.1, np.float32), 0.0)
                monkeypatch.setattr(sys, "stdout", Dead())  # writes fail before the signal arrives
                return
            os.kill(os.getpid(), signal.SIGHUP)

    r = _runner([])
    r._capture_factory, r._out = Closed, print
    monkeypatch.setattr(mcli, "STATUS_EVERY_S", 0.0)
    monkeypatch.setattr(mcli, "Runner", lambda: r)
    assert mcli.cmd_meeting(argparse.Namespace(title=None)) == 0
    assert store.list_meetings()[0].summary_status == "ok"


def test_parser_wiring_for_queries():
    from whisperer.cli import build_parser

    p = build_parser()
    a = p.parse_args(["meetings", "list", "--since", "7d"])
    assert (a.action, a.since) == ("list", "7d")
    a = p.parse_args(["meetings", "show", "latest", "--from", "10:30", "--to", "1:00:00", "--speaker", "Speaker 1"])
    assert (a.action, a.n, a.from_, a.to_, a.speaker) == ("show", "latest", "10:30", "1:00:00", "Speaker 1")
    a = p.parse_args(["meetings", "search", "event", "schedule", "--since", "7d", "--limit", "3"])
    assert (a.action, a.query, a.since, a.limit) == ("search", ["event", "schedule"], "7d", 3)


def _call_meeting(sides=({"0": "mic", "1": "call"},), you=None):
    """Chunks where local speaker 0 says "I will send it" and 1 "thanks a lot"."""
    m = store.create(WHEN, title="Sync", model="m", summary_model="s")
    m.ended = "2026-12-21T10:30:00"
    for i, s in enumerate(sides, 1):
        store.save_chunk(m, Chunk(i, (i - 1) * 60.0, np.full(16000, 0.1, np.float32)))
        m.chunks[-1].status, m.chunks[-1].sides = "done", s
        m.chunks[-1].segments = [{"start": 0.0, "end": 20.0, "speaker": 0, "text": "I will send it"},
                                 {"start": 20.0, "end": 40.0, "speaker": 1, "text": "thanks a lot"}]
    m.you = you
    store.save_meta(m)
    return m


def _merge(groups):
    def chat(messages, **kw):
        if "merging speaker labels" in messages[0]["content"]:
            return '{"mapping": ' + str(groups).replace("'", '"') + "}", {}
        return "## Summary\nSpeaker 1 sends it. Speaker 10 agreed.\n", {}
    return {**_deps(), "reconcile": lambda c, **kw: speakers.reconcile(c, chat=chat, **kw),
            "summarize": lambda t, **kw: summary.summarize(t, chat=chat, **kw)}


ONE_ON_ONE = {"c1:0": "G1", "c1:1": "G2", "c2:0": "G1", "c2:1": "G2"}


def test_finalize_labels_you_when_only_one_voice_is_on_the_mic():
    m, out = _call_meeting(), []
    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=out.append, **_merge(ONE_ON_ONE))
    text = m.transcript_path().read_text()
    assert "**You** (00:00) I will send it" in text and "**Speaker 2** (00:20) thanks a lot" in text
    again = store.load_meta(m.path)
    assert again.you == ["Speaker 1"] and again.summary_status == "ok"
    assert any("You" in line and "meetings you" in line for line in out)  # said, with the way to undo it


def test_finalize_can_be_told_not_to_label():
    m = _call_meeting()
    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=lambda *_: None, label_you=False,
                  **_merge(ONE_ON_ONE))
    assert "**You**" not in m.transcript_path().read_text() and store.load_meta(m.path).you is None


def test_finalize_keeps_your_own_choice():
    for you, expect in ((["Speaker 2"], ["Speaker 2"]), ([], [])):
        m = _call_meeting(you=you)
        m.speakers = {"c1:0": "Speaker 1", "c1:1": "Speaker 2"}
        mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=lambda *_: None, **_merge(ONE_ON_ONE))
        assert store.load_meta(m.path).you == expect
        store.delete(m)


def test_failed_speaker_merge_labels_nobody():
    m = _call_meeting()
    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=lambda *_: None,
                  **{**_deps(), "reconcile": lambda c, **kw: speakers.reconcile(
                      c, chat=lambda *a, **k: ("no", {}), **kw)})
    assert "**You**" not in m.transcript_path().read_text()


def _finalized(**kw):
    m = _call_meeting(sides=({"0": "mic", "1": "mic"},), **kw)
    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=lambda *_: None, **_merge(ONE_ON_ONE))
    m.transcript_path().write_text(m.transcript_path().read_text().replace("I will send it", "I will send it."))
    return m


def test_you_command_sets_changes_and_removes_the_label():
    m, out = _finalized(), []
    you = lambda *who: mcli.cmd_meetings(_args("you", "1", speaker=list(who)), out=out.append)  # noqa: E731
    assert you("1") == 0
    text = m.transcript_path().read_text()
    assert "**You** (00:00) I will send it." in text and "**Speaker 2** (00:20)" in text  # cleaned text kept
    assert "meetings summarize 1" in out[-1]  # the summary still has the old labels
    assert you("speaker 2") == 0
    text = m.transcript_path().read_text()
    assert "**Speaker 1** (00:00) I will send it." in text and "**You** (00:20)" in text
    assert you("none") == 0
    assert "**You**" not in m.transcript_path().read_text() and store.load_meta(m.path).you == []
    assert you("7") == 1 and "Speaker 1" in out[-1]


def test_you_command_without_a_speaker_shows_the_choices():
    _finalized()
    out = []
    assert mcli.cmd_meetings(_args("you", "1", speaker=[]), out=out.append) == 0
    text = "\n".join(out)
    assert "Speaker 1" in text and "I will send it" in text and "Speaker 2" in text and "thanks a lot" in text


def test_asks_which_voice_is_you_only_when_it_is_open(monkeypatch):
    asked = []
    r = _runner([], ask=lambda q: asked.append(q) or "2")
    m = _finalized()
    r._ask_you(m)
    again = store.load_meta(m.path)
    assert again.you == ["Speaker 2"] and len(asked) == 1
    assert again.cost_summary == 0.002  # summarized again with the label
    r._ask_you(store.load_meta(m.path))  # answered
    store.delete(m)
    unknown = _call_meeting(sides=({},))  # no channel information: no question
    r._ask_you(unknown)
    assert len(asked) == 1
    m = _finalized()
    r._ask = lambda q: ""
    r._ask_you(m)
    assert store.load_meta(m.path).you is None  # Enter skips


def test_parser_wiring_for_you():
    from whisperer.cli import build_parser

    a = build_parser().parse_args(["meetings", "you", "2", "Speaker", "1"])
    assert (a.action, a.n, a.speaker) == ("you", "2", ["Speaker", "1"])


@pytest.fixture
def mics(monkeypatch):
    from whisperer import devices

    found = [devices.InputDevice(1, "MacBook Air Microphone", 1, False, "uid-built-in"),
             devices.InputDevice(2, "AirPods", 1, True, "uid-airpods")]
    monkeypatch.setattr(devices, "list_inputs", lambda refresh=False: found)
    return found


@pytest.mark.parametrize("saved, flag, uid, said", [
    ("MacBook Air Microphone", None, "uid-built-in", "MacBook Air Microphone"),
    ("MacBook Air Microphone", "airpods", "uid-airpods", "AirPods"),
    (None, None, None, "AirPods"),  # follows the system default
    ("USB mic", None, None, "AirPods"),  # unplugged
])
def test_meeting_records_the_chosen_microphone(mics, saved, flag, uid, said):
    if saved:
        config.set_value("device", saved)
    out = []
    assert _runner(out).run(None, FakeCapture.stop_event, device=flag) == 0
    text = "\n".join(out)
    assert FakeCapture.mic_uid == uid and f"microphone: {said}" in text
    assert ("USB mic" in text) is (saved == "USB mic")  # says it isn't there


def test_dictation_settings_reach_the_meeting(monkeypatch):
    for key, value in (("language", "fi"), ("keyterms", ["Kovanen"]), ("cleanup_reasoning", "medium"),
                       ("cleanup_routing", "latency")):
        config.set_value(key, value)
    seen = {}

    def stt(audio, **kw):
        seen["stt"] = kw
        return _stt()(audio)

    def chat(messages, **kw):
        kind = ("clean" if "clean up a raw meeting transcript" in messages[0]["content"]
                else "merge" if "mapping" in messages[0]["content"] else "summary")
        seen[kind] = (messages[0]["content"], kw)
        return _fake_chat(messages, **kw)

    monkeypatch.setattr(openrouter, "chat", chat)
    r = mcli.Runner(capture_factory=FakeCapture, play=lambda *a: None, out=lambda *_: None,
                    pipeline_factory=lambda m, **kw: Pipeline(m, transcribe=stt, **kw))
    FakeCapture.stop_event = threading.Event()
    assert r.run(None, FakeCapture.stop_event) == 0
    assert seen["stt"]["language"] == "fi" and seen["stt"]["keyterms"] == ["Kovanen"]
    prompt, kw = seen["clean"]
    assert "Kovanen" in prompt and kw["reasoning"] == "medium" and kw["preferences"] == {"sort": "latency"}
    assert "Kovanen" in seen["summary"][0]


def test_meeting_cleanup_can_be_turned_off():
    config.set_value("meeting_cleanup", False)

    def no(*a, **k):
        raise AssertionError("cleanup is off")

    assert _runner([], clean=no).run(None, FakeCapture.stop_event) == 0
    (m,) = store.list_meetings()
    assert "hello there" in m.transcript_path().read_text() and m.cleanup_status is None
    assert mcli.cmd_meetings(_args("clean", "1"), out=lambda *_: None, **_deps()) == 0  # asked for: runs
    assert "Hello there." in m.transcript_path().read_text()


def test_says_once_that_the_model_refused_key_terms():
    config.set_value("keyterms", ["Kovanen"])

    def stt(audio, **kw):
        return openrouter.DiarizedResult([openrouter.Segment(0.0, 1.0, 0, "hello there")], {}, bool(kw["keyterms"]))

    out = []
    r = _runner(out, pipeline_factory=lambda m, **kw: Pipeline(m, transcribe=stt, **kw))
    assert r.run(None, FakeCapture.stop_event) == 0
    assert sum("key terms" in line for line in out) == 1


def test_list_counts_cleanup_cost():
    m = store.create(WHEN, title="Sync", model="m", summary_model="s")
    m.ended, m.summary_status = "2026-12-21T10:30:00", "ok"
    m.cost_stt, m.cost_summary, m.cost_cleanup = 0.1, 0.02, 0.03
    store.save_meta(m)
    out = []
    mcli.cmd_meetings(_args(), out=out.append)
    assert "$0.15" in out[0] and out[0].endswith("Sync")


def test_list_says_what_needs_attention():
    m = _crashed_meeting()
    line = lambda: (out := [], mcli.cmd_meetings(_args(), out=out.append))[0][0]  # noqa: E731
    assert "00:21" in line() and "unfinished: `whisperer meetings finalize 1`" in line()
    held = store.acquire(m)
    assert line().endswith("(recording)")
    m.ended = "2026-12-21T10:00:21"
    store.save_meta(m)
    assert line().endswith("(processing)")
    held.close()
    assert "2 parts not transcribed: `whisperer meetings finalize 1`" in line()
    for c in m.chunks:
        c.status = "done"
    m.summary_status = "failed: HTTP 500"
    store.save_meta(m)
    assert "no summary: `whisperer meetings summarize 1`" in line()
    m.summary_status = "failed: no speech in the transcript"
    store.save_meta(m)
    assert line().endswith("(no speech)")


def test_search_since_is_as_precise_as_list():
    now = datetime.datetime.now()
    for minutes, title in ((50, "earlier"), (10, "recent")):
        m = store.create(now - datetime.timedelta(minutes=minutes), title=title, model="m", summary_model="s")
        m.transcript_path().write_text("**Speaker 1** (00:01) budget\n")
    out = []
    assert mcli.cmd_meetings(_ns(action="search", query=["budget"], since="30m"), out=out.append) == 0
    assert "recent" in "\n".join(out) and "earlier" not in "\n".join(out)


def test_show_and_search_print_times_past_the_hour_like_the_transcript():
    m = _transcript_meeting("**Speaker 1** (1:15:00) budget talk\n")
    m.title = None
    store.save_meta(m)
    m.summary_path().write_text("## Summary\nWe shipped it.\n")
    out = []
    mcli.cmd_meetings(_ns(action="show", n="1"), out=out.append)
    assert out == ["**Speaker 1** (1:15:00) budget talk"]
    out.clear()
    mcli.cmd_meetings(_ns(action="search", query=["budget"]), out=out.append)
    assert "[transcript 1:15:00] budget talk" in out[1] and "We shipped it." in out[0]  # named as in the list


def test_parser_wiring_for_the_microphone():
    from whisperer.cli import build_parser

    assert build_parser().parse_args(["meetings", "start", "-d", "AirPods"]).device == "AirPods"


def _events_run(monkeypatch, capture_factory=None, **over):
    monkeypatch.setattr(mcli, "STATUS_EVERY_S", 0.0)
    events = []
    r = _runner([], emit=events.append, **over)
    if capture_factory:
        r._capture_factory = capture_factory
    return r.run(None, FakeCapture.stop_event), events


def test_events_describe_the_whole_meeting(monkeypatch, mics):
    rc, events = _events_run(monkeypatch)
    kinds = [e["event"] for e in events]
    (m,) = store.list_meetings()
    assert rc == 0 and kinds[0] == "started" and kinds.index("finishing") < kinds.index("finished") == len(kinds) - 1
    assert events[0] == {"event": "started", "id": m.id, "microphone": "AirPods"}
    level = next(e for e in events if e["event"] == "level")
    assert level["level"] == pytest.approx(0.1, abs=0.01)
    status = next(e for e in events if e["event"] == "status")
    assert status["done"] == 0 and status["excerpt"] is None and status["warning"] is None
    assert events[-1] == {"event": "finished", "id": m.id, "name": "Budget and hiring", "you_open": False}
    assert not any("saved as meeting" in e.get("text", "") for e in events)


def test_events_carry_what_went_wrong(monkeypatch):
    class Broken(FakeCapture):
        def start(self):
            raise capture.CaptureError("denied")

    rc, events = _events_run(monkeypatch, Broken)
    assert rc == 1 and "denied" in events[-1]["text"] and all(e["event"] == "message" for e in events)


def _child(monkeypatch, end):
    """cmd_meeting --events with a pipe for stdin; `end(write_fd)` runs once it is recording."""
    import io
    import json
    import time

    r, w = os.pipe()

    class Capture(FakeCapture):
        def pump(self, seconds):
            if not self.sent:
                self.sent = True
                self.on_buffer("system", np.full(16000, 0.1, np.float32), 0.0)
                end(w)
            time.sleep(0.01)

    runner = _runner([])
    runner._capture_factory = Capture
    monkeypatch.setattr(mcli, "STDIN_FD", r)
    out = io.StringIO()
    monkeypatch.setattr(sys, "stdout", out)

    def make(emit=None):
        runner._emit = emit
        return runner

    monkeypatch.setattr(mcli, "Runner", make)
    rc = mcli.cmd_meeting(argparse.Namespace(title=None, device=None, events=True))
    return rc, w, [json.loads(line) for line in out.getvalue().splitlines()]


def test_stop_on_stdin_finishes_the_meeting(monkeypatch):
    rc, w, events = _child(monkeypatch, lambda w: os.write(w, b"stop\n"))
    assert rc == 0 and events[-1]["event"] == "finished"
    os.close(w)


def test_a_vanished_dashboard_finishes_the_meeting_silently(monkeypatch):
    rc, _, events = _child(monkeypatch, os.close)
    assert rc == 0 and store.list_meetings()[0].summary_status == "ok"
    assert events[-1]["event"] != "finished"  # nobody is reading: nothing more is written


def test_finalize_matches_speakers_by_voice(monkeypatch):
    m = _call_meeting(sides=({"0": "mic", "1": "mic"}, {"0": "mic", "1": "mic"}))
    seen = {}

    def match(chunks, load, **kw):
        seen.update(kw, samples=len(load(1)))
        return {(1, 0): "a", (1, 1): "b", (2, 0): "b", (2, 1): "a"}, 0.004

    monkeypatch.setattr(voices, "match", match)

    def no(*a, **k):
        raise AssertionError("the words must not decide who speaks")

    before = m.cost_stt
    mcli.finalize(m, model="stt", data_policy="deny", summary_model="s", api_key="k", out=lambda *_: None,
                  **{**_merge(ONE_ON_ONE), "reconcile": no})
    assert m.speakers == {"c1:0": "Speaker 1", "c1:1": "Speaker 2", "c2:0": "Speaker 2", "c2:1": "Speaker 1"}
    assert seen["samples"] == 16000 and (seen["model"], seen["data_policy"], seen["api_key"]) == ("stt", "deny", "k")
    assert seen["sides"][(1, 0)] == "mic" and m.cost_stt == pytest.approx(before + 0.004)


def test_finalize_says_when_it_fell_back_to_the_words():
    m, out = _call_meeting(), []
    mcli.finalize(m, model="m", data_policy="zdr", summary_model="s", out=out.append, **_merge(ONE_ON_ONE))
    assert any("by voice" in line and "no roll call in this test" in line for line in out)


def test_meetings_can_have_their_own_cleanup_model():
    config.set_value("cleanup_model", "a/dictation")
    assert mcli._settings()["cleanup_model"] == "a/dictation"
    config.set_value("meeting_cleanup_model", "b/meetings")
    assert mcli._settings()["cleanup_model"] == "b/meetings"
