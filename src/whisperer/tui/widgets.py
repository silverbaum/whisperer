"""Dashboard widgets."""

from __future__ import annotations

import time
from collections import deque
from typing import Callable

from rich.text import Text
from textual.widget import Widget
from textual.widgets import Static

from ..indicator import SPINNER, level_bar


def pretty_hotkey(spec: str) -> str:
    """'<ctrl>+<alt>+<space>' → 'ctrl+alt+space'."""
    return spec.replace("<", "").replace(">", "")


class StateView(Widget):
    """The big status area: idle hint, live recording meter or a spinner."""

    DEFAULT_CSS = """
    StateView {
        height: 5;  /* border-box: 2 border + 2 padding + 1 line of content */
        content-align: center middle;
        padding: 1 2;
    }
    """

    METER_WIDTH = 32

    def __init__(self, level: Callable[[], float] = lambda: 0.0, **kw) -> None:
        super().__init__(**kw)
        self.level = level
        self.mode = "idle"  # idle | recording | working
        self.label = ""
        self.hint = ""
        self._since = time.monotonic()
        self._history: deque[str] = deque(" " * self.METER_WIDTH, maxlen=self.METER_WIDTH)

    def on_mount(self) -> None:
        # Only ticks while recording or working; idle costs no wakeups.
        self._timer = self.set_interval(1 / 15, self._tick, pause=self.mode == "idle")

    def idle(self, hint: str) -> None:
        self.hint = hint
        self._set("idle")

    def recording(self) -> None:
        self._history = deque(" " * self.METER_WIDTH, maxlen=self.METER_WIDTH)
        self._set("recording")

    def working(self, label: str, *, reset_timer: bool = True) -> None:
        self.label = label
        if self.mode == "working" and not reset_timer:
            self.refresh()
            return
        self._set("working")

    def _set(self, mode: str) -> None:
        self.mode = mode
        self._since = time.monotonic()
        timer = getattr(self, "_timer", None)
        if timer is not None:
            timer.pause() if mode == "idle" else timer.resume()
        self.refresh()

    def _tick(self) -> None:
        if self.mode == "recording":
            self._history.append(level_bar(self.level()))
        if self.mode != "idle":
            self.refresh()

    def render(self) -> Text:
        t = time.monotonic() - self._since
        if self.mode == "recording":
            dot = "●" if int(t * 2) % 2 == 0 else "○"
            return Text.assemble((dot, "bold red"), f" recording {t:4.1f}s  ",
                                 ("│", "dim"), ("".join(self._history), "red"), ("│", "dim"),
                                 ("   esc discards", "dim"))
        if self.mode == "working":
            ch = SPINNER[int(t * 15) % len(SPINNER)]
            return Text.assemble((ch, "bold cyan"), f" {self.label} ", (f"{t:.1f}s", "dim"),
                                 ("   esc discards the result", "dim"))
        return Text(self.hint, style="dim")


class SettingRow(Static):
    """One 'Label  value  key hints' line in the settings panel."""

    DEFAULT_CSS = """
    SettingRow { height: 1; }
    """

    plain = ""

    def show(self, label: str, value: str, keys: str) -> None:
        self.plain = f"{label} {value} {keys}"
        self.update(Text.assemble((f"{label:<9}", "bold"), value, "  ", (keys, "dim")))
