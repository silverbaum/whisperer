"""Insert text into the currently focused text field.

Uses the clipboard + Cmd/Ctrl+V, which handles any Unicode reliably,
then restores the previous clipboard contents.
"""

from __future__ import annotations

import subprocess
import sys
import time

from pynput.keyboard import Controller, Key

_kb = Controller()
_PASTE_MOD = Key.cmd if sys.platform == "darwin" else Key.ctrl


def _get_clipboard() -> str | None:
    if sys.platform != "darwin":
        return None
    try:
        return subprocess.run(["pbpaste"], capture_output=True, check=True).stdout.decode()
    except Exception:
        return None


def _set_clipboard(text: str) -> None:
    if sys.platform == "darwin":
        subprocess.run(["pbcopy"], input=text.encode(), check=True)
    else:
        subprocess.run(["xclip", "-selection", "clipboard"], input=text.encode(), check=True)


def copy_to_clipboard(text: str) -> None:
    _set_clipboard(text)


def insert_text(text: str, method: str = "paste") -> None:
    if not text:
        return
    if method == "type":
        _kb.type(text)
        return

    previous = _get_clipboard()
    _set_clipboard(text)
    time.sleep(0.05)
    with _kb.pressed(_PASTE_MOD):
        _kb.press("v")
        _kb.release("v")
    if previous is not None:
        # Give the target app time to read the clipboard before restoring it.
        time.sleep(0.3)
        _set_clipboard(previous)
