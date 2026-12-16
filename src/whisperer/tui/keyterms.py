"""Editor for keyterms.txt (names and words the transcription model should
spell exactly), with the on/off switch. Edits the file itself, so it stays
editable in vim too. Dismisses with KeytermsResult, or None when nothing changed."""

from __future__ import annotations

import os
import shlex
import subprocess
from dataclasses import dataclass
from pathlib import Path

from textual import on
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import Horizontal, Vertical
from textual.screen import ModalScreen
from textual.widgets import Button, Label, Switch, TextArea

from .. import config

TEMPLATE = """\
# whisperer key terms: names and words the transcription model should spell exactly.
# One per line; lines starting with # are ignored. Examples:
# Kvasir
# Jyrki Väänänen
"""


@dataclass(frozen=True)
class KeytermsResult:
    file_changed: bool
    enabled: bool


def _tilde(path: Path) -> str:
    home = str(Path.home())
    return "~" + str(path)[len(home):] if str(path).startswith(home + os.sep) else str(path)


def count_terms(text: str) -> int:
    seen: set[str] = set()
    for line in text.splitlines():
        term = config._COMMENT.split(line, 1)[0].strip()
        if term:
            seen.add(term)
    return len(seen)


def read_file(path: Path) -> str:
    try:
        return path.read_text()
    except FileNotFoundError:
        return TEMPLATE


def write_file(path: Path, text: str) -> None:
    config._write_atomic(path, text.rstrip("\n") + "\n")


class KeytermsScreen(ModalScreen):
    DEFAULT_CSS = """
    KeytermsScreen { align: center middle; }
    KeytermsScreen > Vertical {
        width: 90; max-width: 100%; height: 85%;
        border: round $accent; background: $surface; padding: 1 2;
    }
    KeytermsScreen .title { text-style: bold; }
    KeytermsScreen .help { width: 100%; color: $text-muted; margin: 1 0; }
    KeytermsScreen #toggle-row { height: 3; }
    KeytermsScreen #toggle-row Label { padding: 1 1 0 0; }
    KeytermsScreen #state { text-style: bold; }
    KeytermsScreen #state.on { color: $success; }
    KeytermsScreen #state.off { color: $text-muted; }
    KeytermsScreen TextArea { height: 1fr; }
    KeytermsScreen TextArea.unused { opacity: 50%; }
    KeytermsScreen #buttons { height: auto; margin-top: 1; }
    KeytermsScreen #count { width: 1fr; padding: 1 0 0 0; color: $text-muted; }
    KeytermsScreen Button { margin-left: 1; }
    """
    BINDINGS = [Binding("escape", "cancel", "Cancel"), Binding("ctrl+s", "save", "Save")]

    def __init__(self, path: Path | None = None, enabled: bool = True) -> None:
        super().__init__()
        self.path = path or config.KEYTERMS_FILE
        self.original = read_file(self.path)
        self.enabled = enabled

    def compose(self) -> ComposeResult:
        with Vertical():
            yield Label("Key terms", classes="title")
            yield Label(f"Project names, people and jargon, one per line. Sent to the transcription "
                        f"model as hints and to cleanup as preferred spellings. Saved in {_tilde(self.path)}, "
                        "so you can also edit it in any editor. Some models (Whisper, Parakeet) "
                        "don't accept key terms; whisperer warns you and retries without them, "
                        "or switch them off here.", classes="help")
            with Horizontal(id="toggle-row"):
                yield Switch(self.enabled, id="enabled")
                yield Label("", id="state")
            yield TextArea(self.original, id="text", show_line_numbers=False)
            with Horizontal(id="buttons"):
                yield Label("", id="count")
                yield Button("Open in $EDITOR", id="external")
                yield Button("Cancel", id="cancel")
                yield Button("Save", variant="primary", id="save")

    def on_mount(self) -> None:
        self._update_count()
        self._show_state()
        self.query_one(TextArea).focus()

    @on(Switch.Changed)
    def _show_state(self) -> None:
        on = self.query_one("#enabled", Switch).value
        state = self.query_one("#state", Label)
        state.update("On: sent to the transcription model and to cleanup" if on
                     else "Off: not sent anywhere; the list is kept")
        state.set_class(on, "on")
        state.set_class(not on, "off")
        self.query_one("#text", TextArea).set_class(not on, "unused")

    @on(TextArea.Changed)
    def _update_count(self) -> None:
        n = count_terms(self.query_one(TextArea).text)
        self.query_one("#count", Label).update(f"{n} term{'s' * (n != 1)}")

    @on(Button.Pressed, "#external")
    def _external(self) -> None:
        """Save, hand the terminal to $VISUAL/$EDITOR (vi by default), reload."""
        write_file(self.path, self.query_one(TextArea).text)
        editor = os.environ.get("VISUAL") or os.environ.get("EDITOR") or "vi"
        with self.app.suspend():
            subprocess.run([*shlex.split(editor), str(self.path)])
        self.query_one(TextArea).text = read_file(self.path)

    def action_cancel(self) -> None:
        changed = read_file(self.path) != self.original  # saved via $EDITOR
        self.dismiss(KeytermsResult(True, self.enabled) if changed else None)

    def action_save(self) -> None:
        text = self.query_one(TextArea).text
        changed = text != self.original
        if changed:
            write_file(self.path, text)
        enabled = self.query_one("#enabled", Switch).value
        self.dismiss(KeytermsResult(changed, enabled) if changed or enabled != self.enabled else None)

    @on(Button.Pressed, "#cancel")
    def _cancel(self) -> None:
        self.action_cancel()

    @on(Button.Pressed, "#save")
    def _save(self) -> None:
        self.action_save()
