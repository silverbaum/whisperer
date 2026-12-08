"""Insert text into the currently focused text field.

Paste mode puts the text on the clipboard, presses Cmd+V and, a moment later
on a timer, puts back what was on the clipboard before: its common formats
(text, rich text, HTML, links, files, images), not just plain text. App-specific
formats (e.g. Excel's own cell format) are not kept. The caller doesn't wait for
the restore, so the next dictation isn't held up by it.

On macOS the clipboard is driven through NSPasteboard (pyobjc, which pynput
already loads), not pbcopy/pbpaste subprocesses.
"""

from __future__ import annotations

import contextlib
import subprocess
import sys
import threading

from pynput.keyboard import Controller, Key

_kb = Controller()
_PASTE_MOD = Key.cmd if sys.platform == "darwin" else Key.ctrl

# Time the target app gets to read the clipboard after Cmd+V before the
# previous contents go back.
RESTORE_DELAY = 0.3

_lock = threading.Lock()  # serialises clipboard access between pastes, copies and restores
_pending: _Restore | None = None  # the restore scheduled by the latest paste


def _board():
    """The system clipboard. Tests replace this with a private pasteboard."""
    from AppKit import NSPasteboard
    return NSPasteboard.generalPasteboard()


def _pool():
    """An autorelease pool, so Cocoa objects made on worker threads are freed."""
    if sys.platform != "darwin":
        return contextlib.nullcontext()
    import objc
    return objc.autorelease_pool()


def _press_paste() -> None:
    with _kb.pressed(_PASTE_MOD):
        _kb.press("v")
        _kb.release("v")


# ---------------------------------------------------------------- pasteboard


# What gets saved and put back after a paste. Apps often create clipboard data only
# when someone asks for it (a big Excel copy can offer a PDF and a bitmap of every
# cell), and the paste would wait while they do, so only common formats are kept.
TEXT_TYPES = ("public.utf8-plain-text", "public.rtf", "public.html")
LINK_TYPES = ("public.url", "public.file-url")
# Images are saved only for an item without text (a screenshot, a copied picture),
# one format each, so a spreadsheet or document copy never renders a picture.
IMAGE_TYPES = ("public.png", "public.tiff", "public.jpeg")


def kept_types(types) -> list[str]:
    """Which of a pasteboard item's types to save."""
    have = {str(t) for t in types}
    keep = [t for t in TEXT_TYPES + LINK_TYPES if t in have]
    if not any(t in have for t in TEXT_TYPES):
        keep += [t for t in IMAGE_TYPES if t in have][:1]
    return keep


def snapshot(pb) -> list[dict]:
    """The common formats on the pasteboard (see kept_types): one
    {type: NSData} dict per item."""
    items = []
    for item in pb.pasteboardItems() or []:
        data = {}
        for kind in kept_types(item.types()):
            value = item.dataForType_(kind)
            if value is not None:
                data[kind] = value
        if data:
            items.append(data)
    return items


def write_items(pb, items: list[dict]) -> None:
    """Replace the pasteboard contents with a snapshot (empty = clear it)."""
    from AppKit import NSPasteboardItem

    pb.clearContents()
    objects = []
    for data in items:
        item = NSPasteboardItem.alloc().init()
        for kind, value in data.items():
            item.setData_forType_(value, kind)
        objects.append(item)
    if objects:
        pb.writeObjects_(objects)


def set_text(pb, text: str) -> int:
    """Put plain text on the pasteboard; returns its change count afterwards."""
    from AppKit import NSPasteboardTypeString

    pb.clearContents()
    pb.setString_forType_(text, NSPasteboardTypeString)
    return pb.changeCount()


class _Restore:
    """Puts `items` back after a delay, unless the clipboard changed since our
    paste (the user copied something) or a newer paste took over."""

    def __init__(self, pb, items: list[dict], ours: int, delay: float) -> None:
        self.pb, self.items, self.ours = pb, items, ours
        self.timer = threading.Timer(delay, self._run)
        self.timer.name = "whisperer-clipboard-restore"
        # Not a daemon: quitting right after a paste still restores the clipboard.

    def start(self) -> None:
        self.timer.start()

    def still_ours(self) -> bool:
        return self.pb.changeCount() == self.ours

    def _run(self) -> None:
        global _pending
        with _lock, _pool():
            if _pending is not self:
                return
            _pending = None
            if self.still_ours():
                write_items(self.pb, self.items)


def _take_pending() -> _Restore | None:
    """Cancel the scheduled restore and return it (call with _lock held)."""
    global _pending
    pending, _pending = _pending, None
    if pending is not None:
        pending.timer.cancel()
    return pending


# ---------------------------------------------------------------- public


def _set_clipboard_cli(text: str) -> None:
    cmd = ["pbcopy"] if sys.platform == "darwin" else ["xclip", "-selection", "clipboard"]
    subprocess.run(cmd, input=text.encode(), check=True)


def copy_to_clipboard(text: str) -> None:
    """Put text on the clipboard and leave it there."""
    if sys.platform != "darwin":
        _set_clipboard_cli(text)
        return
    with _lock, _pool():
        _take_pending()  # an explicit copy must not be undone by a paste's restore
        set_text(_board(), text)


def insert_text(text: str, method: str = "paste", *, restore_delay: float = RESTORE_DELAY) -> None:
    """Type or paste text into the focused field. Paste mode returns right after
    Cmd+V; the previous clipboard comes back `restore_delay` seconds later."""
    global _pending
    if not text:
        return
    if method == "type":
        _kb.type(text)
        return
    if sys.platform != "darwin":
        _set_clipboard_cli(text)
        _press_paste()
        return
    with _lock, _pool():
        pb = _board()
        pending = _take_pending()
        if pending is not None and pending.pb is pb and pending.still_ours():
            # Back-to-back pastes: the clipboard still holds our previous text,
            # so keep the user's original contents for the restore.
            previous = pending.items
        else:
            previous = snapshot(pb)
        ours = set_text(pb, text)
        _press_paste()
        _pending = _Restore(pb, previous, ours, restore_delay)
        _pending.start()
