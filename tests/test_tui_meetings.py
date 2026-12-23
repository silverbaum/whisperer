"""Meetings in the dashboard: the recording bar, the list and the details pop-up."""

import datetime

import pytest
from textual.widgets import Button, DataTable, Markdown, OptionList, Switch

from whisperer import config
from whisperer.engine import RecordingStarted
from whisperer.meeting import store
from whisperer.tui.meetings import MeetingDetails, MeetingsScreen, MeetingView
from whisperer.tui.pickers import ModelPicker
from whisperer.tui.settings import SettingsScreen
from whisperer.tui.widgets import StateView

from test_tui import make_app

SIZE = (120, 40)


class FakeSession:
    def __init__(self, on_event):
        self.emit, self.state, self.level, self.excerpt = on_event, "idle", 0.0, None
        self.calls = []

    def start(self, device=None):
        self.calls.append(("start", device))
        self.state = "starting"
        return True

    def stop(self):
        self.calls.append("stop")
        self.state = "finishing"

    def close(self):
        self.calls.append("close")

    def event(self, kind, **kw):
        if kind == "started":
            self.state = "recording"
        elif kind == "exited":
            self.state = "idle"
        self.excerpt = kw.get("excerpt", self.excerpt)
        self.emit({"event": kind, **kw})


def _app(**kw):
    app, saved, holder = make_app(**kw)

    def factory(on_event):
        holder["session"] = FakeSession(on_event)
        return holder["session"]

    app._meeting_factory = factory
    app._open_path = lambda path, reveal=False: holder.setdefault("opened", []).append((path.name, reveal))
    return app, saved, holder


def _meeting(title="Budget", minutes=0, summary="## Summary\nWe agreed on the rent.\n\n## Action items\n- [ ] Call Anna\n"):
    m = store.create(datetime.datetime(2026, 12, 21, 10, minutes), title=title, model="stt/x", summary_model="llm/y")
    m.ended, m.duration_s = f"2026-12-21T10:{minutes + 12:02d}:30", 750.0
    m.cost_stt, m.cost_summary, m.cost_cleanup = 0.02, 0.01, 0.01
    m.speakers = {"c1:0": "Speaker 1", "c1:1": "Speaker 2"}
    m.transcript_path().write_text("**Speaker 1** (00:00) hi\n")
    if summary:
        m.summary_status = "ok"
        m.summary_path().write_text(summary)
    else:
        m.summary_status = "failed: HTTP 500"
    store.save_meta(m)
    return m


def _notes(app):
    return " | ".join(n.message for n in app._notifications)


async def test_meeting_key_records_with_the_dashboards_microphone_and_shows_the_transcript():
    app, _, holder = _app(device="USB Mic")
    async with app.run_test(size=SIZE) as pilot:
        view = app.query_one(MeetingView)
        assert not view.display
        await pilot.press("M")
        s = holder["session"]
        assert s.calls == [("start", "USB Mic")] and view.display and view.mode == "working"
        s.event("started", id="x", microphone="USB Mic")
        s.level = 0.2
        await pilot.pause(0.2)
        assert view.mode == "recording" and "█" in view.render().plain or "▇" in view.render().plain
        s.event("status", done=1, excerpt="and then we talked about " * 9 + "the warehouse rent", warning=None)
        await pilot.pause()
        line = view.render().plain
        assert "the warehouse rent" in line and len(line) <= view.content_size.width  # its end, on one line


async def test_dictation_keeps_its_own_status_during_a_meeting():
    app, _, holder = _app()
    async with app.run_test(size=SIZE) as pilot:
        await pilot.press("M")
        holder["session"].event("started", id="x", microphone="m")
        holder["engine"].emit(RecordingStarted())
        await pilot.pause()
        assert app.query_one("#state", StateView).mode == "recording"
        await pilot.press("escape")
        assert holder["engine"].cancelled and holder["session"].state == "recording"


