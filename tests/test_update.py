"""`whisperer update`, the update module, scripts/install.sh and --version.
The real git and uv never run: subprocess.run is replaced, or stubs are put
first on PATH."""

import json
import os
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

from whisperer import __version__, cli, update
from whisperer.update import Check, UpdateError

ROOT = Path(__file__).resolve().parents[1]
URL = "ssh://git@github.com/silverbaum/whisperer.git"
LS_REMOTE = """\
1111111111111111111111111111111111111111\trefs/tags/v0.2.0
2222222222222222222222222222222222222222\trefs/tags/v0.10.0
3333333333333333333333333333333333333333\trefs/tags/v0.9.1
4444444444444444444444444444444444444444\trefs/tags/nightly
5555555555555555555555555555555555555555\trefs/tags/v1.0.0-rc1
"""


@pytest.fixture
def tool(monkeypatch):
    """This copy looks like `uv tool install git+ssh://…`. Set .tags (what
    `git ls-remote` prints) or .uv_error (uv's stderr, makes it fail);
    .ran lists the commands run."""
    monkeypatch.setattr(sys, "prefix", "/Users/x/.local/share/uv/tools/whisperer")
    monkeypatch.setattr(update, "source_url", lambda: URL)
    monkeypatch.setattr(update, "find_uv", lambda: "/opt/uv")
    monkeypatch.setattr(update, "preload", lambda: None)
    state = SimpleNamespace(ran=[], tags=LS_REMOTE, uv_error="")

    def run(cmd, **kw):
        state.ran.append(cmd)
        if cmd[0] == "git":
            return SimpleNamespace(returncode=0, stdout=state.tags, stderr="")
        return SimpleNamespace(returncode=2 if state.uv_error else 0, stdout="", stderr=state.uv_error)
    monkeypatch.setattr(update.subprocess, "run", run)
    return state


def test_version_flag(capsys):
    try:
        cli.main(["--version"])
    except SystemExit as e:
        assert e.code == 0
    assert capsys.readouterr().out.strip() == f"whisperer {__version__}"


def test_keyterms_command_lists_and_shows_path(capsys):
    from whisperer import config

    config.KEYTERMS_FILE.parent.mkdir(parents=True, exist_ok=True)
    config.KEYTERMS_FILE.write_text("# c\nKvasir\n")
    assert cli.main(["keyterms"]) == 0
    out = capsys.readouterr().out
    assert "1 key term " in out and "  Kvasir" in out
    assert cli.main(["keyterms", "path"]) == 0
    assert capsys.readouterr().out.strip() == str(config.KEYTERMS_FILE)


# --- finding the newest release ---------------------------------------------

def test_latest_tag_compares_versions_not_strings(tool):
    assert update.latest_tag(URL) == "v0.10.0"  # not v0.9.1; rc and other tags ignored
    assert tool.ran == [["git", "ls-remote", "--tags", "--refs", URL]]


def test_latest_tag_never_waits_for_a_password(monkeypatch):
    seen = {}
    monkeypatch.setattr(update.subprocess, "run", lambda cmd, **kw: seen.update(kw["env"]) or
                        SimpleNamespace(returncode=128, stdout="", stderr="fatal: Permission denied (publickey)."))
    with pytest.raises(UpdateError, match="Permission denied"):
        update.latest_tag(URL)
    assert seen["GIT_TERMINAL_PROMPT"] == "0" and "BatchMode=yes" in seen["GIT_SSH_COMMAND"]


def test_latest_tag_timeout_is_an_update_error(monkeypatch):
    def slow(cmd, **kw):
        raise subprocess.TimeoutExpired(cmd, kw["timeout"])
    monkeypatch.setattr(update.subprocess, "run", slow)
    with pytest.raises(UpdateError, match="no answer"):
        update.latest_tag(URL)


@pytest.mark.parametrize("current, latest, available", [
    ("0.2.0", "v0.3.0", True), ("0.2.0", "v0.2.0", False), ("0.3.0", "v0.2.0", False),
    ("0.2.0", None, False), ("0.0.0+source", "v0.1.0", True)])
def test_check_available(current, latest, available):
    assert Check(current, latest, URL).available is available


def test_source_url_reads_what_uv_recorded(monkeypatch):
    def recorded(direct_url):
        text = json.dumps(direct_url) if direct_url else None
        monkeypatch.setattr(update.metadata, "distribution",
                            lambda name: SimpleNamespace(read_text=lambda file: text))
    # What uv 0.13 writes for `uv tool install git+ssh://…` (checked on a real install).
    recorded({"url": URL, "vcs_info": {"vcs": "git", "commit_id": "07f8666586c59eb1988ca12e70a27a7138c44976"}})
    assert update.source_url() == URL
    recorded({"url": "file:///Users/x/whisperer", "dir_info": {"editable": True}})
    assert update.source_url() is None
    recorded(None)
    assert update.source_url() is None


# --- whisperer update ------------------------------------------------------

