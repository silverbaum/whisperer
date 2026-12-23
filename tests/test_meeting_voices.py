"""The roll call. The fake diarizer recognises "voices" by the constant level each one has."""

import io

import numpy as np
import pytest
import soundfile as sf

from whisperer import openrouter
from whisperer.meeting import voices
from whisperer.openrouter import Segment

A, B, C = 0.1, 0.2, 0.3


def _meeting(*chunks):
    """Each chunk: [(local speaker, voice, seconds), …] in turn -> (segments by chunk, loader)."""
    segs, sound = {}, {}
    for c, turns in enumerate(chunks, 1):
        at, parts, segs[c] = 0.0, [], []
        for speaker, voice, seconds in turns:
            segs[c].append(Segment(at, at + seconds, speaker, "text"))
            parts.append(np.full(int(seconds * 16000), voice, np.float32))
            at += seconds
        sound[c] = np.concatenate(parts)
    return segs, sound.get


def _diarizer(name=lambda level, call: round(level * 10), requests=None):
    calls = []

    def transcribe(flac, **kw):
        calls.append(kw)
        if requests is not None:
            requests.append(kw)
        x, rate = sf.read(io.BytesIO(flac), dtype="float32")
        out, edges = [], np.flatnonzero(np.diff(np.concatenate([[0], np.abs(x) > 0.05, [0]]).astype(int)))
        for a, b in edges.reshape(-1, 2):
            speaker = name(float(x[a:b].mean()), len(calls))
            if speaker is not None:
                out.append(Segment(a / rate, b / rate, speaker, "text"))
        return openrouter.DiarizedResult(out, {"cost": 0.001}, False)
    return transcribe


def _groups(found):
    by = {}
    for pair, voice in found.items():
        by.setdefault(voice, set()).add(pair)
    return sorted(map(sorted, by.values()))


def test_same_voice_in_every_chunk_whatever_its_number():
    segs, load = _meeting([(0, A, 9), (1, B, 9)], [(0, B, 9), (1, A, 9)], [(0, A, 6), (1, C, 6)])
    requests = []
    found, cost = voices.match(segs, load, transcribe=_diarizer(requests=requests), model="m", data_policy="zdr")
    assert _groups(found) == [[(1, 0), (2, 1), (3, 0)], [(1, 1), (2, 0)], [(3, 1)]]
    assert cost == pytest.approx(0.001 * len(requests)) and requests[0] == {"model": "m", "data_policy": "zdr"}


def test_two_people_of_one_chunk_are_never_merged():
    segs, load = _meeting([(0, A, 9), (1, B, 9)], [(0, A, 9), (1, B, 9)])
    # Two of the three roll calls can't tell A and B apart.
    confused = _diarizer(lambda level, call: 1 if call < 3 else round(level * 10))
    assert _groups(voices.match(segs, load, transcribe=confused)[0]) == [[(1, 0), (2, 0)], [(1, 1), (2, 1)]]


def test_mic_and_call_voices_are_never_merged():
    segs, load = _meeting([(0, A, 9)], [(0, A, 9)])
    sides = {(1, 0): "mic", (2, 0): "call"}
    assert len(_groups(voices.match(segs, load, sides=sides, transcribe=_diarizer())[0])) == 2


def test_a_brief_word_can_join_someone_already_in_the_chunk():
    segs, load = _meeting([(0, A, 9), (1, B, 9)], [(0, B, 9), (1, A, 1), (2, B, 1)])  # 2: split off by mistake
    assert _groups(voices.match(segs, load, transcribe=_diarizer())[0]) == [[(1, 0), (2, 1)], [(1, 1), (2, 0), (2, 2)]]


def test_an_unheard_voice_is_the_one_person_left():
    segs, load = _meeting([(0, A, 9), (1, B, 9)], [(0, B, 9), (1, A, 0.3)])
    deaf = _diarizer()

    def transcribe(flac, **kw):
        r = deaf(flac, **kw)
        r.segments[:] = [s for s in r.segments if s.end - s.start > 0.5]
        return r

    assert _groups(voices.match(segs, load, transcribe=transcribe)[0]) == [[(1, 0), (2, 1)], [(1, 1), (2, 0)]]


def test_one_chunk_needs_no_roll_call():
    segs, load = _meeting([(0, A, 9), (1, B, 9)])
    found, cost = voices.match(segs, load, transcribe=None)
    assert len(_groups(found)) == 2 and cost == 0.0


def test_a_failed_request_is_survived_until_none_is_left():
    segs, load = _meeting([(0, A, 9), (1, B, 9)], [(0, B, 9), (1, A, 9)])
    good, calls = _diarizer(), []

    def flaky(flac, **kw):
        calls.append(1)
        if len(calls) < voices.ROLL_CALLS:
            raise openrouter.TranscriptionError("HTTP 500")
        return good(flac, **kw)

    assert _groups(voices.match(segs, load, transcribe=flaky)[0]) == [[(1, 0), (2, 1)], [(1, 1), (2, 0)]]

    def dead(flac, **kw):
        raise openrouter.TranscriptionError("HTTP 500")

    with pytest.raises(openrouter.TranscriptionError):
        voices.match(segs, load, transcribe=dead)


def test_roll_call_stays_short_in_a_long_meeting():
    segs, load = _meeting(*[[(0, A, 9), (1, B, 9), (2, C, 9)] for _ in range(60)])
    seconds = []

    def transcribe(flac, **kw):
        x, rate = sf.read(io.BytesIO(flac))
        seconds.append(len(x) / rate)
        return _diarizer()(flac, **kw)

    found, _ = voices.match(segs, load, transcribe=transcribe)
    assert len(_groups(found)) == 3 and max(seconds) < 900