async def test_stopping_takes_a_second_press_and_shows_the_work_after():
    app, _, holder = _app()
    async with app.run_test(size=SIZE) as pilot:
        await pilot.press("M")
        s = holder["session"]
        s.event("started", id="x", microphone="m")
        await pilot.pause()
        await pilot.press("M")
        assert "stop" not in s.calls and "again" in _notes(app)
        await pilot.press("M")
        assert s.calls[-1] == "stop"
        s.event("finishing")
        await pilot.pause()
        assert app.query_one(MeetingView).mode == "working"
        s.event("finished", id="x", name="Budget", you_open=False)
        s.event("exited", code=0, finished=True, detail="")
        await pilot.pause()
        assert not app.query_one(MeetingView).display and "Budget" in _notes(app)


async def test_a_meeting_that_cannot_start_says_why():
    app, _, holder = _app()
    async with app.run_test(size=SIZE) as pilot:
        await pilot.press("M")
        holder["session"].event("exited", code=1, finished=False, detail="another meeting is already running")
        await pilot.pause()
        assert "another meeting is already running" in _notes(app) and not app.query_one(MeetingView).display


async def test_quitting_while_recording_takes_a_second_press():
    app, _, holder = _app()
    async with app.run_test(size=SIZE) as pilot:
        await pilot.press("M")
        holder["session"].event("started", id="x", microphone="m")
        await pilot.pause()
        await pilot.press("q")
        assert app.is_running and "background" in _notes(app)
        await pilot.press("q")
        await pilot.pause()
    assert holder["session"].calls[-1] == "close"


async def test_quitting_without_a_meeting_is_immediate():
    app, _, holder = _app()
    async with app.run_test(size=SIZE) as pilot:
        await pilot.press("q")
        await pilot.pause()
        assert not app.is_running
    assert "session" not in holder


async def test_history_lists_meetings_and_opens_details():
    _meeting("Budget")
    _meeting("Hiring [draft]", minutes=20, summary=None)
    app, _, holder = _app()
    async with app.run_test(size=SIZE) as pilot:
        await pilot.press("h")
        await pilot.pause()
        assert isinstance(app.screen, MeetingsScreen)
        table = app.screen.query_one(DataTable)
        rows = [" ".join(str(c) for c in table.get_row_at(i)) for i in range(table.row_count)]
        assert "Hiring [draft]" in rows[0] and "no summary" in rows[0] and "12:30" in rows[1] and "$0.04" in rows[1]
        await pilot.press("down", "enter")
        await pilot.pause()
        details = app.screen
        assert isinstance(details, MeetingDetails)
        text = details.header_text
        for part in ("Budget", "2026-12-21 10:00", "10:12", "12:30", "2 speakers", "$0.04", "stt/x", "llm/y"):
            assert part in text
        assert "We agreed on the rent." in details.query_one(Markdown).source
        await pilot.press("o", "t", "f", "y")
        assert holder["opened"] == [("summary.md", False), ("transcript.md", False), ("summary.md", True)]
        assert "We agreed on the rent." in holder["copied"][-1]
        await pilot.press("escape")
        assert isinstance(app.screen, MeetingsScreen)
        await pilot.press("escape")
        assert not isinstance(app.screen, MeetingsScreen)


async def test_details_without_a_summary_say_how_to_get_one():
    m = _meeting("Hiring", summary=None)
    app, _, holder = _app()
    async with app.run_test(size=SIZE) as pilot:
        await pilot.press("h", "enter")
        await pilot.pause()
        assert "HTTP 500" in app.screen.header_text and f"whisperer meetings summarize {m.id}" in app.screen.header_text
        await pilot.press("o", "f")
        assert holder["opened"] == [("transcript.md", False), ("transcript.md", True)]  # the best there is


