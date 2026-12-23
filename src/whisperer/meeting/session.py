"""Run a meeting in a child process, for a front end such as the dashboard.

`whisperer meetings start --events` does the recording and everything after it, and prints one
JSON object per line (see `Runner` in cli.py). This side only starts it, follows the events
and asks it to stop, so a front end needs neither the capture code nor the main run loop that
capture wants for itself. No UI code here, so another front end can use it too.

The child's stdin is a lifeline: "stop" ends the recording, and so does the pipe closing, so
the meeting is finished in the background even if the front end is killed.
"""

from __future__ import annotations

import json
import subprocess
import sys
import threading
from typing import Callable


def command(device: str | None) -> list[str]:
    # -P: a folder called whisperer in the current directory must not be imported instead.
    return [sys.executable, "-P", "-m", "whisperer", "meetings", "start", "--events",
            *(["-d", device] if device else [])]


def summarize(meeting_id: str) -> tuple[bool, str]:
    """Write a meeting's summary again, in a process that outlives the front end. Blocks;
    returns whether it worked and the last thing it said."""
    try:
        r = subprocess.run([sys.executable, "-P", "-m", "whisperer", "meetings", "summarize", meeting_id],
                           stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                           encoding="utf-8", errors="replace", start_new_session=True)
    except OSError as e:
        return False, str(e)
    lines = r.stdout.strip().splitlines()
    return r.returncode == 0, lines[-1] if lines else f"exit {r.returncode}"


class MeetingSession:
    """`on_event` gets the child's events as dicts, on a reader thread, and at the very end
    {"event": "exited", "code", "finished": whether a meeting was saved, "detail": its last words}."""

    def __init__(self, on_event: Callable[[dict], None],
                 command: Callable[[str | None], list[str]] = command) -> None:
        self._on_event = on_event
        self._command = command
        self._proc: subprocess.Popen | None = None
        self.state = "idle"  # idle | starting | recording | finishing
        self.level = 0.0  # loudness of the latest audio, 0..1 (for meters)
        self.excerpt: str | None = None  # the end of the latest transcribed chunk

    def start(self, device: str | None = None) -> bool:
        """False if a meeting is already running here."""
        if self.state != "idle":
            return False
        self.state, self.level, self.excerpt = "starting", 0.0, None
        try:
            # stderr joins stdout so nothing is ever printed over the front end; its own session
            # so that a Ctrl-C or a closing terminal reaches it only through the lifeline.
            self._proc = subprocess.Popen(self._command(device), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                          stderr=subprocess.STDOUT, text=True, encoding="utf-8", errors="replace",
                                          start_new_session=True)
        except OSError as e:
            self.state = "idle"
            self._on_event({"event": "exited", "code": None, "finished": False, "detail": str(e)})
            return True
        threading.Thread(target=self._read, args=(self._proc,), daemon=True, name="whisperer-meeting-events").start()
        return True

    def stop(self) -> None:
        """End the recording; the child then writes the transcript and the summary."""
        if self.state in ("starting", "recording"):
            self.state = "finishing"
            self._send("stop\n")

    def close(self) -> None:
        """Let go of the child: a recording ends, and the meeting is finished without us."""
        if self._proc is not None and self._proc.stdin is not None:
            try:
                self._proc.stdin.close()
            except OSError:
                pass

    def _send(self, text: str) -> None:
        try:
            self._proc.stdin.write(text)
            self._proc.stdin.flush()
        except (OSError, ValueError):  # already gone; "exited" is on its way
            pass

    def _read(self, proc: subprocess.Popen) -> None:
        detail, finished = "", False
        for line in proc.stdout:
            line = line.strip()
            try:
                event = json.loads(line)
                kind = event["event"]
            except (ValueError, TypeError, KeyError):  # a warning or a traceback
                detail = line or detail
                continue
            if kind == "level":
                self.level = event["level"]
            elif kind == "status":
                self.excerpt = event.get("excerpt") or self.excerpt
            elif kind == "message":
                detail = event["text"]
            elif kind == "started" and self.state == "starting":
                self.state = "recording"
            elif kind == "finishing":
                self.state, self.level = "finishing", 0.0
            elif kind == "finished":
                finished = True
            self._on_event(event)
        code = proc.wait()
        self.close()
        proc.stdout.close()
        self.state, self.level = "idle", 0.0
        self._on_event({"event": "exited", "code": code, "finished": finished,
                        "detail": "" if code == 0 else detail})
