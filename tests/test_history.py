"""History store (JSONL, trimmed, private) and the `whisperer history` command.
conftest.py points HISTORY_FILE and the config at a temp folder."""

import stat
from datetime import date, datetime, timedelta

import pytest

from whisperer import cli, config, history
from whisperer.engine import Dictation
from whisperer.history import Entry, History


def d(text="Hi.", raw="um hi", stt=0.001, cleanup=0.0002, cleanup_model="c"):
    return Dictation(raw=raw, text=text, seconds=1.0, model="m", cleanup_model=cleanup_model,
                     stt_cost=stt, cleanup_cost=cleanup, inserted=True)


def test_add_and_load_round_trip():
    h = History(10)
    e = h.add(d(text="Hyvää huomenta.", raw="öö hyvää huomenta"))
    loaded = h.load()
    assert loaded == [e]
    assert loaded[0].text == "Hyvää huomenta." and loaded[0].cleaned
    assert loaded[0].cost == pytest.approx(0.0012)


def test_file_is_private():
    h = History(10)
    h.add(d())
    assert stat.S_IMODE(h.path.stat().st_mode) == 0o600
    h.add(d())
    h.resize(1)  # rewrite path keeps it private too
    assert stat.S_IMODE(h.path.stat().st_mode) == 0o600


def test_trims_to_size_keeping_newest():
    h = History(3)
    for i in range(5):
        h.add(d(text=f"t{i}"))
    assert [e.text for e in h.load()] == ["t2", "t3", "t4"]
    assert len(h.path.read_text().splitlines()) == 3


def test_size_zero_saves_nothing():
    h = History(0)
    assert h.add(d()) is None
    assert not h.path.exists() and h.load() == []


def test_resize_down_trims_and_zero_deletes():
    h = History(10)
    for i in range(4):
        h.add(d(text=f"t{i}"))
    h.resize(2)
    assert [e.text for e in h.load()] == ["t2", "t3"]
    h.resize(0)
    assert not h.path.exists()


def test_delete_one_entry():
    h = History(10)
    a, b = h.add(d(text="keep")), h.add(d(text="drop"))
    assert h.delete(b) is True
    assert h.load() == [a]
    assert h.delete(b) is False
    assert h.delete(a) and not h.path.exists()  # last entry removes the file


def test_corrupt_lines_are_skipped():
    h = History(10)
    h.add(d(text="good"))
    with h.path.open("a") as f:
        f.write("not json\n{\"text\": \"missing fields\"}\n")
    h.add(d(text="also good"))
    assert [e.text for e in h.load()] == ["good", "also good"]
    assert h.cost_on(date.today()) > 0  # doesn't trip over the bad lines


def test_cost_on_counts_only_that_day():
    h = History(10)
    yesterday = datetime.now() - timedelta(days=1)
    h.add(d(stt=0.5, cleanup=None), when=yesterday)
    h.add(d(stt=0.001, cleanup=0.0002))
    h.add(d(stt=None, cleanup=None))
    assert h.cost_on(date.today()) == pytest.approx(0.0012)
    assert h.cost_on(yesterday.date()) == pytest.approx(0.5)


def test_entry_without_cleanup_is_not_marked_cleaned():
    e = Entry.from_dictation(d(text="um hi", raw="um hi", cleanup_model=None, cleanup=None))
    assert not e.cleaned and e.cost == pytest.approx(0.001)


# ---------------------------------------------------------------- CLI


def run_cli(*argv):
    return cli.main(list(argv))


def test_history_command_lists_recent(capsys):
    h = History(200)
    for i in range(3):
        h.add(d(text=f"line {i}", raw=f"raw {i}"))
    assert run_cli("history", "-n", "2") == 0
    out = capsys.readouterr().out
    assert "line 0" not in out and "line 1" in out and "line 2" in out
    assert "2 shown · keeping the last 200" in out
    run_cli("history", "--raw")
    assert "raw 2" in capsys.readouterr().out


def test_history_command_empty_and_saving_off(capsys):
    config.set_value("history_size", 0)
    assert run_cli("history") == 0
    assert "Saving is off" in capsys.readouterr().out


def test_history_clear_without_tty(capsys, monkeypatch):
    History(200).add(d())
    monkeypatch.setattr("sys.stdin.isatty", lambda: False)
    assert run_cli("history", "--clear") == 0
    assert not history.HISTORY_FILE.exists()


def test_history_clear_asks_first(capsys, monkeypatch):
    History(200).add(d())
    monkeypatch.setattr("sys.stdin.isatty", lambda: True)
    monkeypatch.setattr("builtins.input", lambda prompt: "n")
    run_cli("history", "--clear")
    assert history.HISTORY_FILE.exists() and "Kept." in capsys.readouterr().out


def test_history_size_config_validation():
    assert config.parse_value("history_size", " 50 ") == 50
    with pytest.raises(ValueError):
        config.parse_value("history_size", "lots")
    with pytest.raises(ValueError):
        config.parse_value("history_size", "-1")
    config.set_value("history_size", 25)
    assert config.resolve("history_size") == (25, "config")


def test_delete_leaves_entries_outside_the_visible_window():
    big = History(10)
    for i in range(6):
        big.add(Dictation(raw=f"r{i}", text=f"t{i}", seconds=1.0, model="m", cleanup_model=None,
                          stt_cost=None, cleanup_cost=None, inserted=True),
                when=datetime(2026, 12, 1, 12, 0, i))
    small = History(3)  # e.g. history_size lowered: only the newest 3 are shown
    shown = small.load()
    assert [e.text for e in shown] == ["t3", "t4", "t5"]
    assert small.delete(shown[0])
    assert [e.text for e in big.load()] == ["t0", "t1", "t2", "t4", "t5"]
