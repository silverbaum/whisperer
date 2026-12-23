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
from ..catalog import fetch_models
from ..config import resolve
from ..engine import Settings
from .guide import GuideResult, GuideScreen
from .pickers import FOLLOW_ID, ModelPicker

MEETING_SWITCHES = ("meeting_cleanup", "meeting_label_you")
MEETING_KEYS = (*MEETING_SWITCHES, "meeting_cleanup_model")
REASONING = ["auto", "off", "minimal", "low", "medium", "high"]
ROUTING_CHOICES = [("auto: OpenRouter decides", "auto"), ("quickest reply", "latency"),
                   ("cheapest", "price"), ("balanced: cheapest of the quick", "balanced")]
DATA_POLICY_CHOICES = [("request ZDR (OpenRouter policy applies)", "zdr"),
                       ("no data collection (more models)", "deny"),
                       ("any provider", "any")]


class SettingsScreen(ModalScreen):
    DEFAULT_CSS = """
    SettingsScreen { align: center middle; }
    SettingsScreen > Vertical {
        width: 78; max-width: 100%; height: auto; max-height: 100%; overflow-y: auto;
        border: round $accent; background: $surface; padding: 0 2;
    }
    SettingsScreen .title { text-style: bold; margin: 1 0 0 0; }
    SettingsScreen Grid { grid-size: 2; grid-columns: 25 1fr; grid-rows: 3; height: auto; }
    SettingsScreen Grid Label { padding: 1 0; }
    SettingsScreen Grid Button { width: 100%; content-align: left middle; text-align: left; padding: 0 2; }
    SettingsScreen .help { width: 100%; color: $text-muted; margin-top: 1; }
    SettingsScreen #buttons { height: auto; margin: 1 0; align-horizontal: right; }
    SettingsScreen #buttons Button { margin-left: 1; }
    """
    BINDINGS = [Binding("escape", "cancel", "Cancel"), Binding("ctrl+s", "save", "Save")]

    def __init__(self, settings: Settings) -> None:
        super().__init__()
        self.s = settings
        # Not part of the dictation engine's Settings: the meeting process reads config.toml itself.
        self.meeting = {k: resolve(k)[0] for k in MEETING_KEYS}
        self._meeting_model: str | None = self.meeting["meeting_cleanup_model"]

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
                yield Label("Cleanup instructions")
                yield Input(s.cleanup_instructions or "", placeholder="extra rule, e.g. use British spelling",
                            id="cleanup_instructions")
                yield Label("Key terms")
                yield Button(self._keyterms_label(), id="edit-keyterms")
                yield Label("Cleanup guide")
                yield Button(self._guide_label(), id="edit-guide")
                yield Label("Data policy")
                yield Select(DATA_POLICY_CHOICES, value=s.data_policy, allow_blank=False, id="data_policy")
                yield Label("Insert text by")
                yield Select([("pasting (fast)", "paste"), ("typing keystrokes", "type")],
                             value=s.insert, allow_blank=False, id="insert")
                yield Label("Trailing space")
                yield Switch(s.trailing_space, id="trailing_space")
                yield Label("Sounds")
                yield Switch(s.sounds, id="sounds")
                yield Label("Max recording (s)")
                yield Input(str(s.max_record_seconds), type="integer", placeholder="0 = no limit",
                            id="max_record_seconds")
                yield Label("Transcripts to keep")
                yield Input(str(s.history_size), type="integer", placeholder="0 = don't save any",
                            id="history_size")
                yield Label("Meetings: clean up")
                yield Switch(self.meeting["meeting_cleanup"], id="meeting_cleanup")
                yield Label("Meetings: cleanup model")
                yield Button(self._meeting_model_label(), id="meeting_cleanup_model")
                yield Label("Meetings: label You")
                yield Switch(self.meeting["meeting_label_you"], id="meeting_label_you")
                yield Label("Version")
                yield Button(f"{__version__} · check for updates", id="check-updates")
            yield Label("Hotkey syntax: <ctrl>, <alt>, <cmd>, <shift>, <space>, <f13>, letters. "
                        "Transcripts are kept in ~/.local/share/whisperer/history.jsonl; 0 deletes it. "
                        "Changes are saved to config.toml.\n"
                        "To exclude Safety Retention, select ZDR only in OpenRouter privacy settings.",
                        classes="help")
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
            "cleanup_instructions": q("#cleanup_instructions", Input).value.strip() or None,
            "data_policy": q("#data_policy", Select).value,
            "insert": q("#insert", Select).value,
            "trailing_space": q("#trailing_space", Switch).value,
            "sounds": q("#sounds", Switch).value,
            "max_record_seconds": self._int_field("#max_record_seconds", self.s.max_record_seconds),
            "history_size": self._int_field("#history_size", self.s.history_size),
            **{k: q(f"#{k}", Switch).value for k in MEETING_SWITCHES},
            "meeting_cleanup_model": self._meeting_model,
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

    def _meeting_model_label(self) -> str:
        return f"{self._meeting_model or f'same as dictation ({self.s.cleanup_model})'} · change…"

    @on(Button.Pressed, "#meeting_cleanup_model")
    def _pick_meeting_model(self, event: Button.Pressed) -> None:
        def chosen(model: str | None) -> None:
            if model is not None:  # None: cancelled
                self._meeting_model = None if model == FOLLOW_ID else model
                event.button.label = self._meeting_model_label()
        self.app.push_screen(ModelPicker("cleanup", self._meeting_model,
                                         fetch=getattr(self.app, "_fetch_models", fetch_models),
                                         follow=f"Same as dictation ({self.s.cleanup_model})"), chosen)

    def _guide_label(self) -> str:
        text = "your own text" if self.s.cleanup_guide_text else "built-in text"
        return f"on, {text} · edit…" if self.s.cleanup_guide else f"off ({text} kept) · edit…"

    @on(Button.Pressed, "#edit-guide")
    def _edit_guide(self) -> None:
        def done(result: GuideResult | None) -> None:
            if result is None:
                return
            if hasattr(self.app, "guide_edited"):
                self.app.guide_edited(result)  # applied now, not on Settings save
            else:
                self.s.cleanup_guide = result.enabled
                self.s.cleanup_guide_text = result.text
            self.query_one("#edit-guide", Button).label = self._guide_label()
        self.app.push_screen(GuideScreen(self.s.cleanup_guide, self.s.cleanup_guide_text), done)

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

    def _int_field(self, selector: str, fallback: int) -> int:
        raw = self.query_one(selector, Input).value.strip()
        try:
            return max(0, int(raw))
        except ValueError:
            return fallback

    def changes(self) -> dict:
        return {k: v for k, v in self.values().items()
                if (self.meeting[k] if k in MEETING_KEYS else getattr(self.s, k)) != v}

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
