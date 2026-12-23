"""Meeting config keys, the Screen Recording permission and its dependency."""

import ctypes
import tomllib
from pathlib import Path

from whisperer import config, permissions as pm


def test_meeting_defaults():
    assert config.resolve("meeting_model", {})[0] == "microsoft/mai-transcribe-2.5"
    assert config.resolve("meeting_summary_model", {})[0] == "anthropic/claude-sonnet-5.6"
    assert config.resolve("meeting_summary_instructions", {})[0] is None
    assert config.resolve("meeting_chunk_seconds", {})[0] == 600


def test_meeting_options_overridable_from_config():
    cfg = {"meeting_summary_model": "x/y", "meeting_chunk_seconds": 300}
    assert config.resolve("meeting_summary_model", cfg) == ("x/y", "config")
    assert config.resolve("meeting_chunk_seconds", cfg) == (300, "config")


def test_meeting_options_have_help_text():
    for key in ("meeting_model", "meeting_summary_model", "meeting_summary_instructions",
                "meeting_chunk_seconds"):
        assert config.OPTIONS[key].help, key


def test_screen_recording_permission_entry():
    p = pm.PERMISSIONS["screen_recording"]
    assert p.name == "Screen & System Audio Recording"
    assert p.pane == "Privacy_ScreenCapture"


def test_screen_recording_not_in_dictation_checks():
    assert "screen_recording" not in pm.CHECKS
    assert "screen_recording" not in [p.key for p in pm.missing()]


def test_screen_recording_is_none_off_macos(monkeypatch):
    monkeypatch.setattr(pm, "IS_MAC", False)
    assert pm.screen_recording() is None


def test_screen_recording_reads_preflight(monkeypatch):
    class FakeCoreGraphics:
        def __init__(self, granted):
            self.granted = granted

        @property
        def CGPreflightScreenCaptureAccess(self):
            fn = lambda: self.granted  # noqa: E731
            fn.restype = ctypes.c_bool
            return fn

    monkeypatch.setattr(pm, "IS_MAC", True)
    monkeypatch.setattr(pm, "_framework", lambda name: FakeCoreGraphics(True))
    assert pm.screen_recording() is True
    monkeypatch.setattr(pm, "_framework", lambda name: FakeCoreGraphics(False))
    assert pm.screen_recording() is False


def test_screenkit_dependency_declared():
    root = Path(__file__).resolve().parent.parent
    deps = tomllib.loads((root / "pyproject.toml").read_text())["project"]["dependencies"]
    assert "pyobjc-framework-ScreenCaptureKit>=10; sys_platform == 'darwin'" in deps


def test_meeting_chunk_seconds_bounds():
    import pytest

    for ok in ("60", "600", "900"):
        assert config.parse_value("meeting_chunk_seconds", ok) == int(ok)
    for bad in ("0", "59", "901"):
        with pytest.raises(ValueError, match="between 60 and 900"):
            config.parse_value("meeting_chunk_seconds", bad)
    assert config.problem("meeting_chunk_seconds", 900) is None
    assert config.problem("meeting_chunk_seconds", 901)
    assert config.problem("meeting_chunk_seconds", 0)
    # an out-of-range value in config.toml falls back to the default
    assert config.resolve("meeting_chunk_seconds", {"meeting_chunk_seconds": 0})[0] == 600


def test_chunks_run_at_least_three_minutes_but_leave_room_to_find_a_pause():
    from whisperer.meeting.cli import _min_chunk_s

    assert _min_chunk_s(600) == 180 and _min_chunk_s(900) == 180
    assert _min_chunk_s(200) == 100 and _min_chunk_s(60) == 30


def test_screen_recording_request_prompts_then_opens_the_pane(monkeypatch):
    import importlib

    calls = []
    fresh = importlib.util.module_from_spec(pm.__spec__)  # conftest stubs request in the shared module
    pm.__spec__.loader.exec_module(fresh)
    monkeypatch.setattr(fresh, "screen_recording", lambda prompt=False: calls.append(("ask", prompt)))
    monkeypatch.setattr(fresh, "open_settings", lambda key: calls.append(("open", key)))
    fresh.request("screen_recording")
    assert calls == [("ask", True), ("open", "screen_recording")]


def test_screen_recording_prompt_asks_macos(monkeypatch):
    asked = []

    class Fn:
        def __init__(self, name):
            self.name = name

        def __call__(self):
            asked.append(self.name)
            return False

    class CG:
        CGPreflightScreenCaptureAccess = Fn("preflight")
        CGRequestScreenCaptureAccess = Fn("request")

    monkeypatch.setattr(pm, "IS_MAC", True)
    monkeypatch.setattr(pm, "_framework", lambda name: CG)
    assert pm.screen_recording() is False and asked == ["preflight"]  # a check never prompts
    pm.screen_recording(prompt=True)
    assert "request" in asked
