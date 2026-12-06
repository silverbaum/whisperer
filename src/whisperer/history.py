"""Dictation history: one JSON object per line in ~/.local/share/whisperer/
history.jsonl, oldest first, trimmed to the `history_size` setting.

This is the only place dictated text is stored on disk. history_size = 0
keeps nothing (and deletes the file).
"""

from __future__ import annotations

import json
import os
import threading
from dataclasses import asdict, dataclass, fields
from datetime import date, datetime
from pathlib import Path

from .config import DATA_DIR
from .engine import Dictation

HISTORY_FILE = DATA_DIR / "history.jsonl"


@dataclass(frozen=True)
class Entry:
    time: str  # ISO 8601, local time
    text: str
    raw: str
    seconds: float
    model: str
    cleanup_model: str | None
    stt_cost: float | None
    cleanup_cost: float | None
    inserted: bool

    @classmethod
    def from_dictation(cls, d: Dictation, when: datetime | None = None) -> "Entry":
        return cls(time=(when or datetime.now()).isoformat(timespec="seconds"), text=d.text, raw=d.raw,
                   seconds=d.seconds, model=d.model, cleanup_model=d.cleanup_model,
                   stt_cost=d.stt_cost, cleanup_cost=d.cleanup_cost, inserted=d.inserted)

    @property
    def when(self) -> datetime:
        return datetime.fromisoformat(self.time)

    @property
    def cost(self) -> float | None:
        known = [c for c in (self.stt_cost, self.cleanup_cost) if c is not None]
        return sum(known) if known else None

    @property
    def cleaned(self) -> bool:
        return bool(self.cleanup_model) and self.text != self.raw


_FIELDS = {f.name for f in fields(Entry)}


class History:
    def __init__(self, size: int, path: Path | None = None) -> None:
        self.path = path or HISTORY_FILE  # looked up at call time (tests redirect it)
        self.size = max(0, size)
        self._lock = threading.Lock()

    # ------------------------------------------------------------ reading

    def load(self) -> list[Entry]:
        """The newest `size` entries, oldest first. Unreadable lines are skipped."""
        entries = self._load_all()
        return entries[-self.size:] if self.size else []

    def _load_all(self) -> list[Entry]:
        """Every readable entry in the file, oldest first."""
        try:
            lines = self.path.read_text(encoding="utf-8").splitlines()
        except OSError:
            return []
        out = []
        for line in lines:
            try:
                data = json.loads(line)
                entry = Entry(**{k: data.get(k) for k in _FIELDS})
                entry.when  # must have a valid timestamp
                if not isinstance(entry.text, str) or not isinstance(entry.raw, str):
                    raise ValueError("missing text")
            except (ValueError, TypeError, AttributeError):
                continue
            out.append(entry)
        return out

    def cost_on(self, day: date) -> float:
        return sum(e.cost or 0.0 for e in self.load() if e.when.date() == day)

    # ------------------------------------------------------------ writing

    def add(self, d: Dictation, when: datetime | None = None) -> Entry | None:
        """Append a dictation (no-op when size is 0) and trim the file."""
        if self.size == 0:
            return None
        entry = Entry.from_dictation(d, when)
        with self._lock:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            # 0600: dictated text is private, readable by this user only.
            fd = os.open(self.path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
            with os.fdopen(fd, "a", encoding="utf-8") as f:
                f.write(json.dumps(asdict(entry), ensure_ascii=False) + "\n")
            self._trim()
        return entry

    def resize(self, size: int) -> None:
        """Apply a new history_size right away (0 deletes the file)."""
        self.size = max(0, size)
        with self._lock:
            if self.size == 0:
                self.path.unlink(missing_ok=True)
            else:
                self._trim()

    def delete(self, entry: Entry) -> bool:
        """Remove one entry (the newest matching time and text), leaving every
        other line in the file alone. Returns True if found."""
        with self._lock:
            entries = self._load_all()
            for i in range(len(entries) - 1, -1, -1):
                if entries[i].time == entry.time and entries[i].text == entry.text:
                    del entries[i]
                    self._write(entries)
                    return True
            return False

    def clear(self) -> None:
        with self._lock:
            self.path.unlink(missing_ok=True)

    def _trim(self) -> None:
        try:
            lines = self.path.read_text(encoding="utf-8").splitlines()
        except OSError:
            return
        if len(lines) > self.size:
            self._write_lines(lines[-self.size:])

    def _write(self, entries: list[Entry]) -> None:
        self._write_lines([json.dumps(asdict(e), ensure_ascii=False) for e in entries])

    def _write_lines(self, lines: list[str]) -> None:
        if not lines:
            self.path.unlink(missing_ok=True)
            return
        tmp = self.path.with_suffix(".tmp")
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write("\n".join(lines) + "\n")
        tmp.replace(self.path)  # atomic: never leaves a half-written history
