"""Dashboard tests driven by Textual's Pilot, with a fake engine, fake model
lists, fake microphones and an in-memory 'config' (nothing real is touched)."""

from types import SimpleNamespace

import pytest
from textual.widgets import DataTable, Input, Select

from whisperer.catalog import ModelInfo
from whisperer.history import History
from whisperer.engine import (Dictation, Notice, Phase, PhaseChanged, RecordingStarted, RecordingStopped,
                              Settings)
from whisperer.tui import WhispererApp
from whisperer.tui.pickers import MicPicker, ModelPicker
from whisperer.tui.settings import SettingsScreen
from whisperer.tui.widgets import StateView

STT = [ModelInfo("microsoft/mai-transcribe-2.5", price="$0.10/h", curated=True, default=True),
       ModelInfo("elevenlabs/scribe-v2", price="$0.22/h", curated=True),
       ModelInfo("qwen/qwen3-asr-0.6b", price="$0.01/h")]
CHAT = [ModelInfo("openai/gpt-6-luna", price="$0.10 in / $0.50 out per M", curated=True, default=True),
        ModelInfo("google/gemini-4-hydrogen", price="$1.50 in / $7.50 out per M", curated=True)]


class FakeEngine:
    def __init__(self, settings, emit, fail_start=False):
        self.settings, self.emit = settings, emit
        self.level, self.recording = 0.1, False
        self.started = self.stopped = False
        self.restarts, self.fail_restart, self.fail_start = 0, False, fail_start

    def start(self):
        if self.fail_start:
            raise ValueError("bad hotkey")
        self.started = True

    def shutdown(self):
        self.stopped = True

    def cancel(self):
        self.cancelled = True
        return True

    def restart_listener(self):
        if self.fail_restart:
            raise ValueError("unknown key 'nope'")
        self.restarts += 1


def make_app(fail_start=False, history_size=200, history=None, missing=None, **settings):
    saved, copied, requested = [], [], []
    holder = {"copied": copied, "requested": requested, "missing": list(missing or [])}

    def factory(s, emit):
        holder["engine"] = FakeEngine(s, emit, fail_start)
        return holder["engine"]

    s = Settings(**{"model": "microsoft/mai-transcribe-2.5", "cleanup_model": "openai/gpt-6-luna",
                    "history_size": history_size, **settings})
    holder["history"] = history or History(history_size)  # conftest points it at a temp file
    app = WhispererApp(
        s, engine_factory=factory, history=holder["history"], copy=copied.append,
        check_permissions=lambda: list(holder["missing"]), request_permission=requested.append,
        persist=lambda k, v: saved.append((k, v)),
        fetch_models=lambda kind: (STT if kind == "stt" else CHAT, "live"),
        device_label=lambda spec: spec or "system default (MacBook Air Microphone)",
        list_inputs=lambda: [SimpleNamespace(index=0, name="MacBook Air Microphone", is_default=True),
                             SimpleNamespace(index=1, name="USB Mic", is_default=False)])
    return app, saved, holder


def row(app, name):
    return app.query_one(f"#row-{name}").plain


def dictation(**kw):
    base = dict(raw="um hi", text="Hi.", seconds=1.0, model="m", cleanup_model="c",
                stt_cost=0.001, cleanup_cost=0.0002, inserted=True)
    return Dictation(**{**base, **kw})


async def test_mount_shows_settings_and_idle_hint():
    app, _, holder = make_app(hotkey="<cmd>+<shift>+e")
    async with app.run_test(size=(110, 32)):
        assert "microsoft/mai-transcribe-2.5" in row(app, "model")
        assert "Cleanup off" in row(app, "cleanup")
        assert "system default" in row(app, "mic")
        assert "cmd+shift+e" in row(app, "hotkey")
        state = app.query_one(StateView)
        assert state.mode == "idle" and "cmd+shift+e" in state.hint
        assert holder["engine"].started
    assert holder["engine"].stopped  # shut down on exit


async def test_c_toggles_cleanup_and_saves():
    app, saved, _ = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        await pilot.press("c")
        assert app.settings.cleanup and saved == [("cleanup", True)]
        assert "on · openai/gpt-6-luna" in row(app, "cleanup")
        await pilot.press("c")
        assert not app.settings.cleanup and saved[-1] == ("cleanup", False)


