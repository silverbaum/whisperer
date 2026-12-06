"""Full-screen dashboard: listens for the global hotkey through the engine,
shows live state, recent dictations and cost, and lets you change models,
cleanup and the microphone without editing config.toml."""

from __future__ import annotations

import os
from datetime import date
from typing import Callable

from rich.text import Text
from textual.app import App, ComposeResult
from textual.binding import Binding
from textual.containers import Vertical
from textual.widgets import DataTable, Footer, Label, Static

from .. import catalog, permissions
from ..config import env_name, set_value
from ..history import Entry, History
from ..engine import (Dictation, Engine, Event, Notice, Phase, PhaseChanged, RecordingStarted,
                      RecordingStopped, Settings)
from .fulltext import FullTextScreen
from .keyterms import KeytermsScreen
from .onboarding import OnboardingScreen
from .pickers import DEFAULT_ID, MicPicker, ModelPicker
from .settings import SettingsScreen
from .widgets import SettingRow, StateView, pretty_hotkey


def _device_label(spec: str | None) -> str:
    from ..devices import list_inputs, resolve

    dev = resolve(spec)
    if dev:
        return dev.name
    default = next((d.name for d in list_inputs() if d.is_default), "none")
    missing = f"'{spec}' not connected, using " if spec and spec.casefold() != "default" else ""
    return f"{missing}system default ({default})"


def _persist(key: str, value) -> str | None:
    """Save to config.toml. Returns a warning if an env var will override it."""
    set_value(key, value)
    if os.environ.get(env_name(key)):
        return f"saved, but {env_name(key)} is set and overrides config.toml on the next launch"
    return None


def money(v: float | None, digits: int = 5) -> str:
    return "n/a" if v is None else f"${v:.{digits}f}"


