import datetime

import numpy as np

from whisperer.meeting import store
from whisperer.meeting.chunker import Chunk

WHEN = datetime.datetime(2026, 12, 21, 10, 0, 0)


def test_create_save_chunk_and_reload():
    m = store.create(WHEN, title="Sync", model="m", summary_model="s")
    store.save_chunk(m, Chunk(1, 0.0, np.full(16000, 0.1, np.float32)))
    again = store.load_meta(m.path)
    assert again.chunks[0].index == 1 and again.chunks[0].status == "pending"
    assert again.title == "Sync" and again.started == WHEN.isoformat()
    assert again.chunks[0].duration_s == 1.0
    assert store.chunk_audio(again, 1).startswith(b"fLaC")
    assert store.chunk_audio(again, 2) is None


def test_collision_suffix_and_resolve():
    a = store.create(WHEN, title=None, model="m", summary_model="s")
    b = store.create(WHEN, title=None, model="m", summary_model="s")
    assert a.id != b.id and b.id.endswith("-2")
    assert store.resolve("1").id == b.id and store.resolve("2").id == a.id
    assert store.resolve(a.id) == store.resolve(a.id)


def test_list_skips_broken_and_delete_removes(tmp_path):
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    (store.meetings_dir() / "99999999-000000").mkdir()
    assert [x.id for x in store.list_meetings()] == [m.id]
    store.delete(m)
    assert not m.path.exists()
    assert store.list_meetings() == []


def test_corrupt_chunk_audio_returns_none():
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    store.save_chunk(m, Chunk(1, 0.0, np.full(16000, 0.1, np.float32)))
    m.chunk_path(1).write_bytes(b"garbage")
    assert store.chunk_audio(m, 1) is None


def test_list_is_newest_first_across_collision_suffixes():
    a = store.create(WHEN, title=None, model="m", summary_model="s")
    b = store.create(WHEN, title=None, model="m", summary_model="s")
    later = store.create(WHEN + datetime.timedelta(minutes=5), title=None, model="m", summary_model="s")
    assert [m.id for m in store.list_meetings()] == [later.id, b.id, a.id]


def test_resolve_errors_are_clear():
    import pytest

    store.create(WHEN, title=None, model="m", summary_model="s")
    store.create(WHEN + datetime.timedelta(minutes=5), title=None, model="m", summary_model="s")
    with pytest.raises(store.MeetingNotFound, match="no meeting"):
        store.resolve("9")
    with pytest.raises(store.MeetingNotFound, match="ambiguous"):
        store.resolve("202612")
    assert store.resolve("20261221-100000").id == "20261221-100000"


def test_non_object_meta_and_dashless_folder_are_skipped():
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    for name, body in [("20261220-090000", "null"), ("20261219-090000", "[]"), ("20261218-090000", "42")]:
        folder = store.meetings_dir() / name
        folder.mkdir()
        (folder / "meta.json").write_text(body)
    scratch = store.meetings_dir() / "scratch"
    scratch.mkdir()
    (scratch / "meta.json").write_text("{}")
    assert [x.id for x in store.list_meetings()] == [m.id]
    assert store.resolve(m.id).id == m.id


def test_part_file_is_private():
    import stat

    m = store.create(WHEN, title=None, model="m", summary_model="s")
    store.save_chunk(m, Chunk(1, 0.0, np.full(16000, 0.1, np.float32)))
    assert stat.S_IMODE(m.chunk_path(1).stat().st_mode) == 0o600


def test_meta_entry_is_written_before_part(monkeypatch):
    import pytest

    m = store.create(WHEN, title=None, model="m", summary_model="s")

    def crash(path, data):
        raise OSError("disk went away mid-chunk")

    monkeypatch.setattr(store, "_write_bytes_atomic", crash)
    with pytest.raises(OSError):
        store.save_chunk(m, Chunk(1, 0.0, np.full(16000, 0.1, np.float32)))
    again = store.load_meta(m.path)
    assert [(c.index, c.status) for c in again.chunks] == [(1, "pending")]
    assert store.chunk_audio(again, 1) is None


