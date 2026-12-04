"""Permission helpers. The real framework checks are read-only (no prompts)."""

import pytest

from whisperer import permissions as pm


@pytest.mark.parametrize("prog, app", [("Apple_Terminal", "Terminal"), ("iTerm.app", "iTerm"),
                                        ("ghostty", "Ghostty"), ("vscode", "Visual Studio Code")])
def test_host_app_from_term_program(monkeypatch, prog, app):
    monkeypatch.setenv("TERM_PROGRAM", prog)
    assert pm.detect_host_app() == app


def test_host_app_falls_back_to_parent_process_or_generic(monkeypatch):
    monkeypatch.setenv("TERM_PROGRAM", "something-new")
    monkeypatch.setattr(pm, "_app_from_parents", lambda: "Alacritty")
    assert pm.detect_host_app() == "Alacritty"
    monkeypatch.setattr(pm, "_app_from_parents", lambda: None)
    assert pm.detect_host_app() == "your terminal app"


def test_summary_wording():
    one = [pm.PERMISSIONS["accessibility"]]
    three = [pm.PERMISSIONS[k] for k in ("input_monitoring", "accessibility", "microphone")]
    assert pm.summary(one) == "TestTerm needs Accessibility (pasting)"
    assert pm.summary(three) == ("TestTerm needs Input Monitoring (hotkey), Accessibility (pasting) "
                                 "and Microphone (recording)")


def test_missing_only_reports_definite_denials(monkeypatch):
    monkeypatch.setattr(pm, "CHECKS", {"input_monitoring": lambda: False, "accessibility": lambda: None,
                                       "microphone": lambda: True})
    assert [p.key for p in pm.missing()] == ["input_monitoring"]  # None (unknown) never nags


def test_missing_can_recheck_only_some_keys(monkeypatch):
    called = []
    monkeypatch.setattr(pm, "CHECKS", {k: (lambda k=k: called.append(k) or False)
                                       for k in ("input_monitoring", "accessibility", "microphone")})
    assert [p.key for p in pm.missing(only=["microphone"])] == ["microphone"]
    assert called == ["microphone"]


def test_nothing_missing_by_default_in_tests():
    assert pm.missing() == []


@pytest.mark.skipif(not pm.IS_MAC, reason="macOS frameworks")
def test_real_checks_do_not_crash():
    # Results depend on the machine; only the types are asserted.
    assert pm.input_monitoring() in (True, False, None)
    assert pm.microphone() in (True, False, None)
