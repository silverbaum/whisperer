"""Which side of a call each diarized speaker is on, from how loud the two channels were.

The microphone and the computer's audio are mixed before transcription, but their levels
are kept. Someone on the call is always audible in the computer's audio; someone in the
room never is. (The other way round proves nothing: loudspeakers leak into the mic.)
A side is only named when nearly all of the evidence agrees, else it is "unsure".
"""

from __future__ import annotations

from dataclasses import replace

import numpy as np

from ..openrouter import Segment

FRAME_S = 0.1  # one level per channel per frame
SILENCE_DB = -127  # int8 floor
ABOVE_NOISE_DB = 10  # speech is at least this much over the channel's noise floor…
MIN_SPEECH_DB, MAX_FLOOR_DB = -55, -35  # …and over this; a "floor" above -35 is speech
# The call counts as speaking this long before and after its sound: pauses between words,
# and echo that reaches the mic late (reverb, Bluetooth loudspeakers).
BEFORE, AFTER = 2, 4  # frames
# Share of a turn during which the call was audible. In synthetic meetings (Dec 2026) turns from
# the call had 0.78 and up; long turns in the room, with "mm" and "right" from the call, up to 0.55.
MAX_MIC_SHARE, MIN_CALL_SHARE = 0.4, 0.75
AGREE = 0.9  # share of the evidence that must point one way
MIN_SPLIT_S = 3.0  # evidence each way before a speaker is taken for two people

Levels = dict[str, np.ndarray]  # {"mic": dB per frame (int8), "system": …}


def _active(db: np.ndarray) -> np.ndarray:
    db = db.astype(np.float32)
    floor = min(float(np.percentile(db, 10)), MAX_FLOOR_DB)
    return db > max(MIN_SPEECH_DB, floor + ABOVE_NOISE_DB)


def _spread(active: np.ndarray) -> np.ndarray:
    out = active.copy()
    for d in range(1, AFTER + 1):
        out[d:] |= active[:-d]
    for d in range(1, BEFORE + 1):
        out[:-d] |= active[d:]
    return out


def attribute(segments: list[Segment], levels: Levels | None) -> tuple[list[Segment], dict[int, str]]:
    """The segments and {speaker: "mic" | "call" | "unsure"}. A speaker with clear stretches
    on both sides is two people the diarizer took for one: the mic part gets a new number."""
    speakers = list(dict.fromkeys(s.speaker for s in segments))
    if not levels or min(len(levels[c]) for c in ("mic", "system")) <= AFTER:
        return segments, dict.fromkeys(speakers, "unsure")
    mic, call = _active(levels["mic"]), _spread(_active(levels["system"]))
    evidence = {s: {"mic": 0.0, "call": 0.0, "unsure": 0.0} for s in speakers}
    side_of = []
    for seg in segments:
        a = int(seg.start / FRAME_S)
        b = max(a + 1, int(np.ceil(seg.end / FRAME_S)))
        heard = int((mic[a:b] | call[a:b]).sum())
        share = float(call[a:b].sum()) / heard if heard else 0.5
        side = "mic" if share <= MAX_MIC_SHARE else "call" if share >= MIN_CALL_SHARE else "unsure"
        side_of.append(side)
        evidence[seg.speaker][side] += heard * FRAME_S
    sides: dict[int, str] = {}
    split: dict[int, int] = {}
    for s in speakers:
        e = evidence[s]
        for side, other in (("mic", "call"), ("call", "mic")):
            if e[side] > 0 and e[side] >= AGREE * (e[side] + e[other]) and e[side] >= e["unsure"]:
                sides[s] = side
                break
        else:
            sides[s] = "unsure"
            if min(e["mic"], e["call"]) >= MIN_SPLIT_S:
                split[s] = max(speakers) + 1 + len(split)
                sides[s], sides[split[s]] = "call", "mic"
    out = [replace(seg, speaker=split[seg.speaker]) if side == "mic" and seg.speaker in split else seg
           for seg, side in zip(segments, side_of)]
    return out, sides
