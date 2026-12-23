import datetime
import math

import pytest

from whisperer.meeting import query, store

D1 = datetime.datetime(2026, 12, 21, 10, 0, 0)
D2 = datetime.datetime(2026, 12, 22, 9, 0, 0)


def _meeting(started, title=None, *, summary=None, transcript=None, ended=True):
    m = store.create(started, title=title, model="m", summary_model="s")
    if ended:
        m.ended = (started + datetime.timedelta(minutes=5)).isoformat()
        store.save_meta(m)
    if summary is not None:
        m.summary_path().write_text(summary)
    if transcript is not None:
        m.transcript_path().write_text(transcript)
    return m


def test_meetings_newest_first_with_fields():
    a = _meeting(D1, "One", summary="## Summary\nx\n")
    b = _meeting(D2, "Two")
    rows = query.meetings()
    assert [r["id"] for r in rows] == [b.id, a.id]
    assert set(rows[0]) == {"id", "title", "started", "ended", "state", "duration_s",
                            "summary_status", "updated"}
    assert rows[0]["state"] == "done" and rows[0]["updated"] is None
    assert rows[1]["updated"] is not None


def _iso(ts):
    return datetime.datetime.fromtimestamp(ts, datetime.timezone.utc).isoformat()


def test_updated_is_newest_of_transcript_and_summary():
    import os
    m = _meeting(D1, "One", transcript="**Speaker 1** (00:01) hi\n")
    os.utime(m.transcript_path(), (1000, 1000))
    assert query.meetings()[0]["updated"] == _iso(1000)
    m.summary_path().write_text("## Summary\nx\n")
    os.utime(m.summary_path(), (2000, 2000))
    assert query.meetings()[0]["updated"] == _iso(2000)
    assert query.notes(m.id)["updated"] == _iso(2000)
    os.utime(m.transcript_path(), (3000, 3000))
    assert query.meetings()[0]["updated"] == _iso(3000)
    empty = _meeting(D2, "Empty")
    assert query.meetings()[0]["id"] == empty.id and query.meetings()[0]["updated"] is None


def test_meetings_date_filters_and_limit():
    _meeting(D1, "Parking", transcript="**Speaker 1** (00:01) etsitään ilmainen parkkipaikka\n")
    _meeting(D2, "Lunch", summary="## Summary\nKananmunia.\n")
    assert [r["title"] for r in query.meetings(date_from="2026-12-22")] == ["Lunch"]
    assert [r["title"] for r in query.meetings(date_to="2026-12-21")] == ["Parking"]
    assert [r["title"] for r in query.meetings(limit=1)] == ["Lunch"]
    assert len(query.meetings(limit=0)) == 2 and len(query.meetings(limit=-1)) == 2
    with pytest.raises(TypeError):
        query.meetings(words="x")
    with pytest.raises(query.QueryError):
        query.meetings(date_from="21.12.2026")


def test_states():
    rec = _meeting(D2, "Live", ended=False)
    crashed = _meeting(D1, "Crash", ended=False)
    busy = _meeting(datetime.datetime(2026, 12, 20, 9), "Summing up")
    done = _meeting(datetime.datetime(2026, 12, 20, 8), "Done")
    held = [store.acquire(rec), store.acquire(busy)]
    states = {r["id"]: r["state"] for r in query.meetings()}
    assert states == {rec.id: "recording", crashed.id: "incomplete", busy.id: "processing", done.id: "done"}
    for f in held:
        f.close()
    assert [r["state"] for r in query.meetings()] == ["incomplete", "incomplete", "done", "done"]


def test_resolve_id_exact_prefix_numeric_not_index():
    a = _meeting(D1, "One")
    b = _meeting(D2, "Two")
    assert query.resolve_id(a.id).id == a.id
    assert query.resolve_id(a.id[:8]).id == a.id  # unique prefix (dates differ)
    with pytest.raises(query.QueryError):
        query.resolve_id("1")  # numeric is not a positional index
    with pytest.raises(query.QueryError):
        query.resolve_id("nope")
    with pytest.raises(query.QueryError, match="ambiguous"):
        query.resolve_id("2026")


def test_empty_and_corrupt_folders():
    (store.meetings_dir() / "20260101-000000").mkdir(parents=True)
    (store.meetings_dir() / "junk.txt").write_text("x")
    assert query.meetings() == []


