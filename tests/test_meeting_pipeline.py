import datetime

import numpy as np

from whisperer import openrouter
from whisperer.meeting import store
from whisperer.meeting.chunker import Chunk
from whisperer.meeting.pipeline import Pipeline


def _meeting():
    return store.create(datetime.datetime(2026, 12, 21, 10, 0, 0), title=None, model="m", summary_model="s")


def _chunk(i, offset=0.0):
    return Chunk(i, offset, np.full(16000, 0.1, np.float32))


def test_pipeline_writes_raw_and_handles_failure():
    m = _meeting()
    got = []

    def fake(audio, **kw):
        got.append(audio)
        return openrouter.DiarizedResult([openrouter.Segment(0.0, 1.0, 0, "hello")], {"cost": 0.001}, False)

    def boom(audio, **kw):
        raise openrouter.TranscriptionError("HTTP 402: no credit", 402)

    p = Pipeline(m, model="m", data_policy="zdr", api_key="k", transcribe=fake)
    p.submit(_chunk(1))
    p.join()
    assert got[0].startswith(b"fLaC")
    assert "[c1 sp0] hello" in m.raw_transcript_path().read_text()
    assert store.load_meta(m.path).chunks[0].status == "done"
    assert store.load_meta(m.path).cost_stt == 0.001
    st = p.status()
    assert (st["done"], st["pending"], st["failed"], st["last_text"]) == (1, 0, 0, "hello")
    assert st["last_age_s"] is not None
    assert p.segments()[1][0].text == "hello"

    p2 = Pipeline(m, model="m", data_policy="zdr", api_key="k", transcribe=boom)
    p2.submit(_chunk(2, 1.0))
    p2.join()
    meta = store.load_meta(m.path)
    assert meta.chunks[1].status == "failed" and "402" in meta.chunks[1].error
    assert "[c2 GAP] HTTP 402" in m.raw_transcript_path().read_text()
    assert p2.status()["failed"] == 1 and p2.segments() == {}


def test_pipeline_empty_segments_is_done():
    m = _meeting()
    empty = lambda audio, **kw: openrouter.DiarizedResult([], {}, False)  # noqa: E731
    p = Pipeline(m, model="m", data_policy="zdr", api_key="k", transcribe=empty)
    p.submit(Chunk(1, 0.0, np.zeros(16000, np.float32)))
    p.join()
    assert store.load_meta(m.path).chunks[0].status == "done"
    assert m.raw_transcript_path().read_text() == ""
    assert p.status()["last_text"] is None and p.status()["last_age_s"] is not None


def test_pipeline_status_before_any_chunk_and_order():
    m = _meeting()
    p = Pipeline(m, model="m", data_policy="zdr", api_key="k",
                 transcribe=lambda a, **kw: openrouter.DiarizedResult(
                     [openrouter.Segment(0, 1, 1, "a"), openrouter.Segment(1, 2, 2, "b")], {}, False))
    assert p.status() == {"done": 0, "pending": 0, "failed": 0, "last_text": None, "last_age_s": None, "excerpt": None,
                          "lost": 0, "error": None, "keyterms_refused": False}
    p.submit(_chunk(1))
    p.submit(_chunk(2, 1.0))
    p.join()
    lines = m.raw_transcript_path().read_text().splitlines()
    assert lines == ["[c1 sp1] a", "[c1 sp2] b", "[c2 sp1] a", "[c2 sp2] b"]
    assert list(p.segments()) == [1, 2]


def test_pipeline_persists_segments_and_retry_keeps_audio():
    m = _meeting()
    ok = lambda audio, **kw: openrouter.DiarizedResult(  # noqa: E731
        [openrouter.Segment(0.5, 1.0, 1, "hi")], {}, False)
    p = Pipeline(m, model="m", data_policy="zdr", api_key="k", transcribe=ok)
    p.submit(_chunk(1))
    p.join()
    assert store.load_meta(m.path).chunks[0].segments == [{"start": 0.5, "end": 1.0, "speaker": 1, "text": "hi"}]
    before = store.chunk_audio(m, 1)
    m.chunks[0].status = "failed"
    p2 = Pipeline(m, model="m", data_policy="zdr", api_key="k", transcribe=ok)
    p2.retry(1)
    p2.join()
    assert m.chunks[0].status == "done" and store.chunk_audio(m, 1) == before


def test_submit_never_raises_and_status_shows_lost(monkeypatch):
    m = _meeting()
    p = Pipeline(m, model="m", data_policy="zdr", api_key="k",
                 transcribe=lambda a, **kw: openrouter.DiarizedResult([], {}, False))

    def full_disk(meeting, chunk, **kw):
        raise OSError("No space left on device")

    with monkeypatch.context() as mp:
        mp.setattr(store, "save_chunk", full_disk)
        p.submit(_chunk(1))  # must not raise
    st = p.status()
    assert st["lost"] == 1 and "No space left" in st["error"]
    p.submit(_chunk(2, 1.0))  # the worker is still alive
    p.join()
    assert store.load_meta(m.path).chunks[0].status == "done"