async def test_engine_events_drive_state_history_and_costs():
    app, _, holder = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        emit, state = holder["engine"].emit, app.query_one(StateView)
        holder["engine"].recording = True
        emit(RecordingStarted())
        assert state.mode == "recording"
        holder["engine"].recording = False
        emit(RecordingStopped(1.0, True))
        emit(PhaseChanged(Phase.TRANSCRIBING, "microsoft/mai-transcribe-2.5"))
        assert state.mode == "working" and "transcribing with microsoft" in state.label
        emit(PhaseChanged(Phase.CLEANING, "openai/gpt-6-luna"))
        assert "cleaning up" in state.label
        emit(dictation())
        emit(PhaseChanged(Phase.IDLE))
        await pilot.pause()
        assert state.mode == "idle"
        assert app.query_one("#history", DataTable).row_count == 1
        assert app.costs_text == "last $0.00120 · session $0.0012 (1 dictation) · today $0.0012"
        emit(dictation(stt_cost=None, cleanup_cost=None, inserted=False))
        assert app.costs_text == "last n/a · session $0.0012 (2 dictations) · today $0.0012"


async def test_too_short_and_notices_do_not_crash():
    app, _, holder = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        holder["engine"].emit(RecordingStopped(0.1, False))
        holder["engine"].emit(Notice("transcription failed: HTTP 429", "error"))
        holder["engine"].emit(Notice("cleanup timed out; using raw transcript", "warn"))
        await pilot.pause()
        assert app.query_one(StateView).mode == "idle"


async def test_model_picker_search_and_select():
    app, saved, _ = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        await pilot.press("m")
        await pilot.pause()
        assert isinstance(app.screen, ModelPicker)
        await pilot.press(*"qwen")
        await pilot.press("enter")
        await pilot.pause()
        assert not isinstance(app.screen, ModelPicker)
        assert app.settings.model == "qwen/qwen3-asr-0.6b"
        assert saved == [("model", "qwen/qwen3-asr-0.6b")]
        assert "qwen/qwen3-asr-0.6b" in row(app, "model")


async def test_model_picker_arrow_keys_and_escape():
    app, saved, _ = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        await pilot.press("m")
        await pilot.pause()
        await pilot.press("escape")
        await pilot.pause()
        assert saved == [] and app.settings.model == "microsoft/mai-transcribe-2.5"
        await pilot.press("m")
        await pilot.pause()
        await pilot.press("down", "enter")  # second shortlist entry
        await pilot.pause()
        assert app.settings.model == "elevenlabs/scribe-v2"


async def test_cleanup_model_picker():
    app, saved, _ = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        await pilot.press("C")
        await pilot.pause()
        assert isinstance(app.screen, ModelPicker) and app.screen.kind == "cleanup"
        await pilot.press(*"hydrogen", "enter")
        await pilot.pause()
        assert app.settings.cleanup_model == "google/gemini-4-hydrogen"
        assert saved == [("cleanup_model", "google/gemini-4-hydrogen")]


async def test_mic_picker_named_device_then_system_default():
    app, saved, _ = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        await pilot.press("d")
        await pilot.pause()
        assert isinstance(app.screen, MicPicker)
        await pilot.press("down", "down", "enter")  # default, MacBook, USB Mic
        await pilot.pause()
        assert app.settings.device == "USB Mic" and saved == [("device", "USB Mic")]
        await pilot.press("d")
        await pilot.pause()
        await pilot.press("enter")  # system default is first
        await pilot.pause()
        assert app.settings.device is None and saved[-1] == ("device", "default")


async def test_mic_picker_blocked_while_recording():
    app, _, holder = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        holder["engine"].recording = True
        await pilot.press("d")
        await pilot.pause()
        assert not isinstance(app.screen, MicPicker)


