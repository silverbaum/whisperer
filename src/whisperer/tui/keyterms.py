"""Editor for keyterms.txt (names and words the transcription model should
spell exactly). Edits the file itself, so it stays editable in vim too.
Dismisses with True when the file changed, else None."""

from __future__ import annotations

import os
import shlex
import subprocess
from pathlib import Path

from textual import on
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import Horizontal, Vertical
from textual.screen import ModalScreen
from textual.widgets import Button, Label, TextArea

from .. import config

TEMPLATE = """\
# whisperer key terms: names and words the transcription model should spell exactly.
# One per line; lines starting with # are ignored. Examples:
# Kvasir
# Jyrki Väänänen
"""


def _tilde(path: Path) -> str:
    home = str(Path.home())
    return "~" + str(path)[len(home):] if str(path).startswith(home + os.sep) else str(path)


def count_terms(text: str) -> int:
    return sum(1 for line in text.splitlines() if line.split("#", 1)[0].strip())


def read_file(path: Path) -> str:
    try:
        return path.read_text()
    except FileNotFoundError:
        return TEMPLATE


def write_file(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text.rstrip("\n") + "\n")


class KeytermsScreen(ModalScreen):
    DEFAULT_CSS = """
    KeytermsScreen { align: center middle; }
    KeytermsScreen > Vertical {
        width: 90; max-width: 100%; height: 85%;
        border: round $accent; background: $surface; padding: 1 2;
    }
    KeytermsScreen .title { text-style: bold; }
    KeytermsScreen .help { width: 100%; color: $text-muted; margin: 1 0; }
    KeytermsScreen TextArea { height: 1fr; }
    KeytermsScreen #buttons { height: auto; margin-top: 1; }
    KeytermsScreen #count { width: 1fr; padding: 1 0 0 0; color: $text-muted; }
    KeytermsScreen Button { margin-left: 1; }
    """
    BINDINGS = [Binding("escape", "cancel", "Cancel"), Binding("ctrl+s", "save", "Save")]

    def __init__(self, path: Path | None = None) -> None:
        super().__init__()
        self.path = path or config.KEYTERMS_FILE
        self.original = read_file(self.path)

    def compose(self) -> ComposeResult:
        with Vertical():
            yield Label("Key terms", classes="title")
            yield Label(f"Project names, people and jargon, one per line. Sent to the transcription "
                        f"model as hints and to cleanup as preferred spellings. Saved in {_tilde(self.path)}, "
                        "so you can also edit it in any editor.", classes="help")
            yield TextArea(self.original, id="text", show_line_numbers=False)
            with Horizontal(id="buttons"):
                yield Label("", id="count")
                yield Button("Open in $EDITOR", id="external")
                yield Button("Cancel", id="cancel")
                yield Button("Save", variant="primary", id="save")

    def on_mount(self) -> None:
        self._update_count()
        self.query_one(TextArea).focus()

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
        self.dismiss(True if changed else None)

    def action_save(self) -> None:
        text = self.query_one(TextArea).text
        write_file(self.path, text)
        self.dismiss(True)

    @on(Button.Pressed, "#cancel")
    def _cancel(self) -> None:
        self.action_cancel()

    @on(Button.Pressed, "#save")
    def _save(self) -> None:
        self.action_save()
