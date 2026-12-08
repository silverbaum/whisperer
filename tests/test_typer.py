"""Paste mode: the previous clipboard (all types) comes back after the paste,
on a timer, without clobbering anything the user copied in the meantime.
conftest gives each test a private pasteboard and a no-op Cmd+V."""

import sys

import pytest

from whisperer import typer

pytestmark = pytest.mark.skipif(sys.platform != "darwin", reason="NSPasteboard is macOS only")

PRIVATE = "com.example.whisperer-test"


def board():
    return typer._board()


def text_on(pb):
    from AppKit import NSPasteboardTypeString
    return pb.stringForType_(NSPasteboardTypeString)


def nsdata(raw: bytes):
    from AppKit import NSData
    return NSData.dataWithBytes_length_(raw, len(raw))


def put(pb, text=None, **types):
    """Put one item on the pasteboard: plain text plus {uti: bytes} extras."""
    pb.clearContents()
    if text is not None:
        typer.set_text(pb, text)
    for kind, raw in types.items():
        pb.setData_forType_(nsdata(raw), kind)


def types_on(pb):
    return {str(t) for item in pb.pasteboardItems() or [] for t in item.types()}


def wait_restore():
    pending = typer._pending
    if pending is not None:
        pending.timer.join(2)


def test_paste_returns_before_restore_and_restores_every_type(monkeypatch):
    pb = board()
    put(pb, "original", **{"public.rtf": b"{\\rtf1 original}", PRIVATE: b"\x00\x01binary"})
    pasted = []
    monkeypatch.setattr(typer, "_press_paste", lambda: pasted.append(text_on(pb)))
    typer.insert_text("dictated", restore_delay=0.2)
    assert pasted == ["dictated"]
    assert text_on(pb) == "dictated"  # returned before the restore ran
    wait_restore()
    assert text_on(pb) == "original"
    assert bytes(pb.dataForType_("public.rtf")) == b"{\\rtf1 original}"
    assert PRIVATE not in types_on(pb)  # app-specific formats are not kept


def test_screenshot_is_restored_as_one_image_format():
    pb = board()
    put(pb, **{"public.png": b"png bytes", "public.tiff": b"tiff bytes"})
    typer.insert_text("dictated", restore_delay=0.05)
    wait_restore()
    assert types_on(pb) == {"public.png"}
    assert bytes(pb.dataForType_("public.png")) == b"png bytes"


def test_images_are_skipped_when_the_item_has_text():
    """A spreadsheet or document copy also offers a picture of itself; asking for it
    makes the source app render it before the paste can happen."""
    assert typer.kept_types(["public.utf8-plain-text", "public.html", "public.tiff",
                             "com.adobe.pdf", PRIVATE]) == ["public.utf8-plain-text", "public.html"]
    assert typer.kept_types(["public.file-url", "public.tiff"]) == ["public.file-url", "public.tiff"]


def test_back_to_back_pastes_restore_the_users_clipboard():
    pb = board()
    put(pb, "original")
    typer.insert_text("first", restore_delay=5)
    typer.insert_text("second", restore_delay=0.05)
    assert text_on(pb) == "second"
    wait_restore()
    assert text_on(pb) == "original"


def test_copy_during_the_delay_is_not_overwritten():
    pb = board()
    put(pb, "original")
    typer.insert_text("dictated", restore_delay=0.1)
    put(pb, "copied by the user")
    wait_restore()
    assert text_on(pb) == "copied by the user"


def test_copy_to_clipboard_cancels_a_pending_restore():
    pb = board()
    put(pb, "original")
    typer.insert_text("dictated", restore_delay=0.1)
    pending = typer._pending
    typer.copy_to_clipboard("keep me")
    pending.timer.join(1)
    assert text_on(pb) == "keep me"
    assert typer._pending is None


def test_empty_clipboard_is_restored_empty():
    pb = board()
    pb.clearContents()
    typer.insert_text("dictated", restore_delay=0.05)
    wait_restore()
    assert not pb.pasteboardItems()
