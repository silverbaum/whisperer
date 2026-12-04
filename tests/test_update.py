"""`whisperer update` and --version (uv is never actually run)."""

import sys
from types import SimpleNamespace

from whisperer import __version__, cli


def test_version_flag(capsys):
    try:
        cli.main(["--version"])
    except SystemExit as e:
        assert e.code == 0
    assert capsys.readouterr().out.strip() == f"whisperer {__version__}"


def test_update_from_source_checkout_explains_instead(monkeypatch, capsys):
    monkeypatch.setattr(sys, "prefix", "/Users/x/code/whisperer/.venv")
    ran = []
    monkeypatch.setattr(cli.subprocess, "run", lambda *a, **k: ran.append(a))
    assert cli.main(["update"]) == 1
    assert "git pull && uv sync" in capsys.readouterr().out and ran == []


def test_update_runs_uv_tool_upgrade(monkeypatch):
    monkeypatch.setattr(sys, "prefix", "/Users/x/.local/share/uv/tools/whisperer")
    monkeypatch.setattr(cli, "find_uv", lambda: "/usr/local/bin/uv")
    ran = []
    monkeypatch.setattr(cli.subprocess, "run", lambda cmd, **k: ran.append(cmd) or SimpleNamespace(returncode=0))
    assert cli.main(["update"]) == 0
    assert ran[0] == ["/usr/local/bin/uv", "tool", "upgrade", "whisperer"]
