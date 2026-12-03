"""Animated "recording" line for the terminal: a pulsing dot, elapsed time
and a scrolling microphone level meter. Does nothing when stderr isn't a TTY."""

from __future__ import annotations

import math
import sys
import threading
import time
from collections import deque
from typing import Callable

BARS = " ▁▂▃▄▅▆▇█"
RED, DIM, RESET = "\033[31m", "\033[2m", "\033[0m"
CLEAR = "\r\033[K"


class Indicator:
    def __init__(self, level: Callable[[], float], width: int = 24, fps: int = 15) -> None:
        self.level = level  # returns the current mic RMS, 0..1
        self.width = width
        self.interval = 1 / fps
        self.enabled = sys.stderr.isatty()
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None

    def start(self) -> None:
        if not self.enabled or self._thread:
            return
        self._stop.clear()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        if not self._thread:
            return
        self._stop.set()
        self._thread.join()
        self._thread = None
        sys.stderr.write(CLEAR)
        sys.stderr.flush()

    def _bar(self, rms: float) -> str:
        # Speech RMS is roughly 0.005 (quiet) to 0.3 (loud): use a log scale.
        x = 0.0 if rms <= 0 else (math.log10(rms) + 2.7) / 2.2
        return BARS[min(len(BARS) - 1, max(0, round(x * (len(BARS) - 1))))]

    def _run(self) -> None:
        start = time.monotonic()
        history: deque[str] = deque(" " * self.width, maxlen=self.width)
        while not self._stop.wait(self.interval):
            t = time.monotonic() - start
            history.append(self._bar(self.level()))
            dot = "●" if int(t * 2) % 2 == 0 else "○"
            sys.stderr.write(f"{CLEAR}{RED}{dot}{RESET} recording {t:4.1f}s {DIM}│{RESET}{''.join(history)}{DIM}│{RESET}")
            sys.stderr.flush()
