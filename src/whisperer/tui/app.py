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

from .. import catalog
from ..config import env_name, set_value
from ..history import Entry, History
from ..engine import (Dictation, Engine, Event, Notice, Phase, PhaseChanged, RecordingStarted,
                      RecordingStopped, Settings)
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
    """
    BINDINGS = [
        Binding("m", "pick_model", "Model"),
        Binding("c", "toggle_cleanup", "Cleanup on/off"),
        Binding("C", "pick_cleanup_model", "Cleanup model", key_display="shift+c"),
        Binding("d", "pick_mic", "Mic"),
        Binding("s", "settings", "Settings"),
        Binding("y", "copy", "Copy"),
        Binding("r", "copy_raw", "Copy raw", show=False),
        Binding("x", "delete_entry", "Delete entry", show=False),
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
                 copy: Callable[[str], None] | None = None) -> None:
        super().__init__()
        self.settings = settings
        self._engine_factory = engine_factory
        self._persist = persist
        self._fetch_models = fetch_models
        self._device_label = device_label
        self._list_inputs = list_inputs
        self.history = history if history is not None else History(settings.history_size)
        self._copy = copy
        self.engine: Engine | None = None
        self.entries: list[Entry] = []  # shown in the table, oldest first
        self.session_cost = 0.0
        self.session_count = 0
        self.last_cost: float | None = None

    # ------------------------------------------------------------ layout

    def compose(self) -> ComposeResult:
        yield Static("whisperer · dictate anywhere", id="title")
        with Vertical(id="panel"):
            yield SettingRow(id="row-model")
            yield SettingRow(id="row-cleanup")
            yield SettingRow(id="row-mic")
            yield SettingRow(id="row-hotkey")
        yield StateView(id="state")
        yield Label("History", id="history-title")
        yield DataTable(id="history", cursor_type="row", zebra_stripes=True)
        yield Static("", id="costs")
        yield Footer()

    def on_mount(self) -> None:
        table = self.query_one("#history", DataTable)
        table.add_column("when", width=6)
        table.add_column("text", key="text")
        table.add_column("cost", width=9)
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
        cleanup = f"on · {s.cleanup_model} (thinking {s.cleanup_reasoning})" if s.cleanup else "off"
        q("#row-cleanup", SettingRow).show("Cleanup", cleanup, "c toggle · shift+c model")
        q("#row-mic", SettingRow).show("Mic", self._device_label(s.device), "d change")
        how = "hold while speaking" if s.mode == "hold" else "press to start, again to stop"
        q("#row-hotkey", SettingRow).show("Hotkey", f"{pretty_hotkey(s.hotkey)} ({how})", "s settings")

    def refresh_costs(self) -> None:
        n = self.session_count
        parts = [f"last {money(self.last_cost)}", f"session {money(self.session_cost, 4)} ({n} dictation{'s' * (n != 1)})"]
        if self.history.size:
            parts.append(f"today {money(self.history.cost_on(date.today()), 4)}")
        self.costs_text = " · ".join(parts)
        self.query_one("#costs", Static).update(self.costs_text)

    def _row(self, e: Entry) -> tuple:
        when = e.when
        stamp = when.strftime("%H:%M") if when.date() == date.today() else when.strftime("%b %d")
        text = Text(e.text)
        if e.cleaned:
            text.append("  ✦", style="dim")  # cleaned up
        if not e.inserted:
            text.append("  (not inserted)", style="red")
        return stamp, text, money(e.cost)

    def rebuild_table(self) -> None:
        table = self.query_one("#history", DataTable)
        table.clear()
        for i, e in enumerate(self.entries):
            table.add_row(*self._row(e), key=str(i))
        if self.entries:
            table.move_cursor(row=len(self.entries) - 1)
        self.refresh_history_title()

    def refresh_history_title(self) -> None:
        n = len(self.entries)
        kept = f"keeping the last {self.history.size}" if self.history.size else "not saved (history_size = 0)"
        self.query_one("#history-title", Label).update(
            f"History · {n} shown · {kept} · enter/y copy · r copy raw · x delete")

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
            self.add_history(event)
            self.refresh_costs()
        elif isinstance(event, Notice):
            severity = {"error": "error", "warn": "warning"}.get(event.level, "information")
            self.notify(event.message, severity=severity, timeout=8 if severity != "information" else 4)

    # ------------------------------------------------------------ actions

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


def run_dashboard(settings: Settings) -> None:
    WhispererApp(settings).run()
