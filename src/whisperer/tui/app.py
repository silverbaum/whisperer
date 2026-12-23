"""Full-screen dashboard: listens for the global hotkey through the engine,
shows live state, recent dictations and cost, and lets you change models,
cleanup and the microphone without editing config.toml."""

from __future__ import annotations

import os
import threading
import time
from dataclasses import replace
from datetime import date
from typing import Callable

from rich.text import Text
from textual import on
from textual.app import App, ComposeResult
from textual.binding import Binding
from textual.containers import Vertical
from textual.message import Message
from textual.widgets import DataTable, Footer, Input, Label, Static

from .. import catalog, permissions
from ..cleanup import effective_reasoning
from ..config import env_name, set_value
from ..history import Entry, History
from ..engine import (Dictation, Engine, Event, Notice, Phase, PhaseChanged, RecordingStarted,
                      RecordingStopped, Settings)
from .fulltext import FullTextScreen, RecleanResult
from ..meeting import session
from ..meeting.session import MeetingSession
from .keyterms import KeytermsScreen
from .meetings import MeetingDetails, MeetingsScreen, MeetingView, open_path
from .onboarding import OnboardingScreen
from .pickers import DEFAULT_ID, MicPicker, ModelPicker
from .settings import SettingsScreen
from .widgets import SettingRow, StateView, pretty_hotkey


def _device_label(spec: str | None) -> str:
    from ..devices import _match, list_inputs

    devs = list_inputs()
    if spec and spec.casefold() != "default":
        dev = _match(spec, devs)
        if dev:
            return dev.name
        missing = f"'{spec}' not connected, using "
    else:
        missing = ""
    default = next((d.name for d in devs if d.is_default), "none")
    return f"{missing}system default ({default})"


def _persist(key: str, value) -> str | None:
    """Save to config.toml. Returns a warning if an env var will override it."""
    set_value(key, value)
    if os.environ.get(env_name(key)):
        return f"saved, but {env_name(key)} is set and overrides config.toml on the next launch"
    return None


def money(v: float | None, digits: int = 5) -> str:
    return "n/a" if v is None else f"${v:.{digits}f}"


class _EngineEvent(Message):
    """Non-blocking bridge from engine threads onto Textual's message queue."""

    def __init__(self, event: Event) -> None:
        super().__init__()
        self.event = event


class _MeetingEvent(Message):
    """The same for the meeting process's reader thread."""

    def __init__(self, event: dict) -> None:
        super().__init__()
        self.event = event


class _DevicesChanged(Message):
    """Non-blocking bridge from CoreAudio's HAL thread onto Textual's message queue."""


