"""Read-only queries over the meetings folder, for the MCP server.

Only reads meta.json-derived metadata and the markdown files; never writes,
never touches chunks/, the network or OpenRouter.
"""

from __future__ import annotations

import datetime
import functools
import json
import math
import re
from pathlib import Path

from . import store


class QueryError(ValueError):
    """A tool-level failure with a one-line message."""


def resolve_id(spec: str) -> store.Meeting:
    """Exact meeting id or a unique prefix. Numbers are never positional indices."""
    spec = spec.strip()
    found = store.list_meetings()
    exact = [m for m in found if m.id == spec]
    if exact:
        return exact[0]
    matches = [m for m in found if spec and m.id.startswith(spec)]
    if len(matches) == 1:
        return matches[0]
    if matches:
        ids = ", ".join(m.id for m in matches)
        raise QueryError(f"meeting id {spec!r} is ambiguous: {ids}")
    raise QueryError(f"no meeting with id {spec!r}")


def state(m: store.Meeting) -> str:
    if store.busy(m):
        return "processing" if m.ended else "recording"
    return "done" if m.ended else "incomplete"


def display_name(m: store.Meeting) -> str:
    """The title, else the first line of the summary, else ""."""
    if m.title:
        return m.title
    for line in _summary_content(_read(m.summary_path())).splitlines():
        return re.sub(r"\*\*|__|`", "", line)[:60]
    return ""


def length_s(m: store.Meeting) -> float:
    """Seconds; a crashed recording never saved its length, but its chunks tell."""
    return m.duration_s or max((c.offset_s + c.duration_s for c in m.chunks), default=0.0)


def attention(m: store.Meeting) -> tuple[str, str | None] | None:
    """What is unfinished about a meeting and the `whisperer meetings` action that fixes it."""
    now = state(m)
    if now in ("recording", "processing"):
        return now, None
    if now == "incomplete":
        return "unfinished", "finalize"
    if missing := sum(c.status != "done" for c in m.chunks):
        return f"{missing} part{'s' * (missing != 1)} not transcribed", "finalize"
    if (m.summary_status or "").startswith("failed: no speech"):
        return "no speech", None
    if (m.summary_status or "").startswith("failed"):
        return "no summary", "summarize"
    return None


def _updated(path: Path) -> str | None:
    try:
        mtime = path.stat().st_mtime
    except OSError:
        return None
    return datetime.datetime.fromtimestamp(mtime, datetime.timezone.utc).isoformat()


def _meeting_updated(m: store.Meeting) -> str | None:
    """Newest modification time of transcript.md or summary.md (None if neither exists)."""
    stamps = [_updated(m.transcript_path()), _updated(m.summary_path())]
    return max((s for s in stamps if s), default=None)


def _parse_date(value: str) -> datetime.date:
    try:
        return datetime.date.fromisoformat(value)
    except ValueError:
        raise QueryError(f"bad date {value!r}: use YYYY-MM-DD") from None