TRANSCRIPT = (
    "# Meeting transcript\n\n"
    "**Speaker 1** (00:07) Montako kananmunaa?\n"
    "**Speaker 12** (00:09) Kaksi (00:09) on luku.\n"
    "*[01:00–01:30 not transcribed — run `whisperer meetings finalize 1`]*\n"
    "**Speaker 2** (1:02:03) Myöhäinen kommentti.\n"
)


def test_transcript_parses_turns_gaps_and_hours():
    m = _meeting(D1, "T", transcript=TRANSCRIPT)
    out = query.transcript(m.id)
    assert out["total_turns"] == 4 and out["truncated"] is False and out["next_start_s"] is None
    t = out["turns"]
    assert t[0] == {"offset": "00:07", "offset_s": 7, "speaker": "Speaker 1", "text": "Montako kananmunaa?"}
    assert t[1]["speaker"] == "Speaker 12" and t[1]["text"] == "Kaksi (00:09) on luku."
    assert t[2]["speaker"] is None and t[2]["offset_s"] == 60 and "not transcribed" in t[2]["text"]
    assert t[3] == {"offset": "62:03", "offset_s": 3723, "speaker": "Speaker 2", "text": "Myöhäinen kommentti."}


def test_transcript_filters_time_and_speaker():
    m = _meeting(D1, "T", transcript=TRANSCRIPT)
    assert [x["offset_s"] for x in query.transcript(m.id, start_s=9, end_s=60)["turns"]] == [9, 60]
    sp = query.transcript(m.id, speaker="speaker 12")["turns"]
    assert [x["speaker"] for x in sp] == ["Speaker 12"]
    with pytest.raises(query.QueryError):
        query.transcript(m.id, start_s="soon")


def test_transcript_truncates_and_resumes():
    lines = "".join(f"**Speaker 1** ({i // 60:02d}:{i % 60:02d}) {'x' * 90}\n" for i in range(400))
    m = _meeting(D1, "Long", transcript=lines)
    first = query.transcript(m.id)
    assert first["truncated"] is True and first["total_turns"] == 400
    assert 0 < len(first["turns"]) < 400
    assert first["next_start_s"] == first["turns"][-1]["offset_s"] + 1
    # 400 turns span several pages: follow next_start_s until the end.
    seen, page = len(first["turns"]), first
    while page["truncated"]:
        page = query.transcript(m.id, start_s=page["next_start_s"])
        assert page["turns"]
        seen += len(page["turns"])
    assert seen == 400


def test_transcript_missing_is_error():
    m = _meeting(D1, "No transcript")
    with pytest.raises(query.QueryError, match="no transcript"):
        query.transcript(m.id)


SUMMARY = (
    "## Summary\nFirst line.\nSecond line.\n\n"
    "## Action items\n- [ ] Book the parking — Speaker 1 (00:12)\n- [x] Email the team\n"
)


def test_notes_sections_and_bullets():
    m = _meeting(D1, "T", summary=SUMMARY)
    m.summary_status = "ok"
    store.save_meta(m)
    out = query.notes(m.id)
    assert out["summary"] == "First line.\nSecond line."
    assert out["action_items"] == ["Book the parking — Speaker 1 (00:12)", "Email the team"]
    assert out["updated"] is not None and out["state"] == "done"


def test_notes_none_recorded_and_not_ok():
    m = _meeting(D1, "T", summary="## Summary\nHi.\n\n## Action items\n- None recorded.\n")
    m.summary_status = "ok"
    store.save_meta(m)
    assert query.notes(m.id)["action_items"] == []
    m.summary_status = "failed: timeout"
    store.save_meta(m)
    out = query.notes(m.id)
    assert out["summary"] is None and out["action_items"] == []
    assert out["summary_status"] == "failed: timeout"


def test_notes_missing_file_and_unknown_id():
    m = _meeting(D1, "T")
    out = query.notes(m.id)
    assert out["summary"] is None and out["updated"] is None
    assert out["transcript_available"] is False
    with pytest.raises(query.QueryError):
        query.notes("nope")


def test_notes_failed_summary_but_transcript_available():
    m = _meeting(D1, "T", transcript="**Speaker 1** (00:01) Hei.\n")
    m.summary_status = "failed: timeout"
    store.save_meta(m)
    out = query.notes(m.id)
    assert out["summary"] is None and out["transcript_available"] is True


