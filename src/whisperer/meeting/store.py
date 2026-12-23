"""Meeting folders on disk: meta.json, per-chunk FLAC parts and the markdown outputs.

Layout: DATA_DIR/meetings/YYYYMMDD-HHMMSS[-N]/{meta.json, chunks/NNNN.flac,
transcript.raw.md, transcript.md, summary.md}. Audio is kept per chunk so a crash or
an STT failure can be retried later with `meetings finalize`.
"""

from __future__ import annotations

import contextlib
import datetime
import io
import json
import os
import re
import secrets
import shutil
import time
from dataclasses import asdict, dataclass, field, fields
from pathlib import Path
from typing import IO

import numpy as np

from .. import audio, config
from .channels import Levels
from .chunker import Chunk

FLAC_MAGIC = b"fLaC"
RATE = 16000
LOCK_NAME = ".lock"  # held by the process that records or changes the meeting


class MeetingNotFound(ValueError):
    pass


@dataclass
class ChunkMeta:
    index: int
    offset_s: float
    duration_s: float
    status: str = "pending"  # open (still being recorded) / pending / done / failed
    error: str | None = None
    segments: list[dict] = field(default_factory=list)  # {start, end, speaker, text}; filled when done
    sides: dict[str, str] = field(default_factory=dict)  # {local speaker: "mic" / "call" / "unsure"}


@dataclass
class Meeting:
    id: str
    path: Path
    title: str | None
    started: str  # ISO 8601
    ended: str | None
    duration_s: float
    model: str
    summary_model: str
    chunks: list[ChunkMeta]
    cost_stt: float
    cost_summary: float
    summary_status: str | None  # None / "ok" / "failed: reason"
    speakers: dict[str, str] = field(default_factory=dict)
    cleanup_status: str | None = None  # None / "ok" / "partial: reason" / "failed: reason"
    cost_cleanup: float = 0.0
    cleanup_model: str | None = None  # what cleaned transcript.md; None: not cleaned, or not recorded
    # The "Speaker N" labels shown as "You". None: not known; []: the user said none of them.
    you: list[str] | None = None
    names: dict[str, str] = field(default_factory=dict)  # {"Speaker N": name the user gave}

    def chunk_path(self, index: int) -> Path:
        return self.path / "chunks" / f"{index:04d}.flac"

    def levels_path(self, index: int) -> Path:
        return self.path / "chunks" / f"{index:04d}.levels.npy"

    def raw_transcript_path(self) -> Path:
        return self.path / "transcript.raw.md"

    def transcript_path(self) -> Path:
        return self.path / "transcript.md"

    def summary_path(self) -> Path:
        return self.path / "summary.md"


def meetings_dir() -> Path:
    return config.DATA_DIR / "meetings"


def create(started: datetime.datetime, *, title: str | None, model: str, summary_model: str) -> Meeting:
    root = meetings_dir()
    data_dir = root.parent
    fresh = not data_dir.exists()  # only tighten a directory we create, never the user's existing one
    root.mkdir(parents=True, exist_ok=True, mode=0o700)  # mode applies to the leaf only
    if fresh:
        data_dir.chmod(0o700)
    root.chmod(0o700)
    base = started.strftime("%Y%m%d-%H%M%S")
    n = 1
    while True:
        name = base if n == 1 else f"{base}-{n}"
        folder = root / name
        try:
            folder.mkdir(mode=0o700)
            break
        except FileExistsError:
            n += 1
    (folder / "chunks").mkdir(mode=0o700)
    meeting = Meeting(
        id=name, path=folder, title=title, started=started.isoformat(), ended=None,
        duration_s=0.0, model=model, summary_model=summary_model, chunks=[],
        cost_stt=0.0, cost_summary=0.0, summary_status=None,
    )
    save_meta(meeting)
    return meeting


def save_meta(meeting: Meeting) -> None:
    data = asdict(meeting)
    data.pop("id")
    data.pop("path")
    config._write_atomic(meeting.path / "meta.json", json.dumps(data, indent=2, ensure_ascii=False) + "\n")