def _read(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""


def _started_date(m: store.Meeting) -> datetime.date | None:
    try:
        return datetime.datetime.fromisoformat(m.started).date()
    except ValueError:
        return None


def started_since(m: store.Meeting, cutoff: datetime.datetime) -> bool:
    try:
        return datetime.datetime.fromisoformat(m.started) >= cutoff
    except ValueError:
        return False


def meetings(*, date_from: str | None = None, date_to: str | None = None,
             limit: int = 20) -> list[dict]:
    """Meetings newest first, filtered on the start day; at most `limit` (<= 0: all)."""
    start = _parse_date(date_from) if date_from else None
    end = _parse_date(date_to) if date_to else None
    rows = []
    for m in store.list_meetings():
        if 0 < limit <= len(rows):
            break
        day = _started_date(m)
        if start or end:
            if day is None or (start and day < start) or (end and day > end):
                continue
        rows.append({
            "id": m.id,
            "title": m.title,
            "started": m.started,
            "ended": m.ended,
            "state": state(m),
            "duration_s": m.duration_s,
            "summary_status": m.summary_status,
            "updated": _meeting_updated(m),
        })
    return rows


_TURN = re.compile(r"^\*\*([^*\n]+)\*\* \((\d+):(\d{2})(?::(\d{2}))?\) (.*)$")
_GAP = re.compile(r"^\*\[(.+)\]\*$")
_STAMP = re.compile(r"^(\d+):(\d{2})(?::(\d{2}))?")
_MAX_JSON = 20000


def _seconds(a: str, b: str, c: str | None) -> int:
    """`MM:SS` is (a, b, None); `H:MM:SS` is (a, b, c)."""
    if c is not None:
        return int(a) * 3600 + int(b) * 60 + int(c)
    return int(a) * 60 + int(b)


def _offset(s: int) -> str:
    return f"{s // 60:02d}:{s % 60:02d}"


def _number(name: str, value: object) -> float | None:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise QueryError(f"{name} must be a number of seconds, got {value!r}")
    return value


def _parse_transcript(text: str) -> list[dict]:
    """Turns and gap notes. A non-blank line that is not a header, gap marker or the
    `# ` title continues the previous speaker turn (joined with a space, as `render`
    joins segments); lines before the first turn are ignored."""
    turns: list[dict] = []
    for line in text.splitlines():
        if not line.strip() or line.startswith("# "):
            continue
        t = _TURN.match(line)
        if t:
            s = _seconds(t.group(2), t.group(3), t.group(4))
            turns.append({"offset": _offset(s), "offset_s": s, "speaker": t.group(1), "text": t.group(5)})
            continue
        g = _GAP.match(line)
        if g:
            inner = g.group(1)
            st = _STAMP.match(inner)
            s = _seconds(*st.groups()) if st else 0
            turns.append({"offset": _offset(s), "offset_s": s, "speaker": None, "text": inner})
            continue
        if turns and turns[-1]["speaker"] is not None:
            turns[-1]["text"] = f"{turns[-1]['text']} {line.strip()}".strip()
    return turns


def select(turns: list[dict], *, start_s: float | None = None, end_s: float | None = None,
           speaker: str | None = None, length: float = 0.0) -> list[dict]:
    """The turns in a time range and/or by one speaker. A turn only has a start time, so the one
    being spoken at `start_s` is included (unless the next begins right there)."""
    if start_s is not None:
        later = [t for t in turns if t["offset_s"] >= start_s]
        before = [t for t in turns if t["offset_s"] < start_s]
        if before and before[-1]["speaker"] is not None and (
                later[0]["offset_s"] > start_s if later else start_s < length):
            later.insert(0, before[-1])
        turns = later
    if end_s is not None:
        turns = [t for t in turns if t["offset_s"] <= end_s]
    if speaker is not None:
        want = speaker.casefold()
        turns = [t for t in turns if t["speaker"] is not None and t["speaker"].casefold() == want]
    return turns


def transcript(spec: str, *, start_s: float | None = None, end_s: float | None = None,
               speaker: str | None = None) -> dict:
    """Turns of transcript.md, optionally filtered, capped to ~20 kB of JSON."""
    lo, hi = _number("start_s", start_s), _number("end_s", end_s)
    m = resolve_id(spec)
    try:
        text = m.transcript_path().read_text(encoding="utf-8", errors="replace")
    except OSError:
        raise QueryError(
            f"meeting {m.id} has no transcript (state: {state(m)}, summary_status: {m.summary_status})"
        ) from None
    turns = select(_parse_transcript(text), start_s=lo, end_s=hi, speaker=speaker, length=length_s(m))
    kept: list[dict] = []
    next_start: int | None = None
    for i, t in enumerate(turns):
        kept.append(t)
        if len(json.dumps(kept, ensure_ascii=False)) <= _MAX_JSON:
            continue
        if len(kept) == 1:  # one huge monologue: keep it so paging moves on
            if i + 1 < len(turns):
                next_start = turns[i + 1]["offset_s"]
        else:
            kept.pop()
            next_start = t["offset_s"]
        break
    return {"id": m.id, "title": m.title, "started": m.started, "turns": kept,
            "truncated": next_start is not None, "next_start_s": next_start,
            "total_turns": len(turns)}


_NONE_RECORDED = "None recorded."
_CHECKBOX = re.compile(r"^\[[ xX]\]\s*")


def _sections(text: str) -> dict[str, str]:
    """Split markdown on `## ` headings: {lowercased heading: body up to the next one}."""
    out: dict[str, list[str]] = {}
    current: list[str] | None = None
    for line in text.splitlines():
        if line.startswith("## "):
            current = out.setdefault(line[3:].strip().casefold(), [])
        elif current is not None:
            current.append(line)
    return {k: "\n".join(v).strip() for k, v in out.items()}


def _bullets(body: str) -> list[str]:
    items = []
    for line in body.splitlines():
        if line.startswith(("- ", "* ")):
            item = _CHECKBOX.sub("", line[2:].strip())
            if item and item != _NONE_RECORDED:
                items.append(item)
    return items


def notes(spec: str) -> dict:
    """Title, summary and action items from summary.md (None/[] when there is no usable summary)."""
    m = resolve_id(spec)
    base = {
        "id": m.id,
        "title": m.title,
        "started": m.started,
        "state": state(m),
        "summary_status": m.summary_status,
        "updated": _meeting_updated(m),
        "summary": None,
        "action_items": [],
        "transcript_available": _readable(m.transcript_path()),
    }
    if m.summary_status != "ok":
        return base
    try:
        text = m.summary_path().read_text(encoding="utf-8", errors="replace")
    except OSError:
        return base
    sections = _sections(text)
    base["summary"] = sections.get("summary", "")
    base["action_items"] = _bullets(sections.get("action items", ""))
    return base


def _readable(path: Path) -> bool:
    try:
        with path.open("rb"):
            return True
    except OSError:
        return False


def _tokens(text: str) -> list[str]:
    return re.findall(r"\w+", text.casefold())


def _edit_distance_le1(a: str, b: str) -> bool:
    if len(a) == len(b):
        return sum(x != y for x, y in zip(a, b)) <= 1
    if abs(len(a) - len(b)) != 1:
        return False
    short, long_ = (a, b) if len(a) < len(b) else (b, a)
    # Deleting one char of the longer must give the shorter: the first mismatch
    # is the only candidate, but trying positions up to it keeps this obvious.
    for i in range(len(long_)):
        if long_[:i] + long_[i + 1:] == short:
            return True
    return False


@functools.lru_cache(maxsize=65536)
def _skeleton(word: str) -> str:
    """The word without what Finnish consonant gradation changes: hinta/hinnan -> hina/hinan,
    kauppa/kaupan -> kaupa/kaupan, katu/kadun -> katu/katun."""
    word = re.sub(r"(.)\1", r"\1", word)
    word = re.sub(r"(?<=[nlrm])[tkpg](?=[aeiouyäö])", "", word)
    return word.replace("d", "t")


def _inflected(a: str, b: str) -> bool:
    """Whether two words look like forms of one: a long common beginning, and only an ending's
    worth of difference (budjetti/budjetin, sopimus/sopimuksen, price/pricing). Without a
    dictionary, so related words match too; such hits count half."""
    if min(len(a), len(b)) < 4:
        return False
    a, b = sorted((_skeleton(a), _skeleton(b)), key=len)
    same = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), len(a))
    return same >= max(4, 0.7 * len(a)) and len(a) - same <= 2 and len(b) - same <= 6