def test_worker_survives_failing_transcribe_and_bookkeeping(monkeypatch):
    m = _meeting()
    calls = []

    def flaky(audio, **kw):
        calls.append(1)
        if len(calls) == 1:
            raise RuntimeError("boom")  # not a TranscriptionError
        return openrouter.DiarizedResult([openrouter.Segment(0.0, 1.0, 0, "ok")], {}, False)

    p = Pipeline(m, model="m", data_policy="zdr", api_key="k", transcribe=flaky)
    p.submit(_chunk(1))
    p.submit(_chunk(2, 1.0))
    p.join()
    st = p.status()
    assert (st["failed"], st["done"]) == (1, 1)
    assert "RuntimeError: boom" in store.load_meta(m.path).chunks[0].error


def test_worker_survives_error_path_finish_raising():
    m = _meeting()
    n = []

    def flaky(audio, **kw):
        n.append(1)
        if len(n) == 1:
            raise RuntimeError("boom")
        return openrouter.DiarizedResult([openrouter.Segment(0.0, 1.0, 0, "ok")], {}, False)

    p = Pipeline(m, model="m", data_policy="zdr", api_key="k", transcribe=flaky)
    real, calls = p._finish, []

    def finish(index, segments, usage, error=None, sides=None):
        calls.append(error)
        if error:
            raise OSError("disk full")  # the error-path bookkeeping itself fails
        real(index, segments, usage)

    p._finish = finish
    p.submit(_chunk(1))
    p.submit(_chunk(2, 1.0))
    p.join()
    assert any(calls) and p.status()["done"] == 1
    assert "disk full" in p.status()["error"]


def test_submit_after_join_raises():
    import pytest
    p = Pipeline(_meeting(), model="m", data_policy="zdr", api_key="k",
                 transcribe=lambda a, **kw: openrouter.DiarizedResult([], {}, False))
    p.join()
    with pytest.raises(RuntimeError, match="pipeline is closed"):
        p.submit(_chunk(1))


def test_checkpoint_saves_audio_without_transcribing_it():
    m = _meeting()
    sent = []

    def fake(audio, **kw):
        sent.append(audio)
        return openrouter.DiarizedResult([], {}, False)

    p = Pipeline(m, model="m", data_policy="zdr", api_key="k", transcribe=fake)
    p.checkpoint(_chunk(1))
    assert store.load_meta(m.path).chunks[0].status == "open" and store.chunk_audio(m, 1)
    assert p.status()["pending"] == 0
    p.submit(_chunk(1))
    p.join()
    assert len(sent) == 1 and [c.status for c in store.load_meta(m.path).chunks] == ["done"]


def test_late_checkpoint_does_not_replace_a_submitted_chunk():
    m = _meeting()
    p = Pipeline(m, model="m", data_policy="zdr", api_key="k",
                 transcribe=lambda audio, **kw: openrouter.DiarizedResult([], {}, False))
    p.submit(_chunk(1))
    p.checkpoint(_chunk(1))  # its snapshot was taken just before the chunk was cut
    p.join()
    assert [c.status for c in store.load_meta(m.path).chunks] == ["done"]


def test_failed_checkpoint_only_reports(monkeypatch):
    m = _meeting()
    p = Pipeline(m, model="m", data_policy="zdr", api_key="k", transcribe=None)

    def full(*a, **k):
        raise OSError("disk full")

    monkeypatch.setattr(store, "save_chunk", full)
    p.checkpoint(_chunk(1))
    st = p.status()
    p.join()
    assert "disk full" in st["error"] and st["lost"] == 0  # the audio is still in memory


def test_pipeline_stores_which_side_each_speaker_is_on():
    m = _meeting()
    levels = {"mic": np.array([-20] * 20 + [-40] * 20, np.int8), "system": np.array([-127] * 20 + [-20] * 20, np.int8)}

    def fake(audio, **kw):
        return openrouter.DiarizedResult([openrouter.Segment(0.0, 1.7, 0, "me"), openrouter.Segment(2.1, 4.0, 1, "them")], {}, False)

    p = Pipeline(m, model="m", data_policy="zdr", api_key="k", transcribe=fake)
    p.submit(Chunk(1, 0.0, np.full(64000, 0.1, np.float32), levels=levels))
    p.join()
    assert store.load_meta(m.path).chunks[0].sides == {"0": "mic", "1": "call"}


def test_refused_key_terms_are_not_sent_again():
    m, sent = _meeting(), []

    def refuse(audio, **kw):
        sent.append(kw["keyterms"])
        return openrouter.DiarizedResult([], {}, bool(kw["keyterms"]))

    p = Pipeline(m, model="m", data_policy="zdr", keyterms=["Kovanen"], transcribe=refuse)
    p.submit(_chunk(1))
    p.submit(_chunk(2, 1.0))
    p.join()
    assert sent == [["Kovanen"], None] and p.status()["keyterms_refused"]


def test_excerpt_is_the_end_of_the_latest_chunk():
    segs = [openrouter.Segment(0, 1, 0, "word " * 100), openrouter.Segment(1, 2, 1, "and that\nis it")]
    p = Pipeline(_meeting(), model="m", data_policy="zdr",
                 transcribe=lambda a, **kw: openrouter.DiarizedResult(segs, {}, False))
    p.submit(_chunk(1))
    p.join()
    text = p.status()["excerpt"]
    assert text.endswith("word and that is it") and len(text) <= 240 and text.startswith("word ")
