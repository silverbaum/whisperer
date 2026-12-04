"""Editor for the cleanup guide (the rule and examples added to the cleanup
prompt). Dismisses with GuideResult, or None when cancelled."""

from __future__ import annotations

from dataclasses import dataclass

from textual import on
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import Horizontal, Vertical
from textual.screen import ModalScreen
from textual.widgets import Button, Label, Switch, TextArea

from ..cleanup import DEFAULT_GUIDE


@dataclass(frozen=True)
class GuideResult:
    enabled: bool
    text: str | None  # None = the built-in guide


class GuideScreen(ModalScreen):
    DEFAULT_CSS = """
    GuideScreen { align: center middle; }
    GuideScreen > Vertical {
        width: 100; max-width: 100%; height: 90%;
        border: round $accent; background: $surface; padding: 1 2;
    }
    GuideScreen .title { text-style: bold; }
    GuideScreen .help { width: 100%; color: $text-muted; margin: 1 0; }
    GuideScreen #toggle-row { height: 3; }
    GuideScreen #toggle-row Label { padding: 1 1 0 0; }
    GuideScreen #state { text-style: bold; }
    GuideScreen #state.on { color: $success; }
    GuideScreen #state.off { color: $text-muted; }
    GuideScreen #source { color: $text-muted; margin-top: 1; }
    GuideScreen TextArea { height: 1fr; }
    GuideScreen TextArea.unused { opacity: 50%; }
    GuideScreen #buttons { height: auto; margin-top: 1; align-horizontal: right; }
    GuideScreen Button { margin-left: 1; }
    """
    BINDINGS = [Binding("escape", "cancel", "Cancel"), Binding("ctrl+s", "save", "Save")]

    def __init__(self, enabled: bool, text: str | None) -> None:
        super().__init__()
        self.enabled = enabled
        self.text = text

    def compose(self) -> ComposeResult:
        with Vertical():
            yield Label("Cleanup guide", classes="title")
            yield Label("Added to the cleanup prompt after the built-in rules. Short examples of "
                        "<transcript> and the <clean> answer you want help small models most. "
                        "Space or click toggles it.", classes="help")
            with Horizontal(id="toggle-row"):
                yield Switch(self.enabled, id="enabled")
                yield Label("", id="state")
            yield Label("", id="source")
            yield TextArea(self.text or DEFAULT_GUIDE, id="text", soft_wrap=True, show_line_numbers=False)
            with Horizontal(id="buttons"):
                yield Button("Reset to built-in", id="reset")
                yield Button("Cancel", id="cancel")
                yield Button("Save", variant="primary", id="save")

    def on_mount(self) -> None:
        self._show_state()
        self._show_source()

    @on(Switch.Changed)
    def _show_state(self) -> None:
        on = self.query_one("#enabled", Switch).value
        state = self.query_one("#state", Label)
        state.update("On: added to every cleanup request" if on
                     else "Off: not sent; cleanup uses only the built-in rules")
        state.set_class(on, "on")
        state.set_class(not on, "off")
        self.query_one("#text", TextArea).set_class(not on, "unused")  # still editable

    def _custom_text(self) -> str | None:
        text = self.query_one("#text", TextArea).text.strip()
        return None if not text or text == DEFAULT_GUIDE.strip() else text

    def _show_source(self) -> None:
        self.query_one("#source", Label).update(
            "Text: built-in" if self._custom_text() is None
            else "Text: your own (Reset to built-in restores the default)")

    @on(TextArea.Changed)
    def _changed(self) -> None:
        self._show_source()

    @on(Button.Pressed, "#reset")
    def _reset(self) -> None:
        self.query_one("#text", TextArea).text = DEFAULT_GUIDE

    def action_cancel(self) -> None:
        self.dismiss(None)

    def action_save(self) -> None:
        self.dismiss(GuideResult(self.query_one("#enabled", Switch).value, self._custom_text()))

    @on(Button.Pressed, "#cancel")
    def _cancel(self) -> None:
        self.action_cancel()

    @on(Button.Pressed, "#save")
    def _save(self) -> None:
        self.action_save()
