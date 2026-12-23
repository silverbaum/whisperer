"""Self-update for copies installed with `uv tool install git+…`.

Releases are git tags named vMAJOR.MINOR.PATCH (`scripts/release.sh` makes
them). The check asks the repository this copy was installed from for its tags
with `git ls-remote`, so it needs the same access the install had: SSH keys
for the private repository, nothing once it is public. Updating reinstalls the
tool from the newest tag. No UI code here: the CLI and the dashboard share it.
"""

from __future__ import annotations

import importlib
import json
import os
import pkgutil
import re
import shutil
import subprocess
import sys
from dataclasses import dataclass
from importlib import metadata
from pathlib import Path

from . import __version__

TAG = re.compile(r"refs/tags/(v(\d+)\.(\d+)\.(\d+))$")
CHECK_TIMEOUT = 20  # seconds for `git ls-remote`
INSTALL_TIMEOUT = 600  # seconds for `uv tool install` (it may download Python and wheels)


class UpdateError(Exception):
    pass


def parse_version(text: str) -> tuple[int, int, int] | None:
    m = re.match(r"v?(\d+)\.(\d+)\.(\d+)$", text.strip())
    return (int(m[1]), int(m[2]), int(m[3])) if m else None


def is_uv_tool() -> bool:
    """Installed with `uv tool install` (lives under ~/.local/share/uv/tools)."""
    return f"{os.sep}uv{os.sep}tools{os.sep}" in sys.prefix + os.sep


def find_uv() -> str | None:
    return shutil.which("uv") or next(
        (str(p) for p in (Path.home() / ".local/bin/uv", Path.home() / ".cargo/bin/uv") if p.exists()), None)


def source_url() -> str | None:
    """The git URL this copy was installed from (uv records it in the package's
    direct_url.json, PEP 610), or None for a source checkout or a local folder."""
    try:
        raw = metadata.distribution("whisperer").read_text("direct_url.json")
        data = json.loads(raw or "{}")
    except (metadata.PackageNotFoundError, ValueError):
        return None
    if data.get("vcs_info", {}).get("vcs") != "git" or not data.get("url"):
        return None
    return data["url"].removeprefix("git+")


def latest_tag(url: str) -> str | None:
    """The newest vX.Y.Z tag in the repository, or None if it has none."""
    env = dict(os.environ, GIT_TERMINAL_PROMPT="0")  # never wait for a password nobody will type
    env.setdefault("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
    try:
        r = subprocess.run(["git", "ls-remote", "--tags", "--refs", url], capture_output=True,
                           text=True, timeout=CHECK_TIMEOUT, env=env)
    except FileNotFoundError:
        raise UpdateError("git isn't installed (xcode-select --install)") from None
    except subprocess.TimeoutExpired:
        raise UpdateError(f"no answer from {url} in {CHECK_TIMEOUT} s") from None
    if r.returncode:
        detail = (r.stderr.strip().splitlines() or ["git ls-remote failed"])[-1]
        raise UpdateError(f"could not read {url}: {detail}")
    tags = [(tuple(map(int, m.groups()[1:])), m[1]) for line in r.stdout.splitlines()
            if (m := TAG.search(line))]
    return max(tags)[1] if tags else None


@dataclass(frozen=True)
class Check:
    current: str  # this copy's version
    latest: str | None  # newest release tag, e.g. "v0.3.0"; None when there are none
    url: str

    @property
    def available(self) -> bool:
        new, cur = parse_version(self.latest or ""), parse_version(self.current)
        return bool(new and (cur is None or new > cur))


def check(current: str = __version__) -> Check:
    """Look for a newer release. Raises UpdateError when this copy can't update
    itself (not a `uv tool install` from git) or the repository can't be read."""
    if not is_uv_tool():
        raise UpdateError("this copy runs from a source checkout; update it with: git pull && uv sync")
    url = source_url()
    if url is None:
        raise UpdateError("this copy was installed from a local folder; reinstall it from there to update")
    return Check(current, latest_tag(url), url)


def preload() -> None:
    """Import every whisperer module (and the FLAC encoder) now. Installing
    replaces the files of the running copy, and modules it imports later would
    otherwise come from the new version and might not fit the old ones."""
    import whisperer
    for mod in pkgutil.walk_packages(whisperer.__path__, "whisperer."):
        if not mod.name.endswith("__main__"):
            try:
                importlib.import_module(mod.name)
            except Exception:  # an optional module that can't load here (e.g. no TTY) is fine
                pass
    try:
        import soundfile  # noqa: F401
    except Exception:
        pass


def install(found: Check) -> str:
    """Reinstall the tool from the newest release tag; returns its version.
    The running process keeps the old version until it is started again."""
    if not found.latest:
        raise UpdateError("there is no release to install")
    uv = find_uv()
    if not uv:
        raise UpdateError("uv not found on PATH; reinstall whisperer with the install command in the README")
    from .meeting import store
    if store.any_active():  # that process would load the new version's code halfway through
        raise UpdateError("a meeting is being recorded or processed; update when it is finished")
    preload()
    spec = f"git+{found.url}@{found.latest}"
    try:
        r = subprocess.run([uv, "tool", "install", "--force", spec], capture_output=True,
                           text=True, timeout=INSTALL_TIMEOUT)
    except subprocess.TimeoutExpired:
        raise UpdateError(f"uv tool install took over {INSTALL_TIMEOUT} s") from None
    if r.returncode:
        lines = [line for line in r.stderr.strip().splitlines() if line.strip()]
        raise UpdateError("uv tool install failed: " + (" / ".join(lines[-3:]) or f"exit {r.returncode}"))
    return found.latest.removeprefix("v")
