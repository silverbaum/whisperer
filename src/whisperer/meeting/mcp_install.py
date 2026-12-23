"""`whisperer mcp install`: register the meetings MCP server with Claude Code and/or Claude Desktop.

Stdlib only; never imports capture, meeting.cli or pyobjc."""

from __future__ import annotations

import json
import os
import shutil
import stat
import subprocess
import sys
from pathlib import Path
from typing import Callable


class InstallError(Exception):
    pass


def desktop_config_path() -> Path:
    return Path.home() / "Library/Application Support/Claude/claude_desktop_config.json"


def server_command() -> list[str]:
    """Absolute whisperer executable + "mcp" (apps started from the Dock don't see ~/.local/bin)."""
    arg0 = Path(sys.argv[0]) if sys.argv and sys.argv[0] else None
    if arg0 is not None and arg0.name == "whisperer":
        return [str(arg0.resolve()), "mcp"]
    found = shutil.which("whisperer")
    if found:
        return [found, "mcp"]
    raise InstallError("cannot find the whisperer executable; run this as `whisperer mcp install`")


def register_claude(command: list[str], *, runner: Callable = subprocess.run) -> None:
    claude = shutil.which("claude")
    if claude is None:
        raise InstallError("Claude Code CLI (`claude`) not found on PATH")
    try:  # may not be registered yet: ignore any failure
        runner([claude, "mcp", "remove", "--scope", "user", "whisperer"], capture_output=True, text=True)
    except OSError:
        pass
    try:
        r = runner([claude, "mcp", "add", "--scope", "user", "whisperer", "--", *command],
                   capture_output=True, text=True)
    except OSError as e:
        raise InstallError(f"could not run `claude mcp add`: {e}") from e
    if r.returncode != 0:
        detail = ((r.stderr or "") + (r.stdout or "")).strip()
        raise InstallError(f"`claude mcp add` failed (exit {r.returncode}): {detail}")


def _write_atomic(path: Path, text: str) -> None:
    target = path.resolve()
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.with_name(f".{target.name}.{os.getpid()}.tmp")
    # The file can hold other servers' tokens: keep its mode, and make a new one private.
    mode = stat.S_IMODE(target.stat().st_mode) if target.exists() else 0o600
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(text)
        os.chmod(tmp, mode)
        os.replace(tmp, target)
    except Exception:
        tmp.unlink(missing_ok=True)
        raise


def register_desktop(command: list[str], *, path: Path | None = None) -> Path:
    path = path or desktop_config_path()
    data: dict = {}
    if path.exists():
        try:
            data = json.loads(path.read_text(encoding="utf-8") or "{}")
        except (ValueError, OSError) as e:
            raise InstallError(f"cannot read {path}: {e}; fix or move it and retry") from e
        if not isinstance(data, dict):
            raise InstallError(f"{path} is not a JSON object; fix or move it and retry")
    servers = data.get("mcpServers")
    if not isinstance(servers, dict):
        servers = data["mcpServers"] = {}
    servers["whisperer"] = {"command": command[0], "args": command[1:]}
    _write_atomic(path, json.dumps(data, indent=2) + "\n")
    return path


def _desktop_msg() -> str:
    shown = str(desktop_config_path()).replace(str(Path.home()), "~", 1)
    return f"Claude Desktop ({shown}); restart Claude Desktop to pick it up"


TARGETS: dict[str, tuple[Callable[[list[str]], object], str]] = {
    "claude": (lambda c: register_claude(c), "Claude Code (user scope)"),
    "desktop": (lambda c: register_desktop(c), "Claude Desktop"),
}


def install(targets: list[str] | None, *, out: Callable[[str], object] = print) -> int:
    targets = list(targets or ["claude"])
    unknown = [t for t in targets if t not in TARGETS]
    if unknown:
        out(f"unknown target {', '.join(unknown)}; choose from {', '.join(TARGETS)}")
        return 1
    try:
        command = server_command()
    except InstallError as e:
        out(str(e))
        return 1
    rc = 0
    for t in dict.fromkeys(targets):
        fn, label = TARGETS[t]
        try:
            fn(command)
        except InstallError as e:
            out(f"{t}: {e}")
            rc = 1
            continue
        out(f"registered whisperer MCP server with {_desktop_msg() if t == 'desktop' else label}")
    return rc
