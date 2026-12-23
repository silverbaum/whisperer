"""Chunk transcription pipeline: one worker thread, diarized STT per chunk."""

from __future__ import annotations

import os
import queue
import threading
import time

from .. import openrouter
from . import channels, store
from .chunker import Chunk
from .store import Meeting

_STOP = None  # queue sentinel


def _end(text: str, limit: int = 240) -> str:
    """The last words of `text`, on one line."""
    text = " ".join(text.split())
    return text if len(text) <= limit else text[-limit:].split(" ", 1)[-1]


class Pipeline:
    def __init__(self, meeting: Meeting, *, model: str, data_policy: str,
                 keyterms: list[str] | None = None, language: str | None = None, api_key: str | None = None,
                 transcribe=openrouter.transcribe_diarized) -> None:
        self.meeting = meeting
        self._model, self._policy = model, data_policy
        self._keyterms, self._language, self._key = keyterms or None, language, api_key
        self._keyterms_refused = False
        self._transcribe = transcribe
        self._queue: queue.Queue[int | None] = queue.Queue()
        self._lock = threading.Lock()  # guards meeting.chunks/meta and the fields below
        self._save_lock = threading.Lock()  # one chunk save at a time; taken before _lock
        self._submitted = 0  # newest finished chunk; guarded by _save_lock
        self._segments: dict[int, list[openrouter.Segment]] = {}
        self._last_text: str | None = None
        self._excerpt: str | None = None
        self._last_done: float | None = None
        self._closed = False
        self._lost = 0  # chunks that could not even be saved (their audio is gone)
        self._last_error: str | None = None
        self._thread = threading.Thread(target=self._run, name="whisperer-meeting-stt", daemon=True)
        self._thread.start()

    def submit(self, chunk: Chunk) -> None:
        """Save the chunk and queue it. Never raises: it runs inside the capture callback,
        where an exception would desync the chunker; failures are counted for `status()`.
        The one exception is a submit after `join`, a caller bug: RuntimeError."""
        with self._lock:
            if self._closed:
                raise RuntimeError("pipeline is closed")
        try:
            with self._save_lock:
                self._submitted = max(self._submitted, chunk.index)
                store.save_chunk(self.meeting, chunk, lock=self._lock)  # encode and IO outside _lock
        except Exception as e:
            with self._lock:
                self._lost += 1
                self._last_error = f"chunk {chunk.index} not saved: {type(e).__name__}: {e}"
            return
        self._queue.put(chunk.index)

    def checkpoint(self, chunk: Chunk) -> None:
        """Save the chunk still being recorded, without transcribing it, so that a crash
        loses seconds instead of minutes; `submit` replaces it. A snapshot
        older than the submitted chunk is ignored. Never raises."""
        try:
            with self._save_lock:
                if chunk.index <= self._submitted:
                    return
                store.save_chunk(self.meeting, chunk, lock=self._lock, status="open")
        except Exception as e:  # nothing is lost yet: the audio is still in memory
            with self._lock:
                self._last_error = f"chunk {chunk.index} not saved yet: {type(e).__name__}: {e}"

    def retry(self, index: int) -> None:
        """Transcribe the chunk's part already on disk again (no re-save: that would
        overwrite the audio). A missing or unreadable part ends up failed."""
        self._queue.put(index)

    def join(self) -> None:
        with self._lock:
            self._closed = True
        self._queue.put(_STOP)
        self._thread.join()

    def status(self) -> dict:
        with self._lock:
            counts = {"done": 0, "pending": 0, "failed": 0}
            for c in self.meeting.chunks:
                if c.status in counts:
                    counts[c.status] += 1
            age = None if self._last_done is None else time.monotonic() - self._last_done
            return {**counts, "last_text": self._last_text, "last_age_s": age,
                    "excerpt": self._excerpt,
                    "lost": self._lost, "error": self._last_error, "keyterms_refused": self._keyterms_refused}

    def segments(self) -> dict[int, list[openrouter.Segment]]:
        with self._lock:
            return {i: list(self._segments[i]) for i in sorted(self._segments)}

    def _run(self) -> None:
        while (index := self._queue.get()) is not _STOP:
            try:
                self._process(index)
            except Exception as e:  # never let one chunk kill the worker
                try:
                    self._finish(index, [], None, error=f"{type(e).__name__}: {e}")
                except Exception as e2:  # even the bookkeeping failed (disk full, folder gone)
                    with self._lock:
                        self._last_error = f"{type(e2).__name__}: {e2}"

    def _process(self, index: int) -> None:
        audio = store.chunk_audio(self.meeting, index)
        if audio is None:
            self._finish(index, [], None, error="chunk audio missing or unreadable")
            return
        try:
            res = self._transcribe(audio, model=self._model, keyterms=self._keyterms, language=self._language,
                                   data_policy=self._policy, api_key=self._key)
        except openrouter.TranscriptionError as e:
            self._finish(index, [], None, error=str(e))
            return
        if res.dropped_keyterms:  # don't pay for a refused request with every chunk
            self._keyterms = None
            with self._lock:
                self._keyterms_refused = True
        segments, sides = channels.attribute(res.segments, store.chunk_levels(self.meeting, index))
        self._finish(index, segments, res.usage, sides=sides)

    def _finish(self, index: int, segments: list[openrouter.Segment], usage: dict | None,
                error: str | None = None, sides: dict[int, str] | None = None) -> None:
        with self._lock:
            meta = next((c for c in self.meeting.chunks if c.index == index), None)
            if meta is not None:
                meta.status, meta.error = ("failed", error) if error else ("done", None)
                meta.segments = [] if error else [
                    {"start": s.start, "end": s.end, "speaker": s.speaker, "text": s.text} for s in segments]
                meta.sides = {str(s): side for s, side in (sides or {}).items()}
            if error:
                line = f"[c{index} GAP] {error}\n"
            else:
                line = "".join(f"[c{index} sp{s.speaker}] {s.text}\n" for s in segments)
                self._segments[index] = segments
                if usage and (cost := openrouter.usage_cost(usage)) is not None:
                    self.meeting.cost_stt += cost
                self._last_text = segments[-1].text if segments else None
                if segments:
                    self._excerpt = _end(" ".join(s.text for s in segments))
                self._last_done = time.monotonic()
            fd = os.open(self.meeting.raw_transcript_path(), os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
            with os.fdopen(fd, "a", encoding="utf-8") as f:
                f.write(line)
            store.save_meta(self.meeting)
