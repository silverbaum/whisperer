"""One animated status line at the bottom of the terminal.

Recording: a pulsing dot, elapsed time and a scrolling microphone level meter.
Working: a spinner with a label ("transcribing with …"). Log lines printed
through `print_line` appear above it without mixing. Does nothing when stderr
isn't a TTY.
"""

from __future__ import annotations

import math
import sys
import threading
import time
from collections import deque
from typing import Callable

BARS = " ▁▂▃▄▅▆▇█"
SPINNER = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
RED, CYAN, DIM, RESET = "\033[31m", "\033[36m", "\033[2m", "\033[0m"
CLEAR = "\r\033[K"

# Serialises everything written to stderr while the status line is animating.
LOCK = threading.Lock()


def level_bar(rms: float) -> str:
    # Speech RMS is roughly 0.005 (quiet) to 0.3 (loud): use a log scale.
    x = 0.0 if rms <= 0 else (math.log10(rms) + 2.7) / 2.2
    return BARS[min(len(BARS) - 1, max(0, round(x * (len(BARS) - 1))))]


class StatusLine:
    def __init__(self, width: int = 24, fps: int = 15, stream=None) -> None:
        self.stream = stream or sys.stderr
        self.enabled = self.stream.isatty()
        self.width = width
        self.interval = 1 / fps
        self._mode: str | None = None  # None | "recording" | "spinner"
        self._level: Callable[[], float] = lambda: 0.0
        self._label = ""
        self._since = 0.0
        self._history: deque[str] = deque(maxlen=width)
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None

    # ------------------------------------------------------------ public

    def recording(self, level: Callable[[], float]) -> None:
        self._set("recording", level=level)

    def spinner(self, label: str) -> None:
        self._set("spinner", label=label)

    def clear(self) -> None:
        """Remove the status line and stop redrawing until the next status."""
        self._mode = None
        self._stop.set()
        thread, self._thread = self._thread, None
        if thread is not None and thread is not threading.current_thread():
            thread.join()
        if self.enabled:
            with LOCK:
                self.stream.write(CLEAR)
                self.stream.flush()

    def print_line(self, text: str) -> None:
        """Print a full line above the status line (which redraws next frame)."""
        with LOCK:
            prefix = CLEAR if self.enabled else ""
            self.stream.write(f"{prefix}{text}\n")
            self.stream.flush()

    def close(self) -> None:
        self.clear()

    # ------------------------------------------------------------ internals

    def _set(self, mode: str, level: Callable[[], float] | None = None, label: str = "") -> None:
        if level is not None:
            self._level = level
        self._label = label
        self._since = time.monotonic()
        self._history = deque(" " * self.width, maxlen=self.width)
        self._mode = mode
        if self.enabled and self._thread is None:
            self._stop.clear()
            self._thread = threading.Thread(target=self._run, daemon=True, name="whisperer-status")
            self._thread.start()

    def _frame(self) -> str | None:
        mode, t = self._mode, time.monotonic() - self._since
        if mode == "recording":
            self._history.append(level_bar(self._level()))
            dot = "●" if int(t * 2) % 2 == 0 else "○"
            return f"{RED}{dot}{RESET} recording {t:4.1f}s {DIM}│{RESET}{''.join(self._history)}{DIM}│{RESET}"
        if mode == "spinner":
            ch = SPINNER[int(t / self.interval) % len(SPINNER)]
            return f"{CYAN}{ch}{RESET} {self._label} {DIM}{t:.1f}s{RESET}"
        return None

    def _run(self) -> None:
        while not self._stop.wait(self.interval):
            frame = self._frame()
            if frame is None:
                continue
            with LOCK:
                if self._mode is not None:  # may have been cleared meanwhile
                    self.stream.write(CLEAR + frame)
                    self.stream.flush()