class WhispererApp(App):
    TITLE = "whisperer"
    CSS = """
    Screen { layout: vertical; }
    #title { text-style: bold; color: $accent; padding: 0 1; }
    #panel { height: auto; border: round $panel; padding: 0 1; }
    StateView { border: round $panel; }
    #history-title { text-style: bold; padding: 0 1; }
    #history-filter { display: none; margin: 0 1; }
    #history { height: 1fr; border: round $panel; }
    #costs { height: 1; padding: 0 1; color: $text-muted; }
    #permissions { height: auto; padding: 0 1; background: $warning 15%; color: $warning; }
    """
    SESSION_HISTORY_CAP = 200
    CONFIRM_S = 4.0  # seconds to press a key again for what can't be undone
    MIC_REFRESH_DEBOUNCE = 0.15  # seconds: coalesce macOS devices + default-input bursts
    BINDINGS = [
        Binding("escape", "stop", "Stop", show=False),  # the status line says so while busy
        Binding("m", "pick_model", "Model"),
        Binding("c", "toggle_cleanup", "Cleanup on/off"),
        Binding("C", "pick_cleanup_model", "Cleanup model", key_display="shift+c", show=False),  # in the panel
        Binding("d", "pick_mic", "Mic"),
        Binding("k", "edit_keyterms", "Key terms", show=False),  # shown in the panel
        Binding("M", "meeting", "Meeting", key_display="shift+m"),
        Binding("h", "meetings", "Meetings"),
        Binding("s", "settings", "Settings"),
        Binding("/", "filter_history", "Filter", show=False),  # listed in the History title
        Binding("y", "copy", "Copy", show=False),
        Binding("r", "copy_raw", "Copy raw", show=False),
        Binding("R", "retry_failed", "Retry failed", key_display="shift+r", show=False),
        Binding("x", "delete_entry", "Delete entry", show=False),
        Binding("v", "show_full", "Show more", show=False),
        Binding("p", "fix_permissions", "Fix permissions", show=False),  # the warning line says so
        Binding("q", "quit", "Quit"),
        Binding("ctrl+c", "quit", "Quit", show=False, priority=True),
    ]

    def __init__(self, settings: Settings, *,
                 engine_factory: Callable[[Settings, Callable[[Event], None]], Engine] = Engine,
                 persist: Callable[[str, object], str | None] = _persist,
                 fetch_models: Callable = catalog.fetch_models,
                 device_label: Callable[[str | None], str] = _device_label,
                 list_inputs: Callable | None = None,
                 watch_inputs: Callable[[Callable[[], None]], object] | None = None,
                 history: History | None = None,
                 copy: Callable[[str], None] | None = None,
                 reclean: Callable[[Entry], RecleanResult | tuple[str, str | None]] | None = None,
                 check_permissions: Callable[[], list] | None = None,
                 request_permission: Callable[[str], None] | None = None,
                 meeting_factory: Callable[[Callable[[dict], None]], MeetingSession] = MeetingSession,
                 onboarding: bool = False,
                 onboarding_kwargs: dict | None = None) -> None:
        super().__init__()
        self.settings = settings
        self._engine_factory = engine_factory
        self._persist = persist
        self._fetch_models = fetch_models
        self._device_label = device_label
        self._list_inputs = list_inputs
        self._watch_inputs = watch_inputs
        self.history = history if history is not None else History(settings.history_size)
        self._copy = copy
        self._reclean = reclean
        # Looked up at call time so tests can stub the module functions.
        # Re-checks only what is still missing, so polling gets cheaper as grants arrive.
        self._check_permissions = check_permissions or (
            lambda: permissions.missing(only=[p.key for p in self.missing] or None))
        self._request_permission = request_permission or (lambda key: permissions.request(key))
        self._meeting_factory = meeting_factory
        self._summarize_meeting = session.summarize
        self._open_path = open_path
        self.meeting: MeetingSession | None = None
        self._meeting_note = ""  # the meeting process's last message, to not repeat it
        self._confirm: tuple[str, float] = ("", 0.0)
        self.missing: list = []
        self._permission_timer = None
        self._device_watcher = None
        self._mic_refresh_timer = None
        self.onboarding = onboarding
        self._onboarding_kwargs = onboarding_kwargs or {}
        self.engine: Engine | None = None
        self._engine_started = False
        self._thread_id: int | None = None
        self._last_phase: tuple[Phase, str] | None = None
        self.entries: list[Entry] = []  # all loaded/session entries, oldest first
        self._shown: list[Entry] = []  # filtered slice currently in the DataTable
        self._filter_query = ""
        self.session_cost = 0.0
        self.session_count = 0
        self.last_cost: float | None = None
        self.last_time: float | None = None  # seconds from end of recording to paste

    # ------------------------------------------------------------ layout

    def compose(self) -> ComposeResult:
        yield Static("whisperer · dictate anywhere", id="title")
        yield Static("", id="permissions")
        with Vertical(id="panel"):
            yield SettingRow(id="row-model")
            yield SettingRow(id="row-cleanup")
            yield SettingRow(id="row-mic")
            yield SettingRow(id="row-keyterms")
            yield SettingRow(id="row-hotkey")
        yield StateView(id="state")
        yield MeetingView(level=lambda: self.meeting.level if self.meeting else 0.0, id="meeting")
        yield Label("History", id="history-title")
        filter_input = Input(placeholder="Filter history… (Esc clears)", id="history-filter")
        filter_input.can_focus = False
        yield filter_input
        yield DataTable(id="history", cursor_type="row", zebra_stripes=True)
        yield Static("", id="costs")
        yield Footer()

    def on_mount(self) -> None:
        self._thread_id = threading.get_ident()
        self.entries = self.history.load()
        self.rebuild_table()
        self.refresh_panel()
        self.refresh_costs()
        self.engine = self._engine_factory(self.settings, self._from_engine)
        if self._copy is not None and hasattr(self.engine, "_copy"):
            self.engine._copy = self._copy
        self.query_one(StateView).level = lambda: self.engine.level if self.engine else 0.0
        self.show_idle()
        if self.onboarding:
            self.query_one("#permissions", Static).display = False
            ob_kw = dict(self._onboarding_kwargs)
            if "test_recorder" not in ob_kw and hasattr(self.engine, "start_mic_test"):
                ob_kw.setdefault("start_mic_test", self.engine.start_mic_test)
                ob_kw.setdefault("stop_mic_test", self.engine.stop_mic_test)
                ob_kw.setdefault("mic_level", lambda: self.engine.level)
            self.push_screen(OnboardingScreen(
                hotkey=self.settings.hotkey, device=self.settings.device, list_inputs=self._list_inputs,
                check_permissions=self._check_permissions, request_permission=self._request_permission,
                **ob_kw), self._onboarded)
        else:
            self._start_engine()
            self.check_permissions()
            self._start_device_watcher()

    def _start_engine(self) -> None:
        if self.engine is None or self._engine_started:
            return
        self._engine_started = True
        try:
            self.engine.start()
        except Exception as e:  # bad hotkey spec, listener failure
            self.notify(f"hotkey listener failed: {e}", severity="error", timeout=15)

    def _start_device_watcher(self) -> None:
        if self._device_watcher is not None:
            return
        watch = self._watch_inputs
        if watch is None:
            from ..devices import watch_inputs
            watch = watch_inputs
        try:
            self._device_watcher = watch(self._on_devices_changed)
        except Exception:
            self._device_watcher = None

    def _on_devices_changed(self) -> None:
        """CoreAudio HAL callback (runs on CoreAudio's thread): post without blocking
        so HAL removal on unmount or list_inputs() on the UI thread can never deadlock."""
        if not self.is_running:
            return
        try:
            self.post_message(_DevicesChanged())
        except RuntimeError:  # loop closed during shutdown
            pass

    @on(_DevicesChanged)
    def _schedule_mic_refresh(self) -> None:
        if not self.is_running:
            return
        if self._mic_refresh_timer is not None:
            self._mic_refresh_timer.stop()
        self._mic_refresh_timer = self.set_timer(self.MIC_REFRESH_DEBOUNCE, self.refresh_mic)

    def refresh_mic(self) -> None:
        self._mic_refresh_timer = None
        if not self.is_mounted:
            return
        self.query_one("#row-mic", SettingRow).show("Mic", self._device_label(self.settings.device), "d change")

    def _onboarded(self, result: dict | None) -> None:
        self.onboarding = False
        if result:
            device = result["device"]
            self.settings.device = None if device == "default" else device
            warning = self._persist("device", device)  # also creates config.toml on first run
            self.refresh_panel()
            self.notify(f"Ready. Press {pretty_hotkey(self.settings.hotkey)} in any app to dictate.", timeout=6)
            if warning:
                self.notify(warning, severity="warning")
        self._start_engine()
        self.check_permissions()
        self._start_device_watcher()

    def on_unmount(self) -> None:
        if self.meeting is not None:
            self.meeting.close()  # it finishes the meeting on its own
        if self._mic_refresh_timer is not None:
            self._mic_refresh_timer.stop()
            self._mic_refresh_timer = None
        if self._device_watcher is not None:
            self._device_watcher.stop()
            self._device_watcher = None
        if self.engine is not None and self._engine_started:
            self.engine.shutdown()

    # ------------------------------------------------------------ display

    def show_idle(self) -> None:
        self._last_phase = None
        self.query_one(StateView).idle(f"Press {pretty_hotkey(self.settings.hotkey)} in any app to dictate")

    def refresh_panel(self) -> None:
        s = self.settings
        q = self.query_one
        q("#row-model", SettingRow).show("Model", s.model, "m change")
        route = "" if s.cleanup_routing == "auto" else f", {s.cleanup_routing} provider"
        thinking = (f"auto: {effective_reasoning(s.cleanup_model, 'auto')}"
                    if s.cleanup_reasoning == "auto" else s.cleanup_reasoning)
        cleanup = f"on · {s.cleanup_model} (thinking {thinking}{route})" if s.cleanup else "off"
        q("#row-cleanup", SettingRow).show("Cleanup", cleanup, "c toggle · shift+c model")
        q("#row-mic", SettingRow).show("Mic", self._device_label(s.device), "d change")
        n = len(s.keyterms)
        terms = f"{n} term{'s' * (n != 1)}: " + ", ".join(s.keyterms) if n else "none"
        if n and not s.use_keyterms:
            terms = f"off ({n} term{'s' * (n != 1)} kept)"
        if len(terms) > 50:
            terms = terms[:49] + "…"
        q("#row-keyterms", SettingRow).show("Terms", terms, "k edit")
        how = "hold while speaking" if s.mode == "hold" else "press to start, again to stop"
        q("#row-hotkey", SettingRow).show("Hotkey", f"{pretty_hotkey(s.hotkey)} ({how})", "s settings")

    def refresh_costs(self) -> None:
        n = self.session_count
        last = f"last {money(self.last_cost)}" + (f" in {self.last_time:.1f}s" if self.last_time is not None else "")
        parts = [last, f"session {money(self.session_cost, 4)} ({n} dictation{'s' * (n != 1)})"]
        if self.history.size:
            today = date.today()
            today_cost = sum(e.cost or 0.0 for e in self.entries if e.when.date() == today)
            parts.append(f"today {money(today_cost, 4)}")
        self.costs_text = " · ".join(parts)
        self.query_one("#costs", Static).update(self.costs_text)

    # Fixed-width columns plus cell padding (1 each side), the table border and
    # a vertical scrollbar: what's left goes to the one-line text column.
    WHEN_W, COST_W, CHROME_W = 6, 9, 2 * 3 + 2 + 2

    def text_width(self) -> int:
        return max(20, self.size.width - self.WHEN_W - self.COST_W - self.CHROME_W)

    def _row(self, e: Entry) -> tuple:
        when = e.when
        stamp = when.strftime("%H:%M") if when.date() == date.today() else when.strftime("%b %d")
        width = self.text_width()
        tail = Text()
        if e.cleaned:
            tail.append("  ✦", style="dim")  # cleaned up
        if not e.inserted:
            tail.append("  (not inserted)", style="red")
        text = Text(" ".join(e.text.split()), no_wrap=True)  # one line, newlines folded
        text.truncate(max(8, width - len(tail)), overflow="ellipsis")
        text.append_text(tail)
        text.truncate(width, overflow="ellipsis")
        return stamp, text, money(e.cost)

    def on_resize(self, event) -> None:
        if self.is_mounted and self._text_width != self.text_width():
            self.rebuild_table()

    _text_width = 0

    def _matches_filter(self, e: Entry) -> bool:
        q = self._filter_query
        if not q:
            return True
        return q in e.text.casefold() or q in e.raw.casefold()

    def rebuild_table(self) -> None:
        table = self.query_one("#history", DataTable)
        cursor = table.cursor_row if table.row_count else None
        table.clear(columns=True)
        self._text_width = self.text_width()
        table.add_column("when", width=self.WHEN_W)
        table.add_column("text", key="text", width=self._text_width)
        table.add_column("cost", width=self.COST_W)
        self._shown = [e for e in self.entries if self._matches_filter(e)]
        for i, e in enumerate(self._shown):
            table.add_row(*self._row(e), key=str(i))
        if self._shown:
            keep = cursor is not None and cursor < len(self._shown) - 1
            table.move_cursor(row=cursor if keep else len(self._shown) - 1)
        self.refresh_history_title()

    def refresh_history_title(self) -> None:
        shown, total = len(self._shown), len(self.entries)
        count = f"{shown}/{total} matching" if self._filter_query else f"{total} shown"
        kept = f"keeping the last {self.history.size}" if self.history.size else "not saved (history_size = 0)"
        self.query_one("#history-title", Label).update(
            f"History · {count} · {kept} · / filter · v show more · enter/y copy · r copy raw · x delete")

    def add_history(self, d: Dictation) -> None:
        entry = self.history.add(d) or Entry.from_dictation(d)
        self.entries.append(entry)
        cap = self.history.size or self.SESSION_HISTORY_CAP
        if len(self.entries) > cap:
            self.entries = self.entries[-cap:]
            self.rebuild_table()
            return
        if not self._matches_filter(entry):
            self.refresh_history_title()
            return
        self._shown.append(entry)
        table = self.query_one("#history", DataTable)
        table.add_row(*self._row(entry), key=str(len(self._shown) - 1))
        table.move_cursor(row=table.row_count - 1)
        self.refresh_history_title()

    # ------------------------------------------------------------ permissions

    def check_permissions(self) -> None:
        """Show one warning line while something is missing; nothing otherwise.
        Rechecks every 2 s until all are granted, then stops."""
        before = {p.key for p in self.missing}
        self.missing = self._check_permissions()
        now = {p.key for p in self.missing}
        line = self.query_one("#permissions", Static)
        line.display = bool(self.missing)
        if self.missing:
            line.update(f"⚠ {permissions.summary(self.missing)} · press p to fix")
            if self._permission_timer is None:
                self._permission_timer = self.set_interval(2, self.check_permissions)
        elif self._permission_timer is not None:
            self._permission_timer.stop()
            self._permission_timer = None
        if "input_monitoring" in before - now and self.engine is not None:
            try:
                self.engine.restart_listener()  # a fresh event tap picks up the grant
            except Exception:
                pass
        if before and not now:
            self.notify("Permissions granted", timeout=3)
        self.refresh_bindings()

    def check_action(self, action: str, parameters: tuple) -> bool | None:
        if action == "fix_permissions":
            return bool(self.missing)  # hidden from the footer once all are granted
        return True

    def action_fix_permissions(self) -> None:
        if not self.missing:
            return
        p = self.missing[0]
        self._request_permission(p.key)
        extra = " You may need to restart it afterwards." if p.key == "input_monitoring" else ""
        self.notify(f"Turn on {permissions.host_app()} under {p.name} in System Settings.{extra}",
                    timeout=10)

    # ------------------------------------------------------------ engine events

    def _from_engine(self, event: Event) -> None:
        """Engine callbacks arrive on its threads; hop onto the UI thread without blocking
        so Engine.shutdown() in on_unmount() can never deadlock with whisperer-audio."""
        if not self.is_running:
            return
        if threading.get_ident() == self._thread_id:
            self.handle_event(event)
            return
        try:
            self.post_message(_EngineEvent(event))
        except RuntimeError:  # loop closed during shutdown
            pass

    @on(_EngineEvent)
    def _on_engine_event(self, message: _EngineEvent) -> None:
        self.handle_event(message.event)

    def handle_event(self, event: Event) -> None:
        state = self.query_one(StateView)
        if isinstance(event, RecordingStarted):
            self._last_phase = None
            state.recording()
        elif isinstance(event, RecordingStopped):
            if not event.accepted:
                self.notify(f"Too short ({event.seconds:.1f}s), ignored", timeout=3)
                self.show_idle()
        elif isinstance(event, PhaseChanged):
            if event.phase is Phase.IDLE:
                if not (self.engine and self.engine.recording):
                    self.show_idle()
            elif not (self.engine and self.engine.recording):
                key = (event.phase, event.model)
                reset = key != self._last_phase
                self._last_phase = key
                q = f" ({event.queued} queued)" if event.queued else ""
                state.working(f"{event.phase.value} with {event.model}{q}…", reset_timer=reset)
        elif isinstance(event, Dictation):
            self.session_cost += event.cost or 0.0
            self.session_count += 1
            self.last_cost = event.cost
            self.last_time = event.total_s
            self.add_history(event)
            self.refresh_costs()
        elif isinstance(event, Notice):
            severity = {"error": "error", "warn": "warning"}.get(event.level, "information")
            msg = event.message + (" (press shift+r to retry)" if event.retryable else "")
            self.notify(msg, severity=severity, timeout=8 if severity != "information" else 4)

    # ------------------------------------------------------------ meetings

    def _again(self, what: str, message: str) -> bool:
        """True on the second press within CONFIRM_S; the first shows `message`."""
        last, at = self._confirm
        now = time.monotonic()
        if last == what and now - at < self.CONFIRM_S:
            self._confirm = ("", 0.0)
            return True
        self._confirm = (what, now)
        self.notify(message, severity="warning", timeout=self.CONFIRM_S)
        return False

    def action_meeting(self) -> None:
        """Start a meeting, or stop the one being recorded."""
        state = self.meeting.state if self.meeting else "idle"
        if state == "finishing":
            self.notify("The last meeting is still being written", timeout=3)
        elif state != "idle":
            if self._again("stop", "Press shift+m again to stop the meeting"):
                self.meeting.stop()
                self.query_one(MeetingView).working("writing the meeting's transcript and summary…")
        else:
            if self.meeting is None:
                self.meeting = self._meeting_factory(self._from_meeting)
            self._meeting_note = ""
            self.query_one(MeetingView).working("starting the meeting recorder…")
            self.meeting.start(self.settings.device)

    def _from_meeting(self, event: dict) -> None:
        if not self.is_running:
            return
        if threading.get_ident() == self._thread_id:
            self.handle_meeting_event(event)
            return
        try:
            self.post_message(_MeetingEvent(event))
        except RuntimeError:  # loop closed during shutdown
            pass

    @on(_MeetingEvent)
    def _on_meeting_event(self, message: _MeetingEvent) -> None:
        self.handle_meeting_event(message.event)

    def handle_meeting_event(self, event: dict) -> None:
        # The bar lives on the main screen, whichever screen is on top.
        view = self.screen_stack[0].query_one(MeetingView)
        kind = event["event"]
        if kind == "started":
            if self.meeting.state == "recording":  # not if it was stopped meanwhile
                view.recording()
        elif kind == "status":
            view.excerpt, view.warning = event.get("excerpt"), event.get("warning")
        elif kind == "finishing":
            view.working("writing the meeting's transcript and summary…", reset_timer=False)
        elif kind == "message":
            self._meeting_note = event["text"]
            self.notify(event["text"], title="Meeting", timeout=8, markup=False)
        elif kind == "finished":
            more = (" To name the speakers: h, enter, s." if event.get("you_open") else "")
            self.notify(f"{event['name']} is saved; h shows the meetings.{more}", title="Meeting",
                        timeout=15 if more else 6, markup=False)
        elif kind == "exited":
            view.idle()
            if not event["finished"] and event["detail"] != self._meeting_note:
                self.notify(event["detail"] or f"the recorder stopped (exit {event['code']})", title="Meeting",
                            severity="error", timeout=12, markup=False)
        if kind in ("started", "finishing", "finished", "exited"):
            self.reload_meetings()

    def reload_meetings(self) -> None:
        for screen in self.screen_stack:
            if isinstance(screen, (MeetingsScreen, MeetingDetails)) and screen.is_mounted:
                screen.reload()

    def rewrite_summary(self, meeting_id: str, name: str) -> None:
        """Summarize a meeting again in the background, e.g. after its speakers got names."""
        def done(ok: bool, said: str) -> None:
            self.reload_meetings()
            self.notify(f"{name}: the summary is rewritten" if ok else f"{name}: {said}", title="Meeting",
                        severity="information" if ok else "error", timeout=6 if ok else 12, markup=False)

        def work() -> None:
            result = self._summarize_meeting(meeting_id)
            try:
                self.call_from_thread(done, *result)
            except RuntimeError:  # the dashboard was closed meanwhile
                pass
        self.notify("Rewriting the summary…", title="Meeting", timeout=4)
        # A daemon thread, not a worker: quitting must not wait for the model.
        threading.Thread(target=work, daemon=True, name="whisperer-meeting-summary").start()

    def action_meetings(self) -> None:
        self.push_screen(MeetingsScreen(self._copy_text, lambda path, **kw: self._open_path(path, **kw)))

    async def action_quit(self) -> None:
        if self.meeting is not None and self.meeting.state in ("starting", "recording") and not self._again(
                "quit", "A meeting is being recorded. Quit again to stop it; it is then finished in the background"):
            return
        self.exit()

    # ------------------------------------------------------------ actions

    def action_stop(self) -> None:
        """Esc: discard a recording or transcription in progress; when idle, clear the history filter."""
        active = bool((self.engine and getattr(self.engine, "active", False))
                      or self.query_one(StateView).mode != "idle")
        box = self.query_one("#history-filter", Input)
        if not active and box.display:
            box.value = ""
            box.display = False
            box.can_focus = False
            if self._filter_query:
                self._filter_query = ""
                self.rebuild_table()
            self.query_one("#history", DataTable).focus()
            return
        if self.engine is not None:
            self.engine.cancel()

    def action_filter_history(self) -> None:
        box = self.query_one("#history-filter", Input)
        box.display = True
        box.can_focus = True
        box.focus()

    @on(Input.Changed, "#history-filter")
    def _on_filter_changed(self, event: Input.Changed) -> None:
        query = event.value.strip().casefold()
        if query != self._filter_query:
            self._filter_query = query
            self.rebuild_table()

    @on(Input.Submitted, "#history-filter")
    def _on_filter_submitted(self) -> None:
        self.query_one("#history", DataTable).focus()

    def action_retry_failed(self) -> None:
        if self.engine is None:
            return
        if self.engine.retry_last_failed():
            self.notify("Retrying saved clip…", timeout=3)
        else:
            self.notify("No failed recording to retry", timeout=3)

    def _apply(self, key: str, value, label: str | None = None) -> None:
        setattr(self.settings, key, value)
        warning = self._persist(key, value)
        self.refresh_panel()
        if label:
            self.notify(label, timeout=3)
        if warning:
            self.notify(warning, severity="warning", timeout=8)

    def action_toggle_cleanup(self) -> None:
        on = not self.settings.cleanup
        self._apply("cleanup", on, f"Cleanup {'on' if on else 'off'}")

    def action_pick_model(self) -> None:
        def chosen(model_id: str | None) -> None:
            if model_id and model_id != self.settings.model:
                self._apply("model", model_id, f"Transcription model: {model_id}")
        self.push_screen(ModelPicker("stt", self.settings.model, fetch=self._fetch_models), chosen)

    def action_pick_cleanup_model(self) -> None:
        def chosen(model_id: str | None) -> None:
            if model_id and model_id != self.settings.cleanup_model:
                note = (f"Cleanup model: {model_id}" if self.settings.cleanup
                        else f"Cleanup model: {model_id} (cleanup is off — press c to enable)")
                self._apply("cleanup_model", model_id, note)
        self.push_screen(ModelPicker("cleanup", self.settings.cleanup_model, fetch=self._fetch_models), chosen)

    def action_pick_mic(self) -> None:
        if self.engine and self.engine.recording:
            self.notify("Stop recording before changing the microphone", severity="warning")
            return

        def chosen(name: str | None) -> None:
            if name is None:
                return
            if name == DEFAULT_ID:
                self.settings.device = None
                warning = self._persist("device", "default")
                self.refresh_panel()
                self.notify("Microphone: system default", timeout=3)
                if warning:
                    self.notify(warning, severity="warning")
            else:
                self._apply("device", name, f"Microphone: {name}")
        self.push_screen(MicPicker(self.settings.device, list_inputs=self._list_inputs), chosen)

    def action_edit_keyterms(self) -> None:
        self.push_screen(KeytermsScreen(enabled=self.settings.use_keyterms), self.keyterms_edited)

    def keyterms_edited(self, result) -> None:
        """Apply a KeytermsResult: the file is already saved, the switch goes to config."""
        if result is None:
            return
        if result.enabled != self.settings.use_keyterms:
            self._apply("use_keyterms", result.enabled, f"Key terms {'on' if result.enabled else 'off'}")
        if result.file_changed:
            self.reload_keyterms()

    def meeting_settings_edited(self, changes: dict) -> None:
        """Save the meeting settings immediately; the meeting process reads them from config.toml."""
        warnings = [w for k, v in changes.items() if (w := self._persist(k, v))]
        self.notify("Meeting settings saved", timeout=3)
        for w in warnings:
            self.notify(w, severity="warning", timeout=8)

    def guide_edited(self, result) -> None:
        """Apply a GuideResult immediately (like keyterms_edited)."""
        if result is None:
            return
        warnings = []
        changed = False
        if result.enabled != self.settings.cleanup_guide:
            self.settings.cleanup_guide = result.enabled
            if w := self._persist("cleanup_guide", result.enabled):
                warnings.append(w)
            changed = True
        if result.text != self.settings.cleanup_guide_text:
            self.settings.cleanup_guide_text = result.text
            if w := self._persist("cleanup_guide_text", result.text):
                warnings.append(w)
            changed = True
        if changed:
            self.refresh_panel()
            self.notify("Cleanup guide saved", timeout=3)
        for w in warnings:
            self.notify(w, severity="warning", timeout=8)

    def reload_keyterms(self) -> None:
        """Re-read keyterms.txt plus the config list; used from the next dictation."""
        from ..config import load_config, load_keyterms, resolve
        try:
            cfg = load_config(strict=False)
        except ValueError as e:
            self.notify(f"config.toml is invalid: {e}", severity="error", timeout=10)
            cfg = {}
        self.settings.keyterms = load_keyterms(None, None, resolve("keyterms", config=cfg)[0])
        self.refresh_panel()
        n = len(self.settings.keyterms)
        self.notify(f"{n} key term{'s' * (n != 1)} in use", timeout=3)

    def _selected(self) -> Entry | None:
        table = self.query_one("#history", DataTable)
        if not self._shown or table.cursor_row is None or not 0 <= table.cursor_row < len(self._shown):
            return None
        return self._shown[table.cursor_row]

    def _copy_text(self, text: str, what: str) -> None:
        try:
            if self._copy is not None:
                self._copy(text)
            else:
                from ..typer import copy_to_clipboard
                copy_to_clipboard(text)
        except Exception as e:
            self.notify(f"Could not copy: {e}", severity="error")
            return
        self.notify(f"Copied {what}. Paste with ⌘V.", timeout=3)

    def _reclean_entry(self, entry: Entry) -> RecleanResult:
        from ..cleanup import cleanup
        from ..openrouter import usage_cost
        s = self.settings
        usage: dict = {}
        t = time.monotonic()
        cleaned, err = cleanup(
            entry.raw, model=s.cleanup_model, keyterms=s.active_keyterms(),
            instructions=s.cleanup_instructions, guide=s.guide(),
            reasoning=s.cleanup_reasoning, routing=s.cleanup_routing,
            data_policy=s.data_policy, usage=usage,
        )
        return RecleanResult(
            text=cleaned, error=err, model=s.cleanup_model,
            cost=usage_cost(usage), provider=usage.get("provider"),
            seconds=time.monotonic() - t,
        )

    def _apply_reclean(self, old: Entry, res: RecleanResult) -> Entry:
        if res.cost is not None:
            self.session_cost += res.cost
        costs = [c for c in (old.cleanup_cost, res.cost) if c is not None]
        new_cleanup_cost = sum(costs) if costs else None
        if res.error:
            new = replace(old, cleanup_cost=new_cleanup_cost) if new_cleanup_cost != old.cleanup_cost else old
        else:
            outcome = "changed" if res.text != old.raw else "unchanged"
            new = replace(
                old,
                text=res.text,
                cleanup_model=res.model or self.settings.cleanup_model,
                cleanup_cost=new_cleanup_cost,
                cleanup_s=round(res.seconds, 3) if res.seconds is not None else old.cleanup_s,
                cleanup_outcome=outcome,
                cleanup_provider=res.provider or old.cleanup_provider,
            )
        if new != old:
            if self.history.size:
                self.history.replace(old, new)
            for i in range(len(self.entries) - 1, -1, -1):
                if self.entries[i] == old:
                    self.entries[i] = new
                    break
            self.rebuild_table()
        if new != old or res.cost is not None:
            self.refresh_costs()
        return new

    def on_data_table_row_selected(self, event: DataTable.RowSelected) -> None:
        self.action_copy()

    def action_copy(self) -> None:
        if e := self._selected():
            self._copy_text(e.text, "the transcript")

    def action_copy_raw(self) -> None:
        if e := self._selected():
            self._copy_text(e.raw, "the raw transcript" if e.cleaned else "the transcript")

    def action_show_full(self) -> None:
        if e := self._selected():
            self.push_screen(FullTextScreen(
                e, self._copy_text,
                reclean=self._reclean or self._reclean_entry,
                on_recleaned=self._apply_reclean,
            ))

    def action_delete_entry(self) -> None:
        e = self._selected()
        if e is None:
            return
        self.history.delete(e)
        self.entries.remove(e)
        self.rebuild_table()
        self.refresh_costs()
        self.notify("Deleted from history", timeout=3)

    def action_settings(self) -> None:
        def chosen(changes: dict | None) -> None:
            if not changes:
                return
            old = {k: getattr(self.settings, k) for k in changes}
            for k in old:
                setattr(self.settings, k, changes[k])
            if {"hotkey", "mode"} & changes.keys() and self.engine is not None:
                try:
                    self.engine.restart_listener()
                except Exception as e:
                    for k in ("hotkey", "mode"):
                        if k in old:
                            setattr(self.settings, k, old[k])
                            changes.pop(k)
                    self.notify(f"Hotkey not changed: {e}", severity="error", timeout=10)
            if "history_size" in changes:
                self.history.resize(changes["history_size"])
                self.entries = self.history.load() if self.history.size else []
                self.rebuild_table()
                self.refresh_costs()
            warnings = [w for k, v in changes.items() if (w := self._persist(k, v))]
            self.refresh_panel()
            if not (self.engine and self.engine.recording):
                self.show_idle()  # the hint names the hotkey
            if changes:
                self.notify("Settings saved", timeout=3)
            for w in warnings:
                self.notify(w, severity="warning", timeout=8)
        self.push_screen(SettingsScreen(self.settings), chosen)


def run_dashboard(settings: Settings, onboarding: bool = False) -> None:
    WhispererApp(settings, onboarding=onboarding).run()