def test_search_density_ranking():
    filler = " ".join(f"sana{i}" for i in range(500))
    long_ = _meeting(D2, "Long", transcript=(
        f"**Speaker 1** (00:10) {filler} parkkipaikka {filler} parkkipaikka.\n"))
    short = _meeting(D1, "Short", summary="## Summary\nParkkipaikka.\n")
    # Same hit weight (2 transcript hits vs 1 summary hit counted double), but the
    # short meeting is ~1000 tokens shorter: density ranks it first despite being older.
    hits = query.search("parkkipaikka")
    assert [h["id"] for h in hits] == [short.id, long_.id]
    assert hits[0]["score"] == 2.0  # 2 / log10(max(10, 2 tokens))
    assert hits[1]["score"] == round(2 / math.log10(1003), 2)
    # title matches count double too
    t = _meeting(D1, "Budget review")
    t.transcript_path().write_text("**Speaker 1** (00:01) " + filler + "\n")
    assert query.search("budget")[0]["score"] == round(2 / math.log10(502), 2)


def test_search_ranked_fuzzy_and_finnish_casefold():
    a = _meeting(D1, "A", transcript="**Speaker 1** (00:10) Etsitään ilmainen parkkipaikka.\n")
    b = _meeting(D2, "B", summary="## Summary\nParkkipaikka ja parkkipaikka.\n")
    hits = query.search("PARKKIPAIKKA")
    assert [h["id"] for h in hits] == [b.id, a.id]  # b: 4 weighted hits in 4 tokens
    assert hits[0]["snippets"][0]["source"] == "summary"
    assert hits[1]["snippets"][0] == {"source": "transcript", "offset": "00:10",
                                      "text": "Etsitään ilmainen parkkipaikka."}
    # prefix (>=4 chars) and typo (edit distance 1, >=5 chars)
    assert [h["id"] for h in query.search("park")] == [b.id, a.id]
    assert query.search("par") == []
    assert [h["id"] for h in query.search("parkki")] == [b.id, a.id]
    assert [h["id"] for h in query.search("parkkipaika")] == [b.id, a.id]  # one deletion
    assert [h["id"] for h in query.search("parkkipaikna")] == [b.id, a.id]  # one substitution
    assert query.search("parkkilaina") == []
    # AND semantics: every token must match
    assert query.search("parkkipaikka kananmuna") == []
    assert query.search("parkkipaikka", date_from="2026-12-22")[0]["id"] == b.id
    assert query.search("parkkipaikka", limit=1)[0]["id"] == b.id


def test_search_empty_query_is_error():
    with pytest.raises(query.QueryError):
        query.search("  !! ")


REAL = (
    "# Meeting transcript\n\n"
    "**Speaker 1** (00:05) Etsitään ilmainen parkkipaikka keskustasta.\n"
    "Toinen kappale samasta puheenvuorosta.\n\n"
    "*[10:00–20:00 not transcribed — run `whisperer meetings finalize N`]*\n\n"
    "**Speaker 2** (20:03) Kananmunia kauppaan.\n"
)
REAL_SUMMARY = (
    "## Summary\nParkkipaikka ja ostokset.\n\n"
    "## Action items\n- [ ] Osta kananmunia — Speaker 2 (20:03)\n"
)


def test_transcript_keeps_continuation_lines():
    m = _meeting(D1, "Real", transcript=REAL)
    turns = query.transcript(m.id)["turns"]
    assert turns[0]["text"] == ("Etsitään ilmainen parkkipaikka keskustasta. "
                                "Toinen kappale samasta puheenvuorosta.")
    assert [t["speaker"] for t in turns] == ["Speaker 1", None, "Speaker 2"]


def test_transcript_huge_single_turn_pages_on():
    text = ("# Meeting transcript\n\n**Speaker 1** (00:00) " + "sana " * 6000 + "\n"
            "**Speaker 2** (21:00) loppu\n")
    m = _meeting(D1, "Mono", transcript=text)
    first = query.transcript(m.id)
    assert len(first["turns"]) == 1 and first["truncated"] and first["next_start_s"] == 1260
    rest = query.transcript(m.id, start_s=first["next_start_s"])
    assert [t["text"] for t in rest["turns"]] == ["loppu"] and not rest["truncated"]


