import json
import subprocess
from pathlib import Path

import pytest

from whisperer import cli
from whisperer.meeting import mcp_install as mi


@pytest.fixture
def exe(tmp_path, monkeypatch):
    p = tmp_path / "bin" / "whisperer"
    p.parent.mkdir()
    p.write_text("")
    monkeypatch.setattr(mi.sys, "argv", [str(p)])
    return p


def test_server_command_argv(exe):
    assert mi.server_command() == [str(exe.resolve()), "mcp"]


def test_server_command_which(tmp_path, monkeypatch):
    monkeypatch.setattr(mi.sys, "argv", ["/x/python"])
    monkeypatch.setattr(mi.shutil, "which", lambda n: "/opt/whisperer" if n == "whisperer" else None)
    assert mi.server_command() == ["/opt/whisperer", "mcp"]


def test_server_command_missing(monkeypatch):
    monkeypatch.setattr(mi.sys, "argv", ["/x/python"])
    monkeypatch.setattr(mi.shutil, "which", lambda n: None)
    with pytest.raises(mi.InstallError):
        mi.server_command()


class FakeRun:
    def __init__(self, add_rc=0):
        self.calls, self.add_rc = [], add_rc

    def __call__(self, argv, **kw):
        self.calls.append(argv)
        rc = self.add_rc if argv[2] == "add" else 1
        return subprocess.CompletedProcess(argv, rc, stdout="out", stderr="boom")


def test_claude_target(monkeypatch):
    monkeypatch.setattr(mi.shutil, "which", lambda n: "/bin/claude")
    run = FakeRun()
    mi.register_claude(["/w", "mcp"], runner=run)
    assert run.calls[0][:5] == ["/bin/claude", "mcp", "remove", "--scope", "user"]
    assert run.calls[1] == ["/bin/claude", "mcp", "add", "--scope", "user", "whisperer", "--", "/w", "mcp"]


def test_claude_add_fails(monkeypatch):
    monkeypatch.setattr(mi.shutil, "which", lambda n: "/bin/claude")
    with pytest.raises(mi.InstallError, match="boom"):
        mi.register_claude(["/w", "mcp"], runner=FakeRun(add_rc=1))


def test_claude_missing(monkeypatch):
    monkeypatch.setattr(mi.shutil, "which", lambda n: None)
    with pytest.raises(mi.InstallError, match="not found"):
        mi.register_claude(["/w", "mcp"], runner=FakeRun())


def test_desktop_creates(tmp_path):
    p = tmp_path / "a" / "b" / "c.json"
    mi.register_desktop(["/w", "mcp"], path=p)
    assert json.loads(p.read_text()) == {"mcpServers": {"whisperer": {"command": "/w", "args": ["mcp"]}}}


def test_desktop_preserves_and_overwrites(tmp_path):
    p = tmp_path / "c.json"
    p.write_text(json.dumps({"theme": "dark", "mcpServers": {"o": {"command": "x"}, "whisperer": {"command": "old"}}}))
    mi.register_desktop(["/w", "mcp"], path=p)
    mi.register_desktop(["/w2", "mcp"], path=p)
    d = json.loads(p.read_text())
    assert d["theme"] == "dark" and d["mcpServers"]["o"] == {"command": "x"}
    assert d["mcpServers"]["whisperer"] == {"command": "/w2", "args": ["mcp"]}


def test_desktop_invalid_json(tmp_path):
    p = tmp_path / "c.json"
    p.write_bytes(b"{nope")
    with pytest.raises(mi.InstallError):
        mi.register_desktop(["/w", "mcp"], path=p)
    assert p.read_bytes() == b"{nope"


def test_install(monkeypatch, exe):
    seen = []
    monkeypatch.setitem(mi.TARGETS, "claude", (lambda c: seen.append(("claude", c)), "Claude Code"))

    def bad(c):
        raise mi.InstallError("nope")

    monkeypatch.setitem(mi.TARGETS, "desktop", (bad, "Claude Desktop"))
    out = []
    assert mi.install([], out=out.append) == 0
    assert seen[0][0] == "claude"
    assert mi.install(["bogus"], out=out.append) == 1
    assert mi.install(["claude", "desktop"], out=out.append) == 1
    assert any("nope" in o for o in out)


def test_cli_routing(monkeypatch):
    got = []
    monkeypatch.setattr(mi, "install", lambda t: got.append(t) or 0)
    import whisperer.meeting.mcp as mcp

    monkeypatch.setattr(mcp, "serve", lambda i, o: got.append("serve"))
    p = cli.build_parser()
    a = p.parse_args(["mcp", "install", "desktop"])
    assert a.func(a) == 0
    a = p.parse_args(["mcp"])
    assert a.func(a) == 0
    assert got == [["desktop"], "serve"]


def test_desktop_config_mode_is_kept_and_new_files_are_private(tmp_path):
    # Other servers' tokens live in this file.
    p = tmp_path / "c.json"
    mi.register_desktop(["/w", "mcp"], path=p)
    assert p.stat().st_mode & 0o777 == 0o600
    p.chmod(0o640)
    mi.register_desktop(["/w", "mcp"], path=p)
    assert p.stat().st_mode & 0o777 == 0o640
