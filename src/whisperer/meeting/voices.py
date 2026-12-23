"""Recognise the same person across chunks by voice.

Every chunk is diarized on its own, so its speaker numbers mean nothing elsewhere. For a
"roll call", short clips of every (chunk, local speaker) are put into one recording and that
is diarized: clips that get the same number are the same voice. Its cost hardly depends on the
length of the meeting, and it works where the words give nothing away.

One roll call sometimes takes two similar voices for one, so there are several, in different
orders, and what the chunks themselves say has the last word: two people the diarizer told
apart within a chunk are never merged.
"""

from __future__ import annotations

import random
from collections import Counter, defaultdict
from collections.abc import Callable

import numpy as np

from .. import audio, openrouter
from ..openrouter import Segment

Pair = tuple[int, int]  # (chunk, local speaker)

RATE = 16000
ROLL_CALLS = 3
CLIP_S, PER_SPEAKER_S = 4.0, 8.0  # the longest clip, and the most of one local speaker
MAX_TOTAL_S = 600.0  # with very many local speakers, everyone gets less
MIN_CLIP_S = 0.25
GAP_S = 0.6
SAME = 0.35  # clips heard as one voice at least this often are one person
APART_S = 5.0  # someone who spoke less may be a stray piece of another speaker of the chunk


def _clips(chunks: dict[int, list[Segment]], load: Callable[[int], np.ndarray | None]) -> list[tuple[Pair, np.ndarray]]:
    """The middle of each speaker's longest turns, away from where others may talk over them."""
    turns: dict[Pair, list[Segment]] = defaultdict(list)
    for c, segs in chunks.items():
        for s in segs:
            turns[(c, s.speaker)].append(s)
    each = min(PER_SPEAKER_S, MAX_TOTAL_S / max(1, len(turns)))
    clips = []
    for c in chunks:
        samples = load(c)
        if samples is None:
            continue
        for pair in (p for p in turns if p[0] == c):
            left = each
            for s in sorted(turns[pair], key=lambda s: s.start - s.end):
                length = min(s.end - s.start, CLIP_S, left)
                if length < MIN_CLIP_S and left < each:
                    break
                middle = (s.start + s.end) / 2
                clip = samples[int(max(0.0, middle - length / 2) * RATE): int((middle + length / 2) * RATE)]
                if len(clip):
                    clips.append((pair, clip))
                    left -= length
    return clips


def _roll_call(clips: list[tuple[Pair, np.ndarray]], transcribe, request: dict) -> tuple[dict[Pair, dict[int, float]], float]:
    """({pair: {voice: share of its clips}}, cost)."""
    gap = np.zeros(int(GAP_S * RATE), np.float32)
    recording = np.concatenate([part for _, clip in clips for part in (clip, gap)])
    result = transcribe(audio.encode(recording, RATE, "flac"), **request)
    heard: dict[Pair, Counter] = defaultdict(Counter)
    at = 0.0
    for pair, clip in clips:
        end = at + len(clip) / RATE
        for s in result.segments:
            if (shared := min(end, s.end) - max(at, s.start)) > 0:
                heard[pair][s.speaker] += shared
        at = end + GAP_S
    shares = {p: {v: x / votes.total() for v, x in votes.items()} for p, votes in heard.items()}
    return shares, openrouter.usage_cost(result.usage or {}) or 0.0


def _cluster(pairs: list[Pair], talk: dict[Pair, float], sides: dict[Pair, str],
             calls: list[dict[Pair, dict[int, float]]]) -> list[list[Pair]]:
    """Merge the most alike groups first (average linkage) until none are alike enough."""
    n = len(pairs)
    alike, weight = np.zeros((n, n)), np.zeros((n, n))
    for call in calls:
        voices = sorted({v for shares in call.values() for v in shares})
        shares = np.array([[call.get(p, {}).get(v, 0.0) for v in voices] for p in pairs]).reshape(n, len(voices))
        heard = shares.any(axis=1)
        alike += shares @ shares.T
        weight += np.outer(heard, heard)
    alike = np.divide(alike, weight, out=np.zeros_like(alike), where=weight > 0)
    spoke = np.minimum([talk[p] for p in pairs], PER_SPEAKER_S)
    weight = np.where(weight > 0, np.minimum.outer(spoke, spoke), 0.0)
    total = alike * weight
    apart = np.array([[p != q and ({sides.get(p), sides.get(q)} == {"mic", "call"}
                                   or (p[0] == q[0] and min(talk[p], talk[q]) >= APART_S))
                       for q in pairs] for p in pairs])
    groups = {i: [p] for i, p in enumerate(pairs)}
    while len(groups) > 1:
        ids = list(groups)
        t, w = total[np.ix_(ids, ids)], weight[np.ix_(ids, ids)]
        score = np.divide(t, w, out=np.zeros_like(t), where=(w > 0) & ~apart[np.ix_(ids, ids)])
        np.fill_diagonal(score, 0.0)
        a, b = np.unravel_index(int(np.argmax(score)), score.shape)
        if score[a, b] < SAME:
            break
        i, j = ids[a], ids[b]
        groups[i] += groups.pop(j)
        for m in (total, weight):
            m[i] += m[j]
            m[:, i] += m[:, j]
        apart[i] |= apart[j]
        apart[:, i] |= apart[:, j]
    # Too short to be heard in any roll call: the one person not yet in that chunk, if there is one.
    for i in [i for i, g in groups.items() if len(g) == 1 and not any(g[0] in call for call in calls)]:
        pair = groups[i][0]
        left = [k for k, g in groups.items() if k != i and all(p[0] != pair[0] for p in g) and not apart[i, k]
                and any(p in call for p in g for call in calls)]
        if len(left) == 1:
            groups[left[0]] += groups.pop(i)
    return list(groups.values())


def match(chunks: dict[int, list[Segment]], load: Callable[[int], np.ndarray | None], *,
          sides: dict[Pair, str] | None = None, transcribe=None, **request) -> tuple[dict[Pair, str], float]:
    """({(chunk, local speaker): a name for the voice}, cost). `load` gives a chunk's samples,
    `sides` is from channels.py, `request` goes to `openrouter.transcribe_diarized`. Raises
    TranscriptionError if no roll call succeeded."""
    transcribe = transcribe or openrouter.transcribe_diarized
    talk: dict[Pair, float] = defaultdict(float)
    for c in sorted(chunks):
        for s in chunks[c]:
            talk[(c, s.speaker)] += s.end - s.start
    pairs = list(talk)
    if len({c for c, _ in pairs}) < 2:  # numbered together already
        return {p: f"V{i}" for i, p in enumerate(pairs)}, 0.0
    clips = _clips(chunks, load)
    if not clips:
        raise openrouter.TranscriptionError("the meeting's audio is missing")
    calls, cost = [], 0.0
    error: Exception | None = None
    for i in range(ROLL_CALLS):
        order = clips[:]
        random.Random(i).shuffle(order)  # a voice must not be recognised by its neighbours
        try:
            call, paid = _roll_call(order, transcribe, request)
        except openrouter.TranscriptionError as e:
            error = e
            continue
        calls.append(call)
        cost += paid
    if not calls:
        raise error or openrouter.TranscriptionError("no roll call succeeded")
    return {p: f"V{i}" for i, group in enumerate(_cluster(pairs, talk, sides or {}, calls)) for p in group}, cost