async def test_settings_screen_saves_changes_and_restarts_hotkey():
    app, saved, holder = make_app()
    async with app.run_test(size=(110, 40)) as pilot:
        await pilot.press("s")
        await pilot.pause()
        assert isinstance(app.screen, SettingsScreen)
        app.screen.query_one("#language", Input).value = "fi"
        app.screen.query_one("#hotkey", Input).value = "<f13>"
        app.screen.query_one("#cleanup_routing", Select).value = "balanced"
        await pilot.press("ctrl+s")
        await pilot.pause()
        assert app.settings.language == "fi" and app.settings.hotkey == "<f13>"
        assert app.settings.cleanup_routing == "balanced" and ("cleanup_routing", "balanced") in saved
        assert ("language", "fi") in saved and ("hotkey", "<f13>") in saved
        assert holder["engine"].restarts == 1
        assert "f13" in app.query_one(StateView).hint


async def test_guide_editor_toggles_edits_and_resets():
    from textual.widgets import Switch, TextArea

    from whisperer.cleanup import DEFAULT_GUIDE
    from whisperer.tui.guide import GuideScreen

    app, saved, _ = make_app()
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.press("s")
        await pilot.pause()
        await pilot.click("#edit-guide")
        await pilot.pause()
        guide = app.screen
        assert isinstance(guide, GuideScreen)
        assert guide.query_one("#text", TextArea).text == DEFAULT_GUIDE
        assert "On:" in str(guide.query_one("#state").render())
        guide.query_one("#enabled", Switch).value = False
        await pilot.pause()
        assert "Off:" in str(guide.query_one("#state").render())
        guide.query_one("#text", TextArea).text = "Always write numbers as digits."
        await pilot.press("ctrl+s")
        await pilot.pause()
        assert isinstance(app.screen, SettingsScreen)
        assert "off (your own text kept)" in str(app.screen.query_one("#edit-guide").label)
        await pilot.press("ctrl+s")
        await pilot.pause()
        assert app.settings.cleanup_guide is False
        assert app.settings.cleanup_guide_text == "Always write numbers as digits."
        assert ("cleanup_guide", False) in saved
        saved.clear()
        # Reset to the built-in text: stored as None (follows future built-in updates).
        await pilot.press("s")
        await pilot.pause()
        await pilot.click("#edit-guide")
        await pilot.pause()
        await pilot.click("#reset")
        await pilot.press("ctrl+s")
        await pilot.pause()
        await pilot.press("ctrl+s")
        await pilot.pause()
        assert app.settings.cleanup_guide_text is None and ("cleanup_guide_text", None) in saved


async def test_settings_bad_hotkey_is_reverted():
    app, saved, holder = make_app()
    async with app.run_test(size=(110, 40)) as pilot:
        holder["engine"].fail_restart = True
        await pilot.press("s")
        await pilot.pause()
        app.screen.query_one("#hotkey", Input).value = "<nope>"
        app.screen.query_one("#language", Input).value = "en"
        await pilot.press("ctrl+s")
        await pilot.pause()
        assert app.settings.hotkey == "<ctrl>+<alt>+<space>"
        assert not any(k == "hotkey" for k, _ in saved)
        assert ("language", "en") in saved  # other changes still apply


async def test_settings_cancel_changes_nothing():
    app, saved, _ = make_app()
    async with app.run_test(size=(110, 40)) as pilot:
        await pilot.press("s")
        await pilot.pause()
        app.screen.query_one("#language", Input).value = "sv"
        await pilot.press("escape")
        await pilot.pause()
        assert saved == [] and app.settings.language is None


async def test_failed_engine_start_keeps_app_running():
    app, _, _ = make_app(fail_start=True)
    async with app.run_test(size=(110, 32)) as pilot:
        await pilot.press("c")
        assert app.settings.cleanup


@pytest.mark.parametrize("spec, shown", [("<ctrl>+<alt>+<space>", "ctrl+alt+space"), ("<f13>", "f13")])
def test_pretty_hotkey(spec, shown):
    from whisperer.tui.widgets import pretty_hotkey
    assert pretty_hotkey(spec) == shown


# ---------------------------------------------------------------- history


async def test_saved_history_is_loaded_on_start():
    h = History(200)
    h.add(dictation(text="from yesterday's session"))
    h.add(dictation(text="earlier today"))
    app, _, _ = make_app(history=h)
    async with app.run_test(size=(110, 32)):
        table = app.query_one("#history", DataTable)
        assert table.row_count == 2
        assert [e.text for e in app.entries] == ["from yesterday's session", "earlier today"]
        assert "keeping the last 200" in str(app.query_one("#history-title").render())


