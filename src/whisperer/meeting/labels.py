"""Who is who in a recorded meeting: the names and "You" shown instead of "Speaker N", and
what helps to tell the speakers apart. No capture or network code, so the dashboard can use it."""

from __future__ import annotations

import re
from dataclasses import dataclass, field

from .. import config
from ..openrouter import Segment
from . import speakers
from .store import Meeting, save_meta

HEADER = re.compile(r"^\*\*[^*\n]+\*\* \(\d[\d:]*\)", re.M)
MAX_NAME = 40


@dataclass
class Voice:
    label: str  # "Speaker N"
    seconds: float = 0.0
    sides: set[str] = field(default_factory=set)  # mic / call / unsure
    samples: list[tuple[float, str]] = field(default_factory=list)  # (offset in the meeting, text)


def segments(meeting: Meeting) -> dict[int, list[Segment]]:
    return {c.index: [Segment(d["start"], d["end"], d["speaker"], d["text"]) for d in c.segments]
            for c in meeting.chunks if c.status == "done"}


def sides(meeting: Meeting) -> dict[tuple[int, int], str]:
    return {(c.index, int(s)): side for c in meeting.chunks for s, side in c.sides.items()}


def mapping(meeting: Meeting) -> dict[tuple[int, int], str]:
    return {(c, seg.speaker): meeting.speakers.get(f"c{c}:{seg.speaker}", f"Speaker c{c}-{seg.speaker}")
            for c, segs in segments(meeting).items() for seg in segs}


def render(meeting: Meeting) -> str:
    """transcript.md (uncleaned) from the chunks in meta and the stored speaker map."""
    offsets = {c.index: c.offset_s for c in meeting.chunks}
    gaps = [(c.offset_s, c.duration_s, c.index) for c in meeting.chunks if c.status != "done"]
    return speakers.render(segments(meeting), mapping(meeting), offsets, gaps, meeting.you, meeting.names)


def shown(meeting: Meeting, label: str) -> str:
    return speakers.shown(label, meeting.you, meeting.names)


def _order(label: str) -> list[int]:
    return [int(x) for x in re.findall(r"\d+", label)]


def voices(meeting: Meeting, samples: int = 3) -> list[Voice]:
    """Every speaker with the longest things they said, in the order they were said."""
    found: dict[str, Voice] = {}
    offsets = {c.index: c.offset_s for c in meeting.chunks}
    side = sides(meeting)
    for c, segs in segments(meeting).items():
        for seg in segs:
            who = meeting.speakers.get(f"c{c}:{seg.speaker}")
            if not who:
                continue
            v = found.setdefault(who, Voice(who))
            v.seconds += seg.end - seg.start
            v.sides.add(side.get((c, seg.speaker), "unsure"))
            v.samples.append((offsets[c] + seg.start, " ".join(seg.text.split())))
    for v in found.values():
        v.samples = sorted(sorted(v.samples, key=lambda s: -len(s[1]))[:samples])
    return sorted(found.values(), key=lambda v: _order(v.label))


def guess_you(meeting: Meeting) -> tuple[str | None, bool]:
    """(label, sure). Unlike `speakers.find_you`, which labels without asking, this may name the
    one who spoke most into the microphone: somebody is about to check it."""
    if who := speakers.find_you(segments(meeting), mapping(meeting), sides(meeting)):
        return who, True
    side, who_is = sides(meeting), mapping(meeting)
    spoke: dict[str, float] = {}
    for c, segs in segments(meeting).items():
        for seg in segs:
            if side.get((c, seg.speaker)) == "mic":
                who = who_is[(c, seg.speaker)]
                spoke[who] = spoke.get(who, 0.0) + seg.end - seg.start
    return (max(spoke, key=spoke.get), False) if spoke else (None, False)


def clean_name(name: str) -> str:
    """A name that can stand in a transcript's `**name** (00:00)` line."""
    return " ".join(name.replace("*", " ").split())[:MAX_NAME].strip()


def assign(meeting: Meeting, *, you: list[str] | None, names: dict[str, str]) -> bool:
    """Store who is who and put it in transcript.md, whose cleaned text stays. False if that was
    edited by hand, so its speaker lines no longer match and were left alone. The caller holds
    the meeting's lock."""
    meeting.you = you
    meeting.names = {k: n for k, v in names.items() if (n := clean_name(v)) and n != k}
    headers = HEADER.findall(render(meeting))
    text = meeting.transcript_path().read_text(encoding="utf-8")
    matches = len(HEADER.findall(text)) == len(headers)
    if matches:
        it = iter(headers)
        config._write_atomic(meeting.transcript_path(), HEADER.sub(lambda _: next(it), text))
    save_meta(meeting)
    return matches


def carry_over(meeting: Meeting, before: dict[str, str]) -> None:
    """After the speakers were numbered again: the user's names and "You" follow the
    (chunk, speaker) pairs they were given to."""
    after = meeting.speakers
    if meeting.you is not None:
        meeting.you = sorted({after[pair] for pair, who in before.items() if who in meeting.you and pair in after})
    names: dict[str, str] = {}
    for pair, who in before.items():
        if who in meeting.names and pair in after:
            names.setdefault(after[pair], meeting.names[who])
    meeting.names = names