def test_load_meta_ignores_unknown_keys():
    import json

    m = store.create(WHEN, title="t", model="m", summary_model="s")
    store.save_chunk(m, Chunk(1, 0.0, np.full(16000, 0.1, np.float32)))
    path = m.path / "meta.json"
    data = json.loads(path.read_text())
    data["from_the_future"] = 1
    data["chunks"][0]["extra"] = "x"
    path.write_text(json.dumps(data))
    again = store.load_meta(m.path)
    assert again.title == "t" and [c.index for c in again.chunks] == [1]
    assert [x.id for x in store.list_meetings()] == [m.id]


def test_meetings_dir_chain_is_private():
    import stat

    from whisperer import config
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    assert stat.S_IMODE(store.meetings_dir().stat().st_mode) == 0o700
    assert stat.S_IMODE(config.DATA_DIR.stat().st_mode) == 0o700
    assert stat.S_IMODE(m.path.stat().st_mode) == 0o700


def test_temp_files_are_unique_and_not_reused(tmp_path):
    import os
    import stat

    (tmp_path / "stale.tmp").write_bytes(b"x")
    os.chmod(tmp_path / "stale.tmp", 0o644)
    target = tmp_path / "part.flac"
    store._write_bytes_atomic(target, b"fLaC1")
    store._write_bytes_atomic(target, b"fLaC2")
    assert target.read_bytes() == b"fLaC2" and stat.S_IMODE(target.stat().st_mode) == 0o600
    assert sorted(p.name for p in tmp_path.iterdir()) == ["part.flac", "stale.tmp"]


def test_save_chunk_rolls_back_memory_when_meta_write_fails(monkeypatch):
    import pytest

    m = store.create(WHEN, title=None, model="m", summary_model="s")
    store.save_chunk(m, Chunk(1, 0.0, np.full(16000, 0.1, np.float32)))
    m.chunks[0].status = "done"
    before = list(m.chunks)

    def boom(meeting):
        raise OSError("disk full")

    monkeypatch.setattr(store, "save_meta", boom)
    with pytest.raises(OSError):
        store.save_chunk(m, Chunk(1, 0.0, np.full(16000, 0.1, np.float32)))  # re-save of chunk 1
    with pytest.raises(OSError):
        store.save_chunk(m, Chunk(2, 1.0, np.full(16000, 0.1, np.float32)))
    assert m.chunks == before and m.chunks[0].status == "done"


def test_recording_now_lock_probe():
    import fcntl
    from whisperer import config

    assert store.recording_now() is False
    path = config.CACHE_DIR / "meeting.lock"
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "a+") as held:
        fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
        assert store.recording_now() is True
    assert store.recording_now() is False


def test_resolve_latest():
    import pytest

    with pytest.raises(store.MeetingNotFound, match="no meetings"):
        store.resolve("latest")
    store.create(WHEN, title=None, model="m", summary_model="s")
    newer = store.create(WHEN + datetime.timedelta(minutes=5), title=None, model="m", summary_model="s")
    assert store.resolve("latest").id == newer.id


def test_acquire_is_exclusive_and_busy_reports_it():
    m = store.create(datetime.datetime(2026, 12, 21, 10, 0, 0), title=None, model="m", summary_model="s")
    assert not store.busy(m)
    held = store.acquire(m)
    assert store.busy(m) and store.acquire(m) is None
    held.close()
    assert not store.busy(m)
    store.acquire(m).close()


def test_busy_probe_never_writes():
    m = store.create(datetime.datetime(2026, 12, 21, 10, 0, 0), title=None, model="m", summary_model="s")
    before = sorted(p.name for p in m.path.iterdir())
    store.busy(m)
    assert sorted(p.name for p in m.path.iterdir()) == before


def test_levels_round_trip_and_may_be_missing():
    m = store.create(WHEN, title=None, model="m", summary_model="s")
    levels = {"mic": np.array([-20, -127], np.int8), "system": np.array([-60, -6], np.int8)}
    store.save_chunk(m, Chunk(1, 0.0, np.full(3200, 0.1, np.float32), levels=levels))
    back = store.chunk_levels(m, 1)
    assert {k: v.tolist() for k, v in back.items()} == {"mic": [-20, -127], "system": [-60, -6]}
    store.save_chunk(m, Chunk(2, 0.2, np.full(3200, 0.1, np.float32)))
    assert store.chunk_levels(m, 2) is None
    m.levels_path(1).write_bytes(b"junk")
    assert store.chunk_levels(m, 1) is None