async def test_new_dictations_are_saved_and_trimmed():
    app, _, holder = make_app(history_size=2)
    async with app.run_test(size=(110, 32)) as pilot:
        for t in ("one", "two", "three"):
            holder["engine"].emit(dictation(text=t))
        await pilot.pause()
        assert [e.text for e in holder["history"].load()] == ["two", "three"]
        assert [e.text for e in app.entries] == ["two", "three"]
        assert app.query_one("#history", DataTable).row_count == 2


async def test_history_size_zero_shows_session_but_saves_nothing():
    app, _, holder = make_app(history_size=0)
    async with app.run_test(size=(110, 32)) as pilot:
        holder["engine"].emit(dictation(text="secret"))
        await pilot.pause()
        assert app.query_one("#history", DataTable).row_count == 1
        assert holder["history"].load() == [] and not holder["history"].path.exists()
        assert "today" not in app.costs_text


async def test_copy_selected_entry_and_raw():
    app, _, holder = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        holder["engine"].emit(dictation(raw="um first", text="First."))
        holder["engine"].emit(dictation(raw="um second", text="Second."))
        await pilot.pause()
        await pilot.press("y")
        assert holder["copied"] == ["Second."]  # cursor sits on the newest
        await pilot.press("r")
        assert holder["copied"][-1] == "um second"
        app.query_one("#history", DataTable).move_cursor(row=0)
        await pilot.press("y")
        assert holder["copied"][-1] == "First."


async def test_enter_on_table_copies():
    app, _, holder = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        holder["engine"].emit(dictation(text="Enter copies me."))
        await pilot.pause()
        app.query_one("#history", DataTable).focus()
        await pilot.press("enter")
        assert holder["copied"] == ["Enter copies me."]


async def test_delete_entry_removes_it_from_file_and_table():
    app, _, holder = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        holder["engine"].emit(dictation(text="keep"))
        holder["engine"].emit(dictation(text="oops, private"))
        await pilot.pause()
        await pilot.press("x")
        await pilot.pause()
        assert [e.text for e in holder["history"].load()] == ["keep"]
        assert app.query_one("#history", DataTable).row_count == 1


async def test_copy_and_delete_with_empty_history_do_nothing():
    app, _, holder = make_app()
    async with app.run_test(size=(110, 32)) as pilot:
        await pilot.press("y", "r", "x")
        assert holder["copied"] == []


async def test_changing_history_size_in_settings_trims_and_saves():
    h = History(200)
    for t in ("a", "b", "c", "d"):
        h.add(dictation(text=t))
    app, saved, _ = make_app(history=h)
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.press("s")
        await pilot.pause()
        app.screen.query_one("#history_size", Input).value = "2"
        await pilot.press("ctrl+s")
        await pilot.pause()
        assert ("history_size", 2) in saved and app.settings.history_size == 2
        assert [e.text for e in h.load()] == ["c", "d"]
        assert [e.text for e in app.entries] == ["c", "d"]


# ---------------------------------------------------------------- permissions

from whisperer.permissions import PERMISSIONS  # noqa: E402


async def test_no_permission_clutter_when_all_granted():
    app, _, _ = make_app()
    async with app.run_test(size=(110, 32)):
        assert not app.query_one("#permissions").display
        assert app.check_action("fix_permissions", ()) is False  # hidden from the footer
        assert app._permission_timer is None  # not even polling


async def test_missing_permissions_shown_then_disappear_when_granted():
    app, _, holder = make_app(missing=[PERMISSIONS["input_monitoring"], PERMISSIONS["accessibility"]])
    async with app.run_test(size=(110, 32)) as pilot:
        line = app.query_one("#permissions")
        assert line.display
        text = str(line.render())
        assert "TestTerm needs Input Monitoring (hotkey) and Accessibility (pasting)" in text
        assert app.check_action("fix_permissions", ()) is True
        await pilot.press("p")
        assert holder["requested"] == ["input_monitoring"]
        holder["missing"].clear()  # user flips the switches
        app.check_permissions()
        await pilot.pause()
        assert not line.display and app._permission_timer is None
        assert holder["engine"].restarts == 1  # listener re-created after Input Monitoring grant
        assert app.check_action("fix_permissions", ()) is False


