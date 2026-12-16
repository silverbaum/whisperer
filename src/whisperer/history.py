"""Dictation history: one JSON object per line in ~/.local/share/whisperer/
history.jsonl, oldest first, trimmed to the `history_size` setting.

This is the only place dictated text is stored on disk. history_size = 0
keeps nothing (and deletes the file).
"""

from __future__ import annotations

import json
import os
import statistics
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
    # Timings in seconds and what served the request; absent in entries saved
    # before whisperer recorded them (they load as None).
    queue_s: float | None = None
    stt_s: float | None = None
    cleanup_s: float | None = None
    insert_s: float | None = None
    total_s: float | None = None
    cleanup_outcome: str | None = None
    stt_provider: str | None = None
    cleanup_provider: str | None = None

    @classmethod
    def from_dictation(cls, d: Dictation, when: datetime | None = None) -> "Entry":
        r = lambda v: None if v is None else round(v, 3)  # noqa: E731
        return cls(time=(when or datetime.now()).isoformat(timespec="seconds"), text=d.text, raw=d.raw,
                   seconds=d.seconds, model=d.model, cleanup_model=d.cleanup_model,
                   stt_cost=d.stt_cost, cleanup_cost=d.cleanup_cost, inserted=d.inserted,
                   queue_s=r(d.queue_s), stt_s=r(d.stt_s), cleanup_s=r(d.cleanup_s), insert_s=r(d.insert_s),
                   total_s=r(d.total_s), cleanup_outcome=d.cleanup_outcome,
                   stt_provider=d.stt_provider, cleanup_provider=d.cleanup_provider)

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
_NUMBERS = {"stt_cost", "cleanup_cost", "queue_s", "stt_s", "cleanup_s", "insert_s", "total_s"}


class History:
    def __init__(self, size: int, path: Path | None = None) -> None:
        self.path = path or HISTORY_FILE  # looked up at call time (tests redirect it)
        self.size = max(0, size)
        self._lock = threading.Lock()
        # Cached (mtime_ns, st_size) -> line count so add() avoids re-reading
        # the whole file on every append while under self.size.
        self._known_stat: tuple[int, int] | None = None
        self._line_count: int | None = None

    def _stat_key(self) -> tuple[int, int] | None:
        try:
            st = self.path.stat()
            return (st.st_mtime_ns, st.st_size)
        except OSError:
            return None

    def _remember_lines(self, count: int) -> None:
        self._line_count = count
        self._known_stat = self._stat_key()

    def _forget_lines(self) -> None:
        self._line_count = None
        self._known_stat = None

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
                values = {k: data.get(k) for k in _FIELDS}
                for k in _NUMBERS:  # a hand-edited or garbled number must not break rendering
                    if isinstance(values[k], bool) or not isinstance(values[k], (int, float)):
                        values[k] = None
                entry = Entry(**values)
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
            before = self._stat_key()
            known = self._line_count if before is not None and before == self._known_stat else (
                0 if before is None else None
            )
            # 0600: dictated text is private, readable by this user only.
            fd = os.open(self.path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
            with os.fdopen(fd, "a", encoding="utf-8") as f:
                f.write(json.dumps(asdict(entry), ensure_ascii=False) + "\n")
            if known is not None and known + 1 <= self.size:
                self._remember_lines(known + 1)
            else:
                self._trim()
        return entry

    def resize(self, size: int) -> None:
        """Apply a new history_size right away (0 deletes the file)."""
        self.size = max(0, size)
        with self._lock:
            if self.size == 0:
                self.path.unlink(missing_ok=True)
                self._forget_lines()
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

    def replace(self, old: Entry, new: Entry) -> bool:
        """Replace one entry (the newest matching time and text) in place."""
        with self._lock:
            entries = self._load_all()
            for i in range(len(entries) - 1, -1, -1):
                if entries[i].time == old.time and entries[i].text == old.text:
                    entries[i] = new
                    self._write(entries)
                    return True
            return False

    def clear(self) -> None:
        with self._lock:
            self.path.unlink(missing_ok=True)
            self._forget_lines()

    def _trim(self) -> None:
        try:
            lines = self.path.read_text(encoding="utf-8").splitlines()
        except OSError:
            self._forget_lines()
            return
        if len(lines) > self.size:
            self._write_lines(lines[-self.size:])
        else:
            self._remember_lines(len(lines))

    def _write(self, entries: list[Entry]) -> None:
        self._write_lines([json.dumps(asdict(e), ensure_ascii=False) for e in entries])

    def _write_lines(self, lines: list[str]) -> None:
        target = self.path.resolve()
        if not lines:
            target.unlink(missing_ok=True)
            self._forget_lines()
            return
        target.parent.mkdir(parents=True, exist_ok=True)
        tmp = target.with_name(f".{target.name}.{os.getpid()}.{threading.get_ident()}.tmp")
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                f.write("\n".join(lines) + "\n")
            tmp.replace(target)  # atomic: never leaves a half-written history
        except Exception:
            tmp.unlink(missing_ok=True)
            raise
        self._remember_lines(len(lines))


# ---------------------------------------------------------------- statistics


def _pct(values: list[float], q: float) -> float:
    values = sorted(values)
    return values[min(len(values) - 1, round(q * (len(values) - 1)))]


def stats(entries: list[Entry]) -> str:
    """Median and p95 per stage, per model and provider, and how often cleanup
    fell back to the raw text. Only entries with timings count."""
    timed = [e for e in entries if e.total_s is not None]
    if not timed:
        return "No timings yet: they are recorded for dictations made from now on."
    lines = [f"{len(timed)} timed dictation{'s' * (len(timed) != 1)}  (median / p95 seconds)", ""]

    def row(label: str, values: list[float]) -> None:
        if values:
            lines.append(f"  {label:<44} {statistics.median(values):6.2f} {_pct(values, 0.95):6.2f}   n={len(values)}")

    for label, attr in (("total, end of recording to paste", "total_s"), ("waiting in queue", "queue_s"),
                        ("transcription", "stt_s"), ("cleanup", "cleanup_s"), ("paste", "insert_s")):
        row(label, [getattr(e, attr) for e in timed if getattr(e, attr) is not None])
    groups: dict[str, list[float]] = {}
    for e in timed:
        if e.stt_s is not None:
            groups.setdefault(f"transcription · {e.model}" + (f" @{e.stt_provider}" if e.stt_provider else ""),
                              []).append(e.stt_s)
        if e.cleanup_s is not None and e.cleanup_model:
            groups.setdefault(f"cleanup · {e.cleanup_model}"
                              + (f" @{e.cleanup_provider}" if e.cleanup_provider else ""), []).append(e.cleanup_s)
    if groups:
        lines.append("")
        for label in sorted(groups):
            row(label, groups[label])
    cleaned = [e for e in timed if e.cleanup_outcome]
    if cleaned:
        fell = [e for e in cleaned if e.cleanup_outcome.startswith("fallback")]
        lines += ["", f"  cleanup fell back to the raw text in {len(fell)} of {len(cleaned)} "
                      f"({100 * len(fell) / len(cleaned):.0f}%)"]
    return "\n".join(lines)