def _match(q: str, d: str) -> float:
    """1 for the word itself, a longer word starting with it or a one-letter typo, 0.5 for
    another form of it, else 0."""
    if q == d or (len(q) >= 4 and d.startswith(q)) or (len(q) >= 5 and _edit_distance_le1(q, d)):
        return 1.0
    return 0.5 if _inflected(q, d) else 0.0


def _any_match(qs: list[str], d: str) -> bool:
    return any(_match(q, d) for q in qs)


def _content_turns(text: str) -> list[dict]:
    """Speaker turns only: no title, headers or gap notes."""
    return [t for t in _parse_transcript(text) if t["speaker"] is not None]


def _summary_content(text: str) -> str:
    """summary.md without `#` headings, bullet or checkbox markers."""
    out = []
    for line in text.splitlines():
        if line.lstrip().startswith("#"):
            continue
        line = line.strip()
        if line.startswith(("- ", "* ")):
            line = _CHECKBOX.sub("", line[2:].strip())
        if line:
            out.append(line)
    return "\n".join(out)


_WINDOW = 100


def _window(text: str, qs: list[str]) -> str | None:
    """Up to ±_WINDOW characters around the first matching word, cut at word boundaries."""
    text = " ".join(text.split())
    for m in re.finditer(r"\w+", text):
        if not _any_match(qs, m.group(0).casefold()):
            continue
        lo, hi = max(0, m.start() - _WINDOW), min(len(text), m.end() + _WINDOW)
        if lo > 0 and text[lo - 1] != " ":
            space = text.find(" ", lo, m.start())
            lo = space + 1 if space != -1 else m.start()
        if hi < len(text) and text[hi] != " ":
            space = text.rfind(" ", m.end(), hi)
            hi = space if space != -1 else m.end()
        return text[lo:hi].strip()
    return None