LONG = ("Okay so the plan for the release is that we first freeze the branch on Wednesday, then run the "
        "full regression suite overnight and if it passes we tag it Thursday morning.\nSecond paragraph here.")


@pytest.mark.parametrize("width", [60, 100, 160])
async def test_long_history_text_is_one_line_with_cost_visible(width):
    app, _, holder = make_app()
    async with app.run_test(size=(width, 30)) as pilot:
        await pilot.pause()
        holder["engine"].emit(dictation(text=LONG, raw="um " + LONG))
        await pilot.pause()
        table = app.query_one("#history", DataTable)
        cells = table.get_row_at(0)
        text = cells[1]
        assert "\n" not in text.plain and "…" in text.plain
        assert text.plain.endswith("✦")  # the cleaned marker survives truncation
        assert len(text.plain) <= app.text_width()
        assert cells[2] == "$0.00120"
        assert sum(c.get_render_width(table) for c in table.ordered_columns) <= table.size.width
        assert table.virtual_size.width <= table.size.width  # no horizontal scrolling


async def test_show_more_opens_full_text_and_copies():
    from whisperer.tui.fulltext import FullTextScreen

    app, _, holder = make_app()
    async with app.run_test(size=(100, 30)) as pilot:
        await pilot.pause()
        holder["engine"].emit(dictation(text=LONG, raw="um " + LONG))
        await pilot.pause()
        await pilot.press("v")
        await pilot.pause()
        assert isinstance(app.screen, FullTextScreen)
        assert "Second paragraph here." in str(app.screen.query_one("#text").render())
        assert "um Okay" in str(app.screen.query_one("#raw").render())
        await pilot.press("r")
        assert holder["copied"] == ["um " + LONG]
        await pilot.press("escape")
        await pilot.pause()
        assert not isinstance(app.screen, FullTextScreen)


async def test_keyterms_editor_saves_file_and_updates_settings():
    from textual.widgets import TextArea

    from whisperer import config
    from whisperer.tui.keyterms import KeytermsScreen

    app, _, _ = make_app()
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.pause()
        assert "Terms" in row(app, "keyterms") and "none" in row(app, "keyterms")
        await pilot.press("k")
        await pilot.pause()
        editor = app.screen
        assert isinstance(editor, KeytermsScreen) and "# whisperer key terms" in editor.query_one(TextArea).text
        editor.query_one(TextArea).text = "# mine\nKvasir\nJyrki Väänänen  # a person\n"
        await pilot.pause()
        assert "2 terms" in str(editor.query_one("#count").render())
        await pilot.press("ctrl+s")
        await pilot.pause()
        assert config.KEYTERMS_FILE.read_text() == "# mine\nKvasir\nJyrki Väänänen  # a person\n"
        assert app.settings.keyterms == ["Kvasir", "Jyrki Väänänen"]
        assert "2 terms: Kvasir, Jyrki Väänänen" in row(app, "keyterms")


async def test_keyterms_reachable_from_settings_and_cancel_keeps_file():
    from textual.widgets import TextArea

    from whisperer import config
    from whisperer.tui.keyterms import KeytermsScreen

    config.KEYTERMS_FILE.parent.mkdir(parents=True, exist_ok=True)
    config.KEYTERMS_FILE.write_text("Hexbloom\n")
    app, _, _ = make_app()
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.press("s")
        await pilot.pause()
        await pilot.click("#edit-keyterms")
        await pilot.pause()
        assert isinstance(app.screen, KeytermsScreen)
        app.screen.query_one(TextArea).text = "changed"
        await pilot.press("escape")
        await pilot.pause()
        assert isinstance(app.screen, SettingsScreen)
        assert config.KEYTERMS_FILE.read_text() == "Hexbloom\n"


async def test_escape_stops_the_dictation_in_progress():
    app, saved, holder = make_app()
    async with app.run_test(size=(110, 40)) as pilot:
        await pilot.press("escape")
        assert getattr(holder["engine"], "cancelled", False)


