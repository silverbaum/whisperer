"""Settings screen for the less frequent options. Dismisses with a dict of
changed values (config keys → new values), or None when cancelled."""

from __future__ import annotations

from textual import on
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import Grid, Horizontal, Vertical
from textual.screen import ModalScreen
from textual.widgets import Button, Input, Label, Select, Switch

from .. import __version__
from ..engine import Settings
from .guide import GuideResult, GuideScreen

REASONING = ["auto", "off", "minimal", "low", "medium", "high"]
ROUTING_CHOICES = [("auto: OpenRouter decides", "auto"), ("quickest reply", "latency"),
                   ("cheapest", "price"), ("balanced: cheapest of the quick", "balanced")]


class SettingsScreen(ModalScreen):
    DEFAULT_CSS = """
    SettingsScreen { align: center middle; }
    SettingsScreen > Vertical {
        width: 76; max-width: 100%; height: auto; max-height: 100%; overflow-y: auto;
        border: round $accent; background: $surface; padding: 1 2;
    }
    SettingsScreen .title { text-style: bold; margin-bottom: 1; }
    SettingsScreen Grid { grid-size: 2; grid-columns: 22 1fr; grid-rows: 3; height: auto; }
    SettingsScreen Grid Label { padding: 1 0; }
    SettingsScreen .help { width: 100%; color: $text-muted; margin-top: 1; }
    SettingsScreen #buttons { height: auto; margin-top: 1; align-horizontal: right; }
    SettingsScreen #buttons Button { margin-left: 1; }
    """
    BINDINGS = [Binding("escape", "cancel", "Cancel"), Binding("ctrl+s", "save", "Save")]

    def __init__(self, settings: Settings) -> None:
        super().__init__()
        self.s = settings
        self.guide = GuideResult(settings.cleanup_guide, settings.cleanup_guide_text)

    def compose(self) -> ComposeResult:
        s = self.s
        with Vertical():
            yield Label("Settings", classes="title")
            with Grid():
                yield Label("Language")
                yield Input(s.language or "", placeholder="auto-detect, or fi / en / sv …", id="language")
                yield Label("Hotkey")
                yield Input(s.hotkey, placeholder="<ctrl>+<alt>+<space>", id="hotkey")
                yield Label("Hotkey mode")
                yield Select([("press to start/stop", "toggle"), ("hold while speaking", "hold")],
                             value=s.mode, allow_blank=False, id="mode")
                yield Label("Cleanup thinking")
                yield Select([(r, r) for r in REASONING], value=s.cleanup_reasoning,
                             allow_blank=False, id="cleanup_reasoning")
                yield Label("Cleanup provider")
                yield Select(ROUTING_CHOICES, value=s.cleanup_routing, allow_blank=False, id="cleanup_routing")
                yield Label("Key terms")
                yield Button(self._keyterms_label(), id="edit-keyterms")
                yield Label("Cleanup guide")
                yield Button(self._guide_label(), id="edit-guide")
                yield Label("Insert text by")
                yield Select([("pasting (fast)", "paste"), ("typing keystrokes", "type")],
                             value=s.insert, allow_blank=False, id="insert")
                yield Label("Trailing space")
                yield Switch(s.trailing_space, id="trailing_space")
                yield Label("Sounds")
                yield Switch(s.sounds, id="sounds")
                yield Label("Transcripts to keep")
                yield Input(str(s.history_size), type="integer", placeholder="0 = don't save any",
                            id="history_size")
                yield Label("Version")
                yield Button(f"{__version__} · check for updates", id="check-updates")
            yield Label("Hotkey syntax: <ctrl>, <alt>, <cmd>, <shift>, <space>, <f13>, letters. "
                        "Transcripts are kept in ~/.local/share/whisperer/history.jsonl; 0 deletes it. "
                        "Changes are saved to config.toml.", classes="help")
            with Horizontal(id="buttons"):
                yield Button("Cancel", id="cancel")
                yield Button("Save", variant="primary", id="save")

    def values(self) -> dict:
        q = self.query_one
        return {
            "language": q("#language", Input).value.strip() or None,
            "hotkey": q("#hotkey", Input).value.strip() or self.s.hotkey,
            "mode": q("#mode", Select).value,
            "cleanup_reasoning": q("#cleanup_reasoning", Select).value,
            "cleanup_routing": q("#cleanup_routing", Select).value,
            "insert": q("#insert", Select).value,
            "trailing_space": q("#trailing_space", Switch).value,
            "sounds": q("#sounds", Switch).value,
            "history_size": self._history_size(),
            "cleanup_guide": self.guide.enabled,
            "cleanup_guide_text": self.guide.text,
        }

    def _keyterms_label(self) -> str:
        n = len(self.s.keyterms)
        state = "" if self.s.use_keyterms else "off, "
        return f"{state}{n} term{'s' * (n != 1)} · edit…"

    @on(Button.Pressed, "#edit-keyterms")
    def _edit_keyterms(self) -> None:
        from .keyterms import KeytermsScreen

        def done(result) -> None:
            if hasattr(self.app, "keyterms_edited"):
                self.app.keyterms_edited(result)  # applied now, not on Settings save
            self.query_one("#edit-keyterms", Button).label = self._keyterms_label()
        self.app.push_screen(KeytermsScreen(enabled=self.s.use_keyterms), done)

    def _guide_label(self) -> str:
        g = self.guide
        text = "your own text" if g.text else "built-in text"
        return f"on, {text} · edit…" if g.enabled else f"off ({text} kept) · edit…"

    @on(Button.Pressed, "#edit-guide")
    def _edit_guide(self) -> None:
        def done(result: GuideResult | None) -> None:
            if result is not None:
                self.guide = result
                self.query_one("#edit-guide", Button).label = self._guide_label()
        self.app.push_screen(GuideScreen(self.guide.enabled, self.guide.text), done)

    @on(Button.Pressed, "#check-updates")
    def _check_updates(self, event: Button.Pressed) -> None:
        event.button.disabled = True
        event.button.label = "checking GitHub…"
        # On the app, not this screen: closing Settings must not drop the result.
        app = self.app  # a closed screen can no longer reach its app
        app.run_worker(lambda: self._update(app), thread=True, exclusive=True, group="update",
                       exit_on_error=False)

    def _update(self, app) -> None:
        """Check for a newer release and install it (worker thread). The outcome
        is also a notification, so it isn't lost if Settings closes meanwhile."""
        from ..update import UpdateError, check, install

        def show(text: str, busy: bool = False) -> None:
            def apply() -> None:
                if self.is_attached:
                    button = self.query_one("#check-updates", Button)
                    button.label = text
                    button.disabled = busy or text.startswith("installed")
            app.call_from_thread(apply)

        def tell(text: str, severity: str = "information") -> None:
            app.call_from_thread(app.notify, text, title="Update", severity=severity, timeout=15)

        try:
            found = check()
            if not found.available:
                show(f"{__version__} · up to date" if found.latest else f"{__version__} · no releases yet")
                return
            show(f"installing {found.latest}…", busy=True)
            version = install(found)
            show(f"installed {version} · used from the next start")
            tell(f"whisperer {version} is installed and starts next time you open whisperer.")
        except Exception as e:  # never take the dashboard down over an update
            show(f"{__version__} · update failed, try again")
            tell(str(e) if isinstance(e, UpdateError) else f"update failed: {e!r}", "error")

    def _history_size(self) -> int:
        raw = self.query_one("#history_size", Input).value.strip()
        try:
            return max(0, int(raw))
        except ValueError:
            return self.s.history_size

    def changes(self) -> dict:
        return {k: v for k, v in self.values().items() if getattr(self.s, k) != v}

    def action_cancel(self) -> None:
        self.dismiss(None)

    def action_save(self) -> None:
        self.dismiss(self.changes())

    @on(Button.Pressed, "#cancel")
    def _cancel(self) -> None:
        self.action_cancel()

    @on(Button.Pressed, "#save")
    def _save(self) -> None:
        self.action_save()
