"""`whisperer record`: the clip is only written after you decide what to keep."""

from itertools import count
from types import SimpleNamespace

import pytest

from whisperer import cli, devices, recorder

used: list = []  # device specs the recorder was pointed at


class FakeRecorder:
    recording = False
    device = None

    def start(self):
        self.recording = True

    def stop(self):
        self.recording = False
        return b"RIFF-wav", 2.0


@pytest.fixture
def record(monkeypatch, tmp_path):
    def run(*answers):
        used.clear()
        replies = iter(answers)

        def fake_input(prompt=""):
            try:
                return next(replies)
            except StopIteration:
                raise EOFError from None

        n = count(1)

        def save(directory, wav):
            directory.mkdir(parents=True, exist_ok=True)
            path = directory / f"clip{next(n)}.wav"
            path.write_bytes(wav)
            return path

        monkeypatch.setattr(recorder, "Recorder", FakeRecorder)
        monkeypatch.setattr(cli, "pick_device", lambda args: None)
        monkeypatch.setattr(cli, "resolve_device", lambda spec: used.append(spec))
        monkeypatch.setattr(devices, "choose_interactive", lambda current: "USB Mic")
        monkeypatch.setattr(cli, "device_label", lambda spec: "mic")
        monkeypatch.setattr(cli, "transcribe_full", lambda wav, **k: SimpleNamespace(text="the draft"))
        monkeypatch.setattr(cli, "save_clip", save)
        monkeypatch.setattr("builtins.input", fake_input)
        assert cli.main(["record", "--dir", str(tmp_path)]) == 0
        return sorted(p.name for p in tmp_path.iterdir())

    return run


def test_x_deletes_the_clip_before_anything_is_saved(record):
    assert record("", "", "x") == []


def test_enter_keeps_draft_dash_keeps_audio_only_text_is_reference(record, tmp_path):
    files = record("", "", "", "", "", "-", "", "", "exact words")
    assert files == ["clip1.txt", "clip1.wav", "clip2.wav", "clip3.txt", "clip3.wav"]
    assert (tmp_path / "clip1.txt").read_text() == "the draft\n"
    assert (tmp_path / "clip3.txt").read_text() == "exact words\n"


def test_d_switches_microphone_for_the_session_without_saving_config(record):
    from whisperer import config

    assert record("d", "", "", "x") == []
    assert used == ["USB Mic"]
    assert not config.CONFIG_FILE.exists()
