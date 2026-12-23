"""Mix the meeting's mic and system streams and cut them into chunks.

Buffers arrive per channel, at irregular sizes, each with a PTS on the shared meeting
clock. Both channels are placed on one timeline (sample index = (pts - origin) * rate,
origin = the first buffer's PTS), summed (mic x0.7, system x1.0) and cut into chunks:
at the first quiet stretch once `min_s` is reached, or exactly at `max_s`.

SCK may deliver the two channels on different threads at once, so every public method
takes the chunker's lock.
"""

from __future__ import annotations

import threading
from collections.abc import Callable
from dataclasses import dataclass

import numpy as np

from .channels import FRAME_S as LEVEL_FRAME_S
from .channels import SILENCE_DB, Levels

GAINS = {"mic": 0.7, "system": 1.0}
FRAME_S = 0.02
# A channel that falls this far behind the other no longer holds output back.
MAX_SKEW_S = 2.0
# PTS gaps/overlaps this small (2 ms) are timestamp jitter, not lost or repeated audio.
JITTER_S = 0.002
# A pause is quieter than `silence_db`, or than this much over the room's noise floor (a fan, a
# noisy line). The floor is at most MAX_FLOOR_DB: louder than that is somebody talking.
ABOVE_FLOOR_DB, MAX_FLOOR_DB = 6.0, -36.0
FLOOR_EVERY = 50  # frames between two looks at the noise floor


@dataclass
class Chunk:
    index: int  # 1-based
    offset_s: float  # start on the meeting clock (0 = first buffer)
    samples: np.ndarray  # float32 mono, in [-1, 1]
    sample_rate: int = 16000
    levels: Levels | None = None  # each channel's loudness before the mix, see channels.py

    @property
    def duration_s(self) -> float:
        return len(self.samples) / self.sample_rate


