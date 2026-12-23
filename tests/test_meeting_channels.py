import numpy as np

from whisperer.meeting import channels
from whisperer.openrouter import Segment

SPEECH, LEAK, ROOM, SILENT = -22, -34, -60, -127


def _levels(mic, system):
    """10 values per second, from (seconds, dB) runs."""
    row = lambda runs: np.concatenate([np.full(int(s * 10), db, np.int8) for s, db in runs])  # noqa: E731
    return {"mic": row(mic), "system": row(system)}


# 0-10 s: someone in the room; 10-20 s: someone on the call, leaking into the mic; 20-25 s: silence
TWO = _levels([(10, SPEECH), (10, LEAK), (5, ROOM)], [(10, SILENT), (10, SPEECH), (5, SILENT)])


def test_sides_from_levels():
    segs = [Segment(0.5, 9.5, 0, "a"), Segment(10.5, 19.5, 1, "b")]
    assert channels.attribute(segs, TWO) == (segs, {0: "mic", 1: "call"})


def test_talking_over_each_other_is_unsure():
    both = _levels([(5, SPEECH), (10, SPEECH), (10, ROOM)], [(8, SILENT), (4, SPEECH), (13, SILENT)])
    _, sides = channels.attribute([Segment(5, 15, 0, "a")], both)
    assert sides == {0: "unsure"}


def test_speaker_the_diarizer_mixed_is_split_by_channel():
    segs = [Segment(0.5, 9.5, 0, "mine"), Segment(10.5, 19.5, 0, "theirs")]
    out, sides = channels.attribute(segs, TWO)
    assert [(s.speaker, s.text) for s in out] == [(1, "mine"), (0, "theirs")]
    assert sides == {0: "call", 1: "mic"}


def test_brief_crosstalk_does_not_split_a_speaker():
    lv = _levels([(30, SPEECH), (5, ROOM)], [(28, SILENT), (1, SPEECH), (6, SILENT)])
    segs = [Segment(0, 27, 0, "long"), Segment(28, 29, 0, "yes")]
    assert channels.attribute(segs, lv) == (segs, {0: "mic"})


def test_constant_line_noise_is_not_speech():
    lv = _levels([(10, SPEECH), (10, LEAK), (5, ROOM)], [(10, -42), (10, SPEECH), (5, -42)])
    _, sides = channels.attribute([Segment(0.5, 9.5, 0, "a"), Segment(10.5, 19.5, 1, "b")], lv)
    assert sides == {0: "mic", 1: "call"}


def test_without_levels_everyone_is_unsure():
    segs = [Segment(0, 1, 0, "a"), Segment(1, 2, 3, "b")]
    assert channels.attribute(segs, None) == (segs, {0: "unsure", 3: "unsure"})


def test_long_turn_with_backchannels_is_still_on_the_mic():
    # 20 s of talk with "mm" and "right" from the call over it, 5.8 s of it once spread
    lv = _levels([(20, SPEECH), (5, ROOM)], [(5, SILENT), (2, SPEECH), (6, SILENT), (2, SPEECH), (10, SILENT)])
    assert channels.attribute([Segment(0, 20, 0, "a")], lv)[1] == {0: "mic"}