def test_update_installs_the_newest_tag(tool, capsys):
    assert cli.main(["update"]) == 0
    assert tool.ran[-1] == ["/opt/uv", "tool", "install", "--force", f"git+{URL}@v0.10.0"]
    out = capsys.readouterr().out
    assert "Installing v0.10.0" in out and "Updated to 0.10.0" in out


def test_update_check_only_installs_nothing(tool, capsys):
    assert cli.main(["update", "--check"]) == 0
    assert "v0.10.0 is available" in capsys.readouterr().out
    assert [cmd[0] for cmd in tool.ran] == ["git"]


@pytest.mark.parametrize("tags, message", [
    ("1111111111111111111111111111111111111111\trefs/tags/v0.0.1\n", "Up to date (latest release v0.0.1)"),
    ("", "No releases"),
])
def test_update_with_nothing_newer_installs_nothing(tool, capsys, tags, message):
    tool.tags = tags
    assert cli.main(["update"]) == 0
    assert message in capsys.readouterr().out
    assert [cmd[0] for cmd in tool.ran] == ["git"]


def test_update_reports_uv_failure(tool, capsys):
    tool.uv_error = "  × Failed to download\n  ╰─▶ network down\n"
    assert cli.main(["update"]) == 1
    assert "network down" in capsys.readouterr().err


@pytest.mark.parametrize("what", ["recording", "finalize"])
def test_update_waits_for_a_running_meeting(tool, capsys, what):
    import datetime

    from whisperer.meeting import store

    m = store.create(datetime.datetime(2026, 12, 21, 10), title=None, model="m", summary_model="s")
    held = cli._lock("meeting.lock") if what == "recording" else store.acquire(m)
    try:
        assert cli.main(["update"]) == 1
        assert "meeting" in capsys.readouterr().err
        assert [cmd[0] for cmd in tool.ran] == ["git"]  # nothing installed
    finally:
        held.close()
    assert cli.main(["update"]) == 0


@pytest.mark.parametrize("prefix, url, advice", [
    ("/Users/x/code/whisperer/.venv", URL, "git pull && uv sync"),  # source checkout
    ("/Users/x/.local/share/uv/tools/whisperer", None, "local folder"),  # uv tool install ./whisperer
])
def test_update_explains_when_this_copy_cannot_update_itself(monkeypatch, capsys, prefix, url, advice):
    monkeypatch.setattr(sys, "prefix", prefix)
    monkeypatch.setattr(update, "source_url", lambda: url)
    ran = []
    monkeypatch.setattr(update.subprocess, "run", lambda *a, **k: ran.append(a))
    assert cli.main(["update"]) == 1
    assert advice in capsys.readouterr().err and ran == []


def test_preload_imports_every_module(tmp_path):
    """In a fresh interpreter: in this one the other tests already imported most modules."""
    code = ("import pkgutil, sys, whisperer\n"
            "from whisperer import update\n"
            "update.preload()\n"
            "names = {m.name for m in pkgutil.walk_packages(whisperer.__path__, 'whisperer.')}\n"
            "print(sorted(names - {'whisperer.__main__'} - set(sys.modules)))\n")
    r = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60,
                       env=dict(os.environ, HOME=str(tmp_path)))
    assert r.returncode == 0, r.stderr
    assert r.stdout.strip() == "[]"


# --- scripts/install.sh ----------------------------------------------------

@pytest.mark.skipif(sys.platform != "darwin", reason="install.sh is macOS only")
@pytest.mark.parametrize("repo, tags, installed", [
    ("git+ssh://git@github.com/x/whisperer.git", LS_REMOTE, "git+ssh://git@github.com/x/whisperer.git@v0.10.0"),
    ("git+ssh://git@github.com/x/whisperer.git", "", "git+ssh://git@github.com/x/whisperer.git"),
    ("git+ssh://git@github.com/x/whisperer.git@v0.2.0", LS_REMOTE, "git+ssh://git@github.com/x/whisperer.git@v0.2.0"),
    ("/Users/x/whisperer", LS_REMOTE, "/Users/x/whisperer"),
])
def test_install_script_installs_the_newest_release(tmp_path, repo, tags, installed):
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    (tmp_path / "tags").write_text(tags)
    stubs = {"git": f'[ "$1" = ls-remote ] && cat "{tmp_path}/tags"',
             "uv": f'echo "$*" >> "{tmp_path}/uv.log"'}
    for name, body in stubs.items():
        (bin_dir / name).write_text(f"#!/bin/sh\n{body}\n")
        (bin_dir / name).chmod(0o755)
    r = subprocess.run(["sh", str(ROOT / "scripts/install.sh")], capture_output=True, text=True, timeout=30,
                       env={"PATH": f"{bin_dir}:/usr/bin:/bin", "HOME": str(tmp_path), "WHISPERER_REPO": repo})
    assert r.returncode == 0, r.stderr
    assert (tmp_path / "uv.log").read_text().splitlines()[0] == f"tool install --force {installed}"