def test_search_ignores_render_boilerplate():
    m = _meeting(D1, "Real", transcript=REAL, summary=REAL_SUMMARY)
    for q in ("meeting", "transcript", "action items", "summary", "not transcribed",
              "finalize", "whisperer", "mee", "act", "sum", "tra", "00"):
        assert query.search(q) == [], q
    # "Speaker 2 (20:03)" in an action item is summary content; turn headers are not.
    assert [h["id"] for h in query.search("speaker")] == [m.id]
    assert query.search("speaker")[0]["snippets"][0]["source"] == "summary"
    hits = query.search("toinen")
    assert [h["id"] for h in hits] == [m.id]
    assert hits[0]["snippets"][0]["offset"] == "00:05"
    assert hits[0]["snippets"][0]["text"].endswith("Toinen kappale samasta puheenvuorosta.")
    s = query.search("ostokset")[0]["snippets"][0]
    assert s["source"] == "summary" and "#" not in s["text"]


def test_search_transcript_snippet_is_windowed():
    before = " ".join(["alku"] * 60)
    after = " ".join(["loppu"] * 60)
    m = _meeting(D1, "W", transcript=f"**Speaker 1** (01:05) {before} parkkipaikka {after}\n")
    s = query.search("parkkipaikka")[0]["snippets"][0]
    assert s["source"] == "transcript" and s["offset"] == "01:05"
    assert "parkkipaikka" in s["text"] and len(s["text"]) <= 220
    assert not s["text"].startswith("lku") and s["text"].split()[0] == "alku"


def test_search_title_only_match_gets_title_snippet():
    m = _meeting(D1, "Budget review", transcript="**Speaker 1** (00:01) Hei.\n")
    hits = query.search("budget")
    assert [h["id"] for h in hits] == [m.id]
    assert hits[0]["snippets"] == [{"source": "title", "offset": None, "text": "Budget review"}]


@pytest.mark.parametrize("word, form", [
    ("budjetti", "budjetin"), ("budjetissa", "budjetti"), ("hinta", "hinnan"), ("sopimus", "sopimuksen"),
    ("asiakas", "asiakkaan"), ("kauppa", "kaupan"), ("ranta", "rannalla"), ("price", "pricing")])
def test_search_finds_inflected_forms(word, form):
    m = _meeting(D1, transcript=f"**Speaker 1** (00:05) puhutaan nyt {form} tilanteesta\n")
    hits = query.search(word)
    assert [h["id"] for h in hits] == [m.id] and form in hits[0]["snippets"][0]["text"]


@pytest.mark.parametrize("word, other", [("vuokra", "vuosi"), ("huomenna", "huomio"), ("sopimus", "sopeutua"),
                                         ("hinta", "hissi"), ("meeting", "metal")])
def test_search_does_not_stretch_to_other_words(word, other):
    _meeting(D1, transcript=f"**Speaker 1** (00:05) tässä on {other} vain\n")
    assert query.search(word) == []


def test_exact_word_outranks_an_inflected_one():
    text = "**Speaker 1** (00:05) nyt katsotaan {} vielä kerran\n"
    exact = _meeting(D1, transcript=text.format("budjetti"))
    inflected = _meeting(D2, transcript=text.format("budjetin"))
    assert [h["id"] for h in query.search("budjetti")] == [exact.id, inflected.id]


def test_transcript_range_includes_the_turn_in_progress():
    m = _meeting(D1, transcript="**Speaker 1** (00:00) a long story\n**Speaker 2** (20:00) ok\n")
    m.duration_s = 1500
    store.save_meta(m)
    at = lambda s, **kw: [t["offset"] for t in query.transcript(m.id, start_s=s, **kw)["turns"]]  # noqa: E731
    assert at(600) == ["00:00", "20:00"]
    assert at(1200) == ["20:00"]  # a turn starts right there: paging repeats nothing
    assert at(1300) == ["20:00"] and at(1600) == []
    assert at(600, speaker="Speaker 2") == ["20:00"]


def test_name_length_and_attention():
    m = _meeting(D1, summary="## Summary\n- We **shipped** it.\n", ended=False)
    m.chunks = [store.ChunkMeta(1, 0.0, 30.0, "failed"), store.ChunkMeta(2, 30.0, 12.0, "done")]
    assert query.display_name(m) == "We shipped it." and query.length_s(m) == 42.0
    assert query.attention(m) == ("unfinished", "finalize")
    m.ended = "x"
    assert query.attention(m) == ("1 part not transcribed", "finalize")
    m.chunks[0].status, m.summary_status = "done", "failed: HTTP 500"
    assert query.attention(m) == ("no summary", "summarize")
    m.summary_status = "ok"
    assert query.attention(m) is None