async def test_keyterms_switch_off_saves_config_and_shows_in_panel():
    from textual.widgets import Switch

    from whisperer import config

    config.KEYTERMS_FILE.parent.mkdir(parents=True, exist_ok=True)
    config.KEYTERMS_FILE.write_text("Kvasir\n")
    app, saved, _ = make_app(keyterms=["Kvasir"])
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.press("k")
        await pilot.pause()
        app.screen.query_one("#enabled", Switch).value = False
        await pilot.pause()
        assert "Off: not sent" in str(app.screen.query_one("#state").render())
        await pilot.press("ctrl+s")
        await pilot.pause()
        assert app.settings.use_keyterms is False and ("use_keyterms", False) in saved
        assert "off (1 term kept)" in row(app, "keyterms")
        assert config.KEYTERMS_FILE.read_text() == "Kvasir\n"


async def test_model_picker_starts_on_the_current_model():
    from textual.widgets import OptionList

    app, saved, _ = make_app(model="elevenlabs/scribe-v2")
    async with app.run_test(size=(110, 32)) as pilot:
        await pilot.press("m")
        await pilot.pause()
        options = app.screen.query_one("#options", OptionList)
        assert options.get_option_at_index(options.highlighted).id == "elevenlabs/scribe-v2"
        await pilot.press("enter")  # Enter keeps the current model instead of picking row 0
        await pilot.pause()
        assert app.settings.model == "elevenlabs/scribe-v2" and saved == []


async def run_update(monkeypatch, check, install=None, close_early=False):
    """Press Settings → check for updates with update.check/install replaced;
    returns (button label, button disabled, notifications, installed tags).
    close_early: press Esc while the install runs."""
    import threading

    from textual.widgets import Button

    from whisperer import update
    installed, notes, started, release = [], [], threading.Event(), threading.Event()

    def fake_install(found):
        started.set()
        if close_early:
            release.wait(5)
        installed.append(found.latest)
        return (install or (lambda found: found.latest.removeprefix("v")))(found)
    monkeypatch.setattr(update, "check", check)
    monkeypatch.setattr(update, "install", fake_install)
    app, _, _ = make_app()
    monkeypatch.setattr(app, "notify", lambda msg, **kw: notes.append((kw.get("severity"), msg)))
    async with app.run_test(size=(110, 44)) as pilot:
        await pilot.press("s")
        await pilot.pause()
        await pilot.click("#check-updates")
        if close_early:
            assert started.wait(5)
            await pilot.press("escape")
            await pilot.pause()
            release.set()
        await app.workers.wait_for_complete()
        await pilot.pause()
        assert app.is_running
        if close_early:
            assert not isinstance(app.screen, SettingsScreen)
            return None, None, notes, installed
        button = app.screen.query_one("#check-updates", Button)
        return str(button.label), button.disabled, notes, installed


def newer():
    from whisperer import update
    return update.Check("0.2.0", "v0.3.0", "ssh://x")


async def test_settings_update_installs_and_tells(monkeypatch):
    label, disabled, notes, installed = await run_update(monkeypatch, newer)
    assert installed == ["v0.3.0"] and "installed 0.3.0" in label and disabled
    assert notes == [("information", "whisperer 0.3.0 is installed and starts next time you open whisperer.")]


async def test_settings_update_when_up_to_date_installs_nothing(monkeypatch):
    from whisperer import update
    label, disabled, notes, installed = await run_update(
        monkeypatch, lambda: update.Check("0.3.0", "v0.3.0", "ssh://x"))
    assert "up to date" in label and not disabled and notes == [] and installed == []


@pytest.mark.parametrize("error, shown", [
    ("UpdateError", "Permission denied (publickey)"),
    ("OSError", "OSError"),  # anything unexpected is reported, not raised into the dashboard
])
async def test_settings_update_errors_are_reported(monkeypatch, error, shown):
    from whisperer import update

    def install(found):
        raise (update.UpdateError if error == "UpdateError" else OSError)("Permission denied (publickey)")
    label, disabled, notes, _ = await run_update(monkeypatch, newer, install)
    assert "update failed" in label and not disabled
    assert len(notes) == 1 and notes[0][0] == "error" and shown in notes[0][1]


async def test_settings_closed_during_install_still_tells_the_outcome(monkeypatch):
    _, _, notes, installed = await run_update(monkeypatch, newer, close_early=True)
    assert installed == ["v0.3.0"] and notes and "0.3.0 is installed" in notes[0][1]