def _transcript_snippets(turns: list[dict], qs: list[str], limit: int) -> list[dict]:
    snippets: list[dict] = []
    for t in turns:
        w = _window(t["text"], qs)
        if w is not None:
            snippets.append({"source": "transcript", "offset": t["offset"], "text": w})
            if len(snippets) >= limit:
                break
    return snippets


def _summary_snippet(text: str, qs: list[str]) -> dict | None:
    for m in re.finditer(r"\w+", text):
        if _any_match(qs, m.group(0).casefold()):
            pos = m.start()
            chunk = text[:160] if pos < 80 else text[pos - 80:pos + 80]
            return {"source": "summary", "offset": None, "text": " ".join(chunk.split())}
    return None


def search(query: str, *, limit: int = 10, date_from: str | None = None,
           date_to: str | None = None, since: datetime.datetime | None = None) -> list[dict]:
    """Ranked fuzzy search over transcript.md and summary.md; every query token must match.
    `since` limits it to the minute, where `date_from` takes whole days."""
    qs = list(dict.fromkeys(_tokens(query)))
    if not qs:
        raise QueryError("empty query")
    start = _parse_date(date_from) if date_from else None
    end = _parse_date(date_to) if date_to else None
    hits = []
    for m in store.list_meetings():
        day = _started_date(m)
        if start or end:
            if day is None or (start and day < start) or (end and day > end):
                continue
        if since and not started_since(m, since):
            continue
        turns = _content_turns(_read(m.transcript_path()))
        summary_text = _summary_content(_read(m.summary_path()))
        # (token, weight): summary and title words count double.
        doc = ([(tok, 1) for t in turns for tok in _tokens(t["text"])]
               + [(tok, 2) for tok in _tokens(summary_text) + _tokens(m.title or "")])
        if not all(any(_match(q, d) for d, _ in doc) for q in qs):
            continue
        weighted = sum(w * max(_match(q, d) for q in qs) for d, w in doc)
        score = round(weighted / max(1.0, math.log10(max(10, len(doc)))), 2)
        snippets = _transcript_snippets(turns, qs, 3)
        if len(snippets) < 3:
            s = _summary_snippet(summary_text, qs)
            if s:
                snippets.append(s)
        if not snippets and m.title:
            snippets.append({"source": "title", "offset": None, "text": m.title})
        hits.append({"id": m.id, "title": m.title, "started": m.started,
                     "score": score, "snippets": snippets})
    hits.sort(key=lambda h: h["started"], reverse=True)
    hits.sort(key=lambda h: h["score"], reverse=True)
    return hits[:max(limit, 0)]