class Chunker:
    def __init__(
        self,
        on_chunk: Callable[[Chunk], None],
        *,
        sample_rate: int = 16000,
        min_s: float = 180.0,
        max_s: float = 600.0,
        silence_s: float = 0.8,
        silence_db: float = -50.0,
    ) -> None:
        self._lock = threading.RLock()  # reentrant: _emit takes a snapshot
        self._on_chunk = on_chunk
        self._sr = sample_rate
        self._min_n = int(min_s * sample_rate)
        self._max_n = max(1, int(max_s * sample_rate))
        self._silence_n = int(silence_s * sample_rate)
        self._frame_n = max(1, int(FRAME_S * sample_rate))
        self._min_thr = self._thr = 10 ** (silence_db / 20)
        self._rms: list[float] = []  # of the open chunk's frames
        self._skew_n = int(MAX_SKEW_S * sample_rate)
        self._jitter_n = int(JITTER_S * sample_rate)
        self.skew_dropped = 0  # samples that arrived after their chunk was already emitted
        self._origin: float | None = None
        self._ends: dict[str, int] = {}  # per channel: next expected sample index
        self._base = 0  # first sample index not yet moved into the open chunk
        self._acc = np.zeros(0, np.float32)  # mixed samples from _base onward
        self._cur = np.zeros(self._max_n, np.float32)  # open chunk (unclipped sum)
        self._cur_n = 0
        self._cur_start = 0
        self._part_n = 0  # samples in the current partial 20 ms frame
        self._quiet_n = 0  # trailing quiet samples (whole frames)
        self._index = 0
        self._level_n = int(LEVEL_FRAME_S * sample_rate)
        # Per channel: summed squares per level frame since the meeting began (10 floats/s).
        self._power = {c: np.zeros(0) for c in GAINS}
        self.last_error: str | None = None  # from on_chunk; it must not desync the buffers

    def feed(self, channel: str, samples: np.ndarray, pts_s: float) -> None:
        samples = np.asarray(samples, np.float32).reshape(-1)
        if not len(samples):
            return
        with self._lock:
            self._feed(channel, samples, pts_s)

    def _feed(self, channel: str, samples: np.ndarray, pts_s: float) -> None:
        if self._origin is None:
            self._origin = pts_s
        start = round((pts_s - self._origin) * self._sr)
        end = self._ends.get(channel, 0)
        if channel in self._ends and abs(start - end) <= self._jitter_n:
            start = end  # snap jitter: no inserted zeros, no trimmed samples
        if start < end:  # overlaps what this channel already delivered
            samples = samples[end - start :]
            start = end
        if start < 0:  # before the meeting clock began
            samples = samples[-start:]
            start = 0
        if not len(samples):
            return
        stop = start + len(samples)
        self._ends[channel] = max(end, stop)
        self._measure(channel, start, samples)
        block = samples * GAINS.get(channel, 1.0)
        # The part already moved into the open chunk (the other channel ran ahead).
        if start < self._base:
            lo = max(start, self._cur_start) if self._cur_n else self._base
            hi = min(stop, self._base)
            # Samples before `lo` belong to chunks already emitted (a channel more than
            # MAX_SKEW_S behind stopped holding output back). They are dropped, not
            # re-cut: silence detection already ran over that stretch. Counted for the UI.
            self.skew_dropped += max(0, min(lo, hi) - start)
            if hi > lo:
                a = lo - self._cur_start
                self._cur[a : a + hi - lo] += block[lo - start : hi - start]
            block = block[self._base - start :] if stop > self._base else block[:0]
            start = self._base
        if len(block):
            need = start - self._base + len(block)
            if len(self._acc) < need:
                self._acc = np.concatenate([self._acc, np.zeros(need - len(self._acc), np.float32)])
            self._acc[start - self._base : need] += block
        ready = min(self._ends.values())
        ready = max(ready, max(self._ends.values()) - self._skew_n)
        self._release(ready)

    def _measure(self, channel: str, start: int, samples: np.ndarray) -> None:
        frames = (start + np.arange(len(samples))) // self._level_n
        power = self._power[channel]
        if len(power) <= frames[-1]:
            power = np.concatenate([power, np.zeros(max(int(frames[-1]) + 1 - len(power), len(power)))])
            self._power[channel] = power
        first = int(frames[0])
        added = np.bincount(frames - first, weights=samples.astype(np.float64) ** 2)
        power[first : first + len(added)] += added

    def _levels(self, start: int, n: int) -> Levels:
        a, b = start // self._level_n, -(-(start + n) // self._level_n)
        out = {}
        for channel, power in self._power.items():
            p = np.zeros(b - a)
            have = power[a:b]
            p[: len(have)] = have
            db = 10 * np.log10(np.maximum(p / self._level_n, 1e-13))
            out[channel] = np.clip(np.round(db), SILENCE_DB, 0).astype(np.int8)
        return out

    def snapshot(self) -> Chunk | None:
        """The open chunk so far, as `on_chunk` would get it if it were cut now."""
        with self._lock:
            if not self._cur_n:
                return None
            return Chunk(index=self._index + 1, offset_s=self._cur_start / self._sr,
                         samples=np.clip(self._cur[: self._cur_n], -1.0, 1.0), sample_rate=self._sr,
                         levels=self._levels(self._cur_start, self._cur_n))

    def flush(self) -> None:
        with self._lock:
            if self._ends:
                self._release(max(self._ends.values()))
            if self._cur_n:
                self._emit()

    def _release(self, upto: int) -> None:
        n = upto - self._base
        if n <= 0:
            return
        if len(self._acc) < n:
            self._acc = np.concatenate([self._acc, np.zeros(n - len(self._acc), np.float32)])
        block, self._acc = self._acc[:n], self._acc[n:]
        p = 0
        while p < n:
            if self._cur_n == 0:
                self._cur_start = self._base + p
            take = min(self._frame_n - self._part_n, n - p, self._max_n - self._cur_n)
            self._cur[self._cur_n : self._cur_n + take] = block[p : p + take]
            self._cur_n += take
            self._part_n += take
            p += take
            if self._part_n == self._frame_n:
                frame = self._cur[self._cur_n - self._frame_n : self._cur_n]
                rms = float(np.sqrt(np.mean(np.square(np.clip(frame, -1, 1)))))
                self._rms.append(rms)
                if len(self._rms) % FLOOR_EVERY == 0:
                    floor = min(float(np.percentile(self._rms, 10)), 10 ** (MAX_FLOOR_DB / 20))
                    self._thr = max(self._min_thr, floor * 10 ** (ABOVE_FLOOR_DB / 20))
                self._quiet_n = self._quiet_n + self._frame_n if rms < self._thr else 0
                self._part_n = 0
            if self._cur_n >= self._max_n or (
                self._cur_n >= self._min_n and self._part_n == 0 and self._quiet_n >= self._silence_n
            ):
                self._base += p  # keep _base in step before emitting
                block = block[p:]
                n -= p
                p = 0
                self._emit()
        self._base += n

    def _emit(self) -> None:
        chunk = self.snapshot()
        self._index += 1
        self._cur_n = 0
        self._part_n = 0
        self._quiet_n = 0
        self._rms.clear()  # the threshold stays: it is the same room
        try:
            self._on_chunk(chunk)
        except Exception as e:
            self.last_error = f"{type(e).__name__}: {e}"
