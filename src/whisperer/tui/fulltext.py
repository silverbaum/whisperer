"""Full text of one history entry ("show more" for the one-line table rows)."""

from __future__ import annotations

from rich.text import Text
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import VerticalScroll
from textual.screen import ModalScreen
from textual.widgets import Footer, Label, Static

from ..history import Entry


def _money(v: float | None) -> str:
    return "n/a" if v is None else f"${v:.5f}"


class FullTextScreen(ModalScreen):
    DEFAULT_CSS = """
    FullTextScreen { align: center middle; }
    #box { width: 90%; max-width: 110; height: auto; max-height: 85%;
           border: round $accent; background: $surface; padding: 0 1; }
    #meta { color: $text-muted; }
    .heading { text-style: bold; margin-top: 1; }
    """
    BINDINGS = [
        Binding("escape,v,q", "close", "Close"),
        Binding("y", "copy", "Copy"),
        Binding("r", "copy_raw", "Copy raw"),
    ]

    def __init__(self, entry: Entry, copy) -> None:
        super().__init__()
        self.entry = entry
        self._copy = copy  # (text, what) -> None

    def compose(self) -> ComposeResult:
        e = self.entry
        meta = (f"{e.when:%Y-%m-%d %H:%M} · {e.seconds:.1f}s · {e.model}"
                + (f" + {e.cleanup_model}" if e.cleaned else "") + f" · {_money(e.cost)}")
        with VerticalScroll(id="box"):
            yield Label(meta, id="meta")
            if e.cleaned:
                yield Label("Cleaned", classes="heading")
            yield Static(Text(e.text), id="text")
            if e.cleaned:
                yield Label("Raw", classes="heading")
                yield Static(Text(e.raw, style="dim"), id="raw")
        yield Footer()

    def action_close(self) -> None:
        self.dismiss()

    def action_copy(self) -> None:
        self._copy(self.entry.text, "the transcript")

    def action_copy_raw(self) -> None:
        self._copy(self.entry.raw, "the raw transcript" if self.entry.cleaned else "the transcript")
