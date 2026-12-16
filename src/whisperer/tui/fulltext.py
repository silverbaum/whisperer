"""Full text of one history entry ("show more" for the one-line table rows)."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Callable

from rich.text import Text
from textual.app import ComposeResult
from textual.binding import Binding
from textual.containers import VerticalScroll
from textual.screen import ModalScreen
from textual.widgets import Footer, Label, Static

from ..engine import timing_text
from ..history import Entry


@dataclass(frozen=True)
class RecleanResult:
    text: str
    error: str | None = None
    model: str | None = None
    cost: float | None = None
    provider: str | None = None
    seconds: float | None = None


def _money(v: float | None) -> str:
    return "n/a" if v is None else f"${v:.5f}"


def _meta_line(e: Entry) -> str:
    return (f"{e.when:%Y-%m-%d %H:%M} · {e.seconds:.1f}s · {e.model}"
            + (f" + {e.cleanup_model}" if e.cleaned else "") + f" · {_money(e.cost)}")


def _timing_line(e: Entry) -> str:
    timing = timing_text(e)
    served = " · ".join(x for x in (
        f"transcribed by {e.stt_provider}" if e.stt_provider else "",
        f"cleaned by {e.cleanup_provider}" if e.cleanup_provider else "",
        f"cleanup {e.cleanup_outcome}" if e.cleanup_outcome else "") if x)
    return " · ".join(x for x in (timing, served) if x)


class FullTextScreen(ModalScreen):
    DEFAULT_CSS = """
    FullTextScreen { align: center middle; }
    #box { width: 90%; max-width: 110; height: auto; max-height: 85%;
           border: round $accent; background: $surface; padding: 0 1; }
    #meta, #timing, #reclean-status { color: $text-muted; }
    .heading { text-style: bold; margin-top: 1; }
    """
    BINDINGS = [
        Binding("escape,v,q", "close", "Close"),
        Binding("enter", "copy_and_close", "Copy & close", show=False),
        Binding("y", "copy", "Copy"),
        Binding("r", "copy_raw", "Copy raw"),
        Binding("c", "reclean", "Re-clean"),
    ]

    def __init__(self, entry: Entry, copy,
                 reclean: Callable[[Entry], RecleanResult | tuple[str, str | None]] | None = None,
                 on_recleaned: Callable[[Entry, RecleanResult], Entry] | None = None) -> None:
        super().__init__()
        self.entry = entry
        self._copy = copy  # (text, what) -> None
        self._reclean = reclean
        self._on_recleaned = on_recleaned
        self._text = entry.text
        self._recleaning = False

    def check_action(self, action: str, parameters: tuple) -> bool | None:
        if action == "reclean":
            return self._reclean is not None
        return True

    def compose(self) -> ComposeResult:
        e = self.entry
        timing = _timing_line(e)
        with VerticalScroll(id="box"):
            yield Label(_meta_line(e), id="meta")
            timing_label = Label(timing, id="timing", classes="meta")
            timing_label.display = bool(timing)
            yield timing_label
            status = Label("", id="reclean-status")
            status.display = False
            yield status
            heading = Label("Cleaned", id="text-heading", classes="heading")
            heading.display = e.cleaned
            yield heading
            yield Static(Text(self._text), id="text")
            if e.cleaned:
                yield Label("Raw", classes="heading")
                yield Static(Text(e.raw, style="dim"), id="raw")
        yield Footer()

    def action_close(self) -> None:
        self.dismiss()

    def action_copy(self) -> None:
        self._copy(self._text, "the transcript")

    def action_copy_and_close(self) -> None:
        self.action_copy()
        self.dismiss()

    def action_copy_raw(self) -> None:
        has_cleaned = self.entry.cleaned or self._text != self.entry.raw
        self._copy(self.entry.raw, "the raw transcript" if has_cleaned else "the transcript")

    def action_reclean(self) -> None:
        if self._reclean is None or self._recleaning:
            return
        self._recleaning = True
        status = self.query_one("#reclean-status", Label)
        status.update("Re-cleaning raw transcript…")
        status.display = True
        # Run on the app (like SettingsScreen updates) so closing the modal mid-request
        # still records the billed cost and saved text instead of losing self.app.
        app = self.app
        entry = self.entry
        app.run_worker(lambda: self._run_reclean(app, entry), thread=True, exclusive=True,
                       group="reclean", exit_on_error=False)

    def _run_reclean(self, app, entry: Entry) -> None:
        try:
            raw_res = self._reclean(entry)
            res = raw_res if isinstance(raw_res, RecleanResult) else RecleanResult(raw_res[0], raw_res[1])
        except Exception as e:
            res = RecleanResult(entry.raw, f"failed: {e}")
        try:
            app.call_from_thread(self._reclean_done, res)
        except RuntimeError:  # app shutting down
            pass

    def _reclean_done(self, res: RecleanResult) -> None:
        self._recleaning = False
        if self._on_recleaned is not None:
            self.entry = self._on_recleaned(self.entry, res)
        if not self.is_attached:
            return
        self.query_one("#meta", Label).update(_meta_line(self.entry))
        timing = _timing_line(self.entry)
        timing_label = self.query_one("#timing", Label)
        timing_label.update(timing)
        timing_label.display = bool(timing)
        status = self.query_one("#reclean-status", Label)
        if res.error:
            status.update(f"Re-clean fallback: {res.error}")
            self.app.notify(f"Re-clean failed ({res.error})", severity="warning", timeout=6)
            return
        self._text = self.entry.text
        self.query_one("#text", Static).update(Text(self._text))
        heading = self.query_one("#text-heading", Label)
        heading.update("Re-cleaned")
        heading.display = True
        if not self.query("#raw"):
            box = self.query_one("#box", VerticalScroll)
            box.mount(Label("Raw", classes="heading"))
            box.mount(Static(Text(self.entry.raw, style="dim"), id="raw"))
        status.display = False
        self.app.notify("Re-cleaned and saved to history — press y or enter to copy", timeout=4)