async def test_history_updates_when_a_meeting_finishes():
    app, _, holder = _app()
    async with app.run_test(size=SIZE) as pilot:
        await pilot.press("h")
        await pilot.pause()
        table = app.screen.query_one(DataTable)
        assert table.row_count == 0
        await pilot.press("M")  # works from here too
        m = _meeting()
        holder["session"].event("finished", id=m.id, name="Budget", you_open=False)
        await pilot.pause()
        assert table.row_count == 1


async def test_list_keys_cannot_touch_the_dictation_history():
    app, saved, _ = _app()
    async with app.run_test(size=SIZE) as pilot:
        await pilot.press("h")
        await pilot.press("c", "x")
        assert saved == []


async def test_meeting_switches_in_settings():
    app, saved, _ = _app()
    async with app.run_test(size=(120, 90)) as pilot:
        await pilot.press("s")
        assert isinstance(app.screen, SettingsScreen)
        assert app.screen.query_one("#meeting_label_you", Switch).value is True
        app.screen.query_one("#meeting_label_you", Switch).value = False
        await pilot.press("ctrl+s")
        assert saved == [("meeting_label_you", False)]


@pytest.mark.parametrize("codes, ran", [([0], [["open", "/x/a.md"]]),
                                        ([1, 0], [["open", "/x/a.md"], ["open", "-t", "/x/a.md"]])])
def test_open_falls_back_to_the_text_editor(monkeypatch, codes, ran):
    from pathlib import Path
    from types import SimpleNamespace

    from whisperer.tui import meetings

    calls, left = [], list(codes)
    monkeypatch.setattr(meetings.subprocess, "run",
                        lambda cmd, **kw: calls.append(cmd) or SimpleNamespace(returncode=left.pop(0), stderr=""))
    meetings.open_path(Path("/x/a.md"))
    assert calls == ran


def test_excerpt_is_cut_between_words():
    from whisperer.tui.meetings import _tail

    assert _tail("we talked about the rent", 14) == "…the rent"
    assert _tail("short", 14) == "short" and len(_tail("x" * 50, 14)) <= 14


async def test_footer_has_room_for_quit():
    app, _, _ = _app()
    async with app.run_test(size=(110, 32)) as pilot:
        await pilot.pause()
        keys = {k.action: k.region for k in app.query("FooterKey")}
        assert keys["quit"].width and keys["quit"].right <= 100  # the palette key sits at the right edge


async def test_meeting_cleanup_model_is_picked_in_settings():
    app, saved, _ = _app()
    async with app.run_test(size=(120, 90)) as pilot:
        await pilot.press("s")
        button = app.screen.query_one("#meeting_cleanup_model", Button)
        assert "same as dictation" in str(button.label) and "openai/gpt-6-luna" in str(button.label)
        button.press()
        await pilot.pause()
        assert isinstance(app.screen, ModelPicker)
        await app.workers.wait_for_complete()
        await pilot.press(*"hydrogen", "enter")
        await pilot.pause()
        assert "google/gemini-4-hydrogen" in str(button.label) and saved == []  # not before Save
        await pilot.press("ctrl+s")
        assert saved == [("meeting_cleanup_model", "google/gemini-4-hydrogen")]


async def test_meeting_cleanup_model_can_follow_dictation_again():
    config.set_value("meeting_cleanup_model", "google/gemini-4-hydrogen")
    app, saved, _ = _app()
    async with app.run_test(size=(120, 90)) as pilot:
        await pilot.press("s")
        button = app.screen.query_one("#meeting_cleanup_model", Button)
        assert "google/gemini-4-hydrogen" in str(button.label)
        button.press()
        await pilot.pause()
        await app.workers.wait_for_complete()
        options = app.screen.query_one("#options", OptionList)
        assert "Same as dictation" in str(options.get_option_at_index(0).prompt)
        assert options.get_option_at_index(options.highlighted).id == "google/gemini-4-hydrogen"
        options.highlighted = 0
        options.action_select()
        await pilot.pause()
        await pilot.press("ctrl+s")
        assert saved == [("meeting_cleanup_model", None)]