class WhispererApp(App):
    TITLE = "whisperer"
    CSS = """
    Screen { layout: vertical; }
    #title { text-style: bold; color: $accent; padding: 0 1; }
    #panel { height: auto; border: round $panel; padding: 0 1; }
    StateView { border: round $panel; }
    #history-title { text-style: bold; padding: 0 1; }
    #history { height: 1fr; border: round $panel; }
    #costs { height: 1; padding: 0 1; color: $text-muted; }
    #permissions { height: auto; padding: 0 1; background: $warning 15%; color: $warning; }
    """
    BINDINGS = [
        Binding("escape", "stop", "Stop", show=False),  # the status line says so while busy
        Binding("m", "pick_model", "Model"),
        Binding("c", "toggle_cleanup", "Cleanup on/off"),
        Binding("C", "pick_cleanup_model", "Cleanup model", key_display="shift+c"),
        Binding("d", "pick_mic", "Mic"),
        Binding("k", "edit_keyterms", "Key terms", show=False),  # shown in the panel
        Binding("s", "settings", "Settings"),
        Binding("y", "copy", "Copy", show=False),  # listed in the History title
        Binding("r", "copy_raw", "Copy raw", show=False),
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
                 history: History | None = None,
                 copy: Callable[[str], None] | None = None,
                 check_permissions: Callable[[], list] | None = None,
                 request_permission: Callable[[str], None] | None = None,
                 onboarding: bool = False,
                 onboarding_kwargs: dict | None = None) -> None:
        super().__init__()
        self.settings = settings
        self._engine_factory = engine_factory
        self._persist = persist
        self._fetch_models = fetch_models
        self._device_label = device_label
        self._list_inputs = list_inputs
        self.history = history if history is not None else History(settings.history_size)
        self._copy = copy
        # Looked up at call time so tests can stub the module functions.
        # Re-checks only what is still missing, so polling gets cheaper as grants arrive.
        self._check_permissions = check_permissions or (
            lambda: permissions.missing(only=[p.key for p in self.missing] or None))
        self._request_permission = request_permission or (lambda key: permissions.request(key))
        self.missing: list = []
        self._permission_timer = None
        self.onboarding = onboarding
        self._onboarding_kwargs = onboarding_kwargs or {}
        self.engine: Engine | None = None
        self.entries: list[Entry] = []  # shown in the table, oldest first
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
        yield Label("History", id="history-title")
        yield DataTable(id="history", cursor_type="row", zebra_stripes=True)
        yield Static("", id="costs")
        yield Footer()

    def on_mount(self) -> None:
        self.entries = self.history.load()
        self.rebuild_table()
        self.refresh_panel()
        self.refresh_costs()
        self.engine = self._engine_factory(self.settings, self._from_engine)
        self.query_one(StateView).level = lambda: self.engine.level if self.engine else 0.0
        try:
            self.engine.start()
        except Exception as e:  # bad hotkey spec, listener failure
            self.notify(f"hotkey listener failed: {e}", severity="error", timeout=15)
        self.show_idle()
        self.check_permissions()
        if self.onboarding:
            self.push_screen(OnboardingScreen(
                hotkey=self.settings.hotkey, device=self.settings.device, list_inputs=self._list_inputs,
                check_permissions=self._check_permissions, request_permission=self._request_permission,
                **self._onboarding_kwargs), self._onboarded)

    def _onboarded(self, result: dict | None) -> None:
        self.onboarding = False
        if not result:
            return
        device = result["device"]
        self.settings.device = None if device == "default" else device
        warning = self._persist("device", device)  # also creates config.toml on first run
        self.refresh_panel()
        self.check_permissions()
        self.notify(f"Ready. Press {pretty_hotkey(self.settings.hotkey)} in any app to dictate.", timeout=6)
        if warning:
            self.notify(warning, severity="warning")

    def on_unmount(self) -> None:
        if self.engine is not None:
            self.engine.shutdown()

    # ------------------------------------------------------------ display

    def show_idle(self) -> None:
        self.query_one(StateView).idle(f"Press {pretty_hotkey(self.settings.hotkey)} in any app to dictate")

    def refresh_panel(self) -> None:
        s = self.settings
        q = self.query_one
        q("#row-model", SettingRow).show("Model", s.model, "m change")
        route = "" if s.cleanup_routing == "auto" else f", {s.cleanup_routing} provider"
        cleanup = f"on · {s.cleanup_model} (thinking {s.cleanup_reasoning}{route})" if s.cleanup else "off"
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
            parts.append(f"today {money(self.history.cost_on(date.today()), 4)}")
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

    def rebuild_table(self) -> None:
        table = self.query_one("#history", DataTable)
        cursor = table.cursor_row if table.row_count else None
        table.clear(columns=True)
        self._text_width = self.text_width()
        table.add_column("when", width=self.WHEN_W)
        table.add_column("text", key="text", width=self._text_width)
        table.add_column("cost", width=self.COST_W)
        for i, e in enumerate(self.entries):
            table.add_row(*self._row(e), key=str(i))
        if self.entries:
            keep = cursor is not None and cursor < len(self.entries) - 1
            table.move_cursor(row=cursor if keep else len(self.entries) - 1)
        self.refresh_history_title()

    def refresh_history_title(self) -> None:
        n = len(self.entries)
        kept = f"keeping the last {self.history.size}" if self.history.size else "not saved (history_size = 0)"
        self.query_one("#history-title", Label).update(
            f"History · {n} shown · {kept} · v show more · enter/y copy · r copy raw · x delete")

    def add_history(self, d: Dictation) -> None:
        entry = self.history.add(d) or Entry.from_dictation(d)
        self.entries.append(entry)
        if self.history.size and len(self.entries) > self.history.size:
            self.entries = self.entries[-self.history.size:]
            self.rebuild_table()
            return
        table = self.query_one("#history", DataTable)
        table.add_row(*self._row(entry), key=str(len(self.entries) - 1))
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
        """Engine callbacks arrive on its threads; hop onto the UI thread."""
        try:
            self.call_from_thread(self.handle_event, event)
        except RuntimeError:  # already on the UI thread, or shutting down
            if self.is_running:
                self.handle_event(event)

    def handle_event(self, event: Event) -> None:
        state = self.query_one(StateView)
        if isinstance(event, RecordingStarted):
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
                state.working(f"{event.phase.value} with {event.model}…")
        elif isinstance(event, Dictation):
            self.session_cost += event.cost or 0.0
            self.session_count += 1
            self.last_cost = event.cost
            self.last_time = event.total_s
            self.add_history(event)
            self.refresh_costs()
        elif isinstance(event, Notice):
            severity = {"error": "error", "warn": "warning"}.get(event.level, "information")
            self.notify(event.message, severity=severity, timeout=8 if severity != "information" else 4)

    # ------------------------------------------------------------ actions

    def action_stop(self) -> None:
        """Esc: abandon the recording or the transcription in progress."""
        if self.engine is not None:
            self.engine.cancel()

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
                self._apply("cleanup_model", model_id, f"Cleanup model: {model_id}")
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

    def reload_keyterms(self) -> None:
        """Re-read keyterms.txt plus the config list; used from the next dictation."""
        from ..config import load_keyterms, resolve
        self.settings.keyterms = load_keyterms(None, None, resolve("keyterms")[0])
        self.refresh_panel()
        n = len(self.settings.keyterms)
        self.notify(f"{n} key term{'s' * (n != 1)} in use", timeout=3)

    def _selected(self) -> Entry | None:
        table = self.query_one("#history", DataTable)
        if not self.entries or table.cursor_row is None or not 0 <= table.cursor_row < len(self.entries):
            return None
        return self.entries[table.cursor_row]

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
            self.push_screen(FullTextScreen(e, self._copy_text))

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
            for k, v in changes.items():
                setattr(self.settings, k, v)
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
                self.entries = self.history.load() if self.history.size else self.entries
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