def load_meta(path: Path) -> Meeting:
    data = json.loads((path / "meta.json").read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError("meta.json is not an object")
    # Unknown keys (a newer version's meta) are ignored rather than hiding the meeting.
    chunk_fields = {f.name for f in fields(ChunkMeta)}
    data["chunks"] = [ChunkMeta(**{k: v for k, v in c.items() if k in chunk_fields})
                      for c in data.get("chunks", [])]
    meeting_fields = {f.name for f in fields(Meeting)} - {"id", "path"}
    return Meeting(id=path.name, path=path, **{k: v for k, v in data.items() if k in meeting_fields})


def _write_bytes_atomic(path: Path, data: bytes) -> None:
    """Sibling temp file + os.replace, created 0600 like config._write_atomic (write_bytes
    would honour the umask and leave the audio world-readable)."""
    # A unique name opened O_EXCL: a stale temp file can never be reused with another mode.
    tmp = path.with_name(f".{path.name}.{secrets.token_hex(6)}.tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
        tmp.replace(path)
    except Exception:
        tmp.unlink(missing_ok=True)
        raise


def save_chunk(meeting: Meeting, chunk: Chunk, lock=None, status: str = "pending") -> None:
    """Record the chunk (as pending, by default) in meta.json first, then write its part. A crash in
    between leaves a pending entry with no audio (finalize reports it), never orphan audio
    that the meta does not list. `lock` guards meeting.chunks and meta.json (the encode and the
    part write run outside it); if meta.json can't be written the in-memory list is restored."""
    data = audio.encode(chunk.samples, chunk.sample_rate, "flac")
    with lock or contextlib.nullcontext():
        old = meeting.chunks
        meeting.chunks = sorted(
            [c for c in old if c.index != chunk.index]
            + [ChunkMeta(chunk.index, chunk.offset_s, chunk.duration_s, status)],
            key=lambda c: c.index,
        )
        try:
            save_meta(meeting)
        except Exception:
            meeting.chunks = old
            raise
    meeting.chunk_path(chunk.index).parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    _write_bytes_atomic(meeting.chunk_path(chunk.index), data)
    if chunk.levels:
        buf = io.BytesIO()
        np.save(buf, np.stack([chunk.levels["mic"], chunk.levels["system"]]), allow_pickle=False)
        _write_bytes_atomic(meeting.levels_path(chunk.index), buf.getvalue())


def chunk_levels(meeting: Meeting, index: int) -> Levels | None:
    try:
        mic, system = np.load(io.BytesIO(meeting.levels_path(index).read_bytes()), allow_pickle=False)
    except (OSError, ValueError, EOFError):  # recorded before levels were kept, or damaged
        return None
    return {"mic": mic, "system": system}


def chunk_audio(meeting: Meeting, index: int) -> bytes | None:
    try:
        data = meeting.chunk_path(index).read_bytes()
    except OSError:
        return None
    return data if data.startswith(FLAC_MAGIC) else None


def chunk_samples(meeting: Meeting, index: int) -> np.ndarray | None:
    import soundfile

    data = chunk_audio(meeting, index)
    if data is None:
        return None
    try:
        return soundfile.read(io.BytesIO(data), dtype="float32")[0]
    except soundfile.LibsndfileError:
        return None


_ID_RE = re.compile(r"^(\d{8})-(\d{6})(?:-(\d+))?$")  # YYYYMMDD-HHMMSS[-N]


def _sort_key(folder: Path) -> tuple[str, int]:
    m = _ID_RE.match(folder.name)
    if not m:
        raise ValueError(f"not a meeting folder name: {folder.name}")
    return m.group(1) + m.group(2), int(m.group(3) or 1)


def list_meetings() -> list[Meeting]:
    root = meetings_dir()
    if not root.is_dir():
        return []
    found = []
    for folder in root.iterdir():
        if not folder.is_dir():
            continue
        try:
            key = _sort_key(folder)
            meeting = load_meta(folder)
        except (OSError, ValueError, KeyError, TypeError):
            continue  # not a meeting folder, or no/unreadable/odd meta.json
        found.append((key, meeting))
    found.sort(key=lambda pair: pair[0], reverse=True)
    return [m for _, m in found]


def resolve(spec: str) -> Meeting:
    meetings = list_meetings()
    if spec == "latest":
        if not meetings:
            raise MeetingNotFound("no meetings yet; record one with `whisperer meetings start`")
        return meetings[0]
    if spec.isdigit() and 1 <= int(spec) <= len(meetings):
        return meetings[int(spec) - 1]
    exact = [m for m in meetings if m.id == spec]
    if exact:
        return exact[0]
    prefixed = [m for m in meetings if m.id.startswith(spec)]
    if len(prefixed) == 1:
        return prefixed[0]
    if len(prefixed) > 1:
        raise MeetingNotFound(f"meeting id {spec!r} is ambiguous: {', '.join(m.id for m in prefixed)}")
    raise MeetingNotFound(f"no meeting matches {spec!r} (see `whisperer meetings`)")


def delete(meeting: Meeting) -> None:
    shutil.rmtree(meeting.path)


def _try_lock(path: Path, mode: str) -> IO | None:
    """The open, exclusively locked file, or None if another process holds it. The lock
    goes away with the process, however it ends."""
    import fcntl

    f = open(path, mode)
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        f.close()
        return None
    return f


def _locked(path: Path) -> bool:
    try:
        f = _try_lock(path, "r")  # read-only: a probe must not create the file
    except OSError:
        return False
    if f is None:
        return True
    f.close()
    return False


def acquire(meeting: Meeting) -> IO | None:
    """Claim the meeting for changes until the returned file is closed; None if another
    process is recording it or working on it."""
    for _ in range(5):
        if f := _try_lock(meeting.path / LOCK_NAME, "a+"):
            return f
        time.sleep(0.02)  # it may only have been a `busy` probe
    return None


def busy(meeting: Meeting) -> bool:
    """Whether some process is recording or processing this meeting."""
    return _locked(meeting.path / LOCK_NAME)


def recording_now() -> bool:
    """True while a `whisperer meetings start` process holds meeting.lock."""
    return _locked(config.CACHE_DIR / "meeting.lock")


def any_active() -> bool:
    """Whether any whisperer process is recording or processing a meeting."""
    return recording_now() or any(busy(m) for m in list_meetings())
