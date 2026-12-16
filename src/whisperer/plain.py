"""Plain terminal front end: turns engine events into log lines plus one
animated status line (recording meter, transcribing/cleanup spinner)."""

from __future__ import annotations

import sys

from .engine import Dictation, Event, Notice, Phase, PhaseChanged, RecordingStarted, RecordingStopped, timing_text
from .indicator import CLEAR, LOCK, StatusLine


def log(msg: str) -> None:
    # CLEAR wipes a half-drawn status line so the two don't mix.
    with LOCK:
        clear = CLEAR if sys.stderr.isatty() else ""
        print(f"{clear}whisperer: {msg}", file=sys.stderr, flush=True)


def fmt_cost(cost: float | None) -> str:
    return "n/a" if cost is None else f"${cost:.5f}"


def cost_line(d: Dictation) -> str:
    total = fmt_cost(d.cost)
    if d.cleanup_model is None:
        line = f"cost {total}"
    else:
        line = f"cost {total} (transcription {fmt_cost(d.stt_cost)} + cleanup {fmt_cost(d.cleanup_cost)})"
    timing = timing_text(d)
    return f"{line}, took {timing}" if timing else line


class PlainUI:
    def __init__(self, level=lambda: 0.0, show_session_cost: bool = True, echo_text: bool = True) -> None:
        self.status = StatusLine()
        self.level = level  # mic loudness for the recording meter
        self.show_session_cost = show_session_cost
        self.echo_text = echo_text  # False when the caller prints the text itself
        self.session_cost = 0.0

    def handle(self, event: Event) -> None:
        if isinstance(event, RecordingStarted):
            if self.status.enabled:
                self.status.recording(self.level)
            else:
                log("recording…")
        elif isinstance(event, RecordingStopped):
            self.status.clear()
            if event.accepted:
                log(f"captured {event.seconds:.1f}s")
            else:
                log(f"too short ({event.seconds:.2f}s), ignored")
        elif isinstance(event, PhaseChanged):
            if event.phase is Phase.IDLE:
                self.status.clear()
            else:
                q = f" ({event.queued} queued)" if event.queued else ""
                label = f"{event.phase.value} with {event.model}…{q}"
                if self.status.enabled:
                    self.status.spinner(label)
                else:
                    log(label)
        elif isinstance(event, Dictation):
            if event.cleanup_model and event.text != event.raw:
                log(f"raw: {event.raw}")
            if self.echo_text:
                log(f"→ {event.text}" if event.inserted else f"NOT INSERTED: {event.text}")
            self.session_cost += event.cost or 0.0
            line = cost_line(event)
            if self.show_session_cost:
                line += f", session ${self.session_cost:.4f}"
            log(line)
        elif isinstance(event, Notice):
            log(event.message)

    def close(self) -> None:
        self.status.close()
