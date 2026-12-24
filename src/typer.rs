//! Insert text into the currently focused text field.
//!
//! Paste mode puts the text on the clipboard, presses ⌘V and, a moment later on a timer, puts back
//! what was on the clipboard before: its common formats (text, rich text, HTML, links, files,
//! images), not just plain text. App-specific formats (e.g. Excel's own cell format) are not kept.
//! The caller doesn't wait for the restore, so the next dictation isn't held up by it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeString, NSPasteboardWriting};
use objc2_core_graphics::{CGEvent, CGEventFlags, CGEventTapLocation};
use objc2_foundation::{NSArray, NSData, NSString};

use crate::hotkey::typed;
use crate::util::{Timer, lock};

/// Time the target app gets to read the clipboard after ⌘V before the previous contents go back.
const RESTORE_DELAY: Duration = Duration::from_millis(300);

const KEY_RETURN: u16 = 0x24;
const KEY_TAB: u16 = 0x30;
const KEY_COMMAND: u16 = 0x37;

// ---------------------------------------------------------------- pasteboard

// What gets saved and put back after a paste. Apps often create clipboard data only when someone
// asks for it (a big Excel copy can offer a PDF and a bitmap of every cell), and the paste would
// wait while they do, so only common formats are kept.
const TEXT_TYPES: [&str; 3] = ["public.utf8-plain-text", "public.rtf", "public.html"];
const LINK_TYPES: [&str; 2] = ["public.url", "public.file-url"];
// Images are saved only for an item without text (a screenshot, a copied picture), one format
// each, so a spreadsheet or document copy never renders a picture.
const IMAGE_TYPES: [&str; 3] = ["public.png", "public.tiff", "public.jpeg"];

/// Which of a pasteboard item's types to save.
fn kept_types(types: &[String]) -> Vec<&'static str> {
    let has = |t: &&&str| types.iter().any(|x| x == **t);
    let mut keep: Vec<&str> = TEXT_TYPES.iter().chain(&LINK_TYPES).filter(has).copied().collect();
    if !TEXT_TYPES.iter().any(|t| has(&t)) {
        keep.extend(IMAGE_TYPES.iter().find(has));
    }
    keep
}

/// One pasteboard item: its data by type.
type Item = Vec<(&'static str, Vec<u8>)>;

fn snapshot(pb: &NSPasteboard) -> Vec<Item> {
    let Some(items) = pb.pasteboardItems() else { return vec![] };
    let save = |item: Retained<NSPasteboardItem>| -> Item {
        let types: Vec<String> = item.types().iter().map(|t| t.to_string()).collect();
        let data = |t: &'static str| Some((t, item.dataForType(&NSString::from_str(t))?.to_vec()));
        kept_types(&types).into_iter().filter_map(data).collect()
    };
    items.iter().map(save).filter(|item| !item.is_empty()).collect()
}

/// Replace the pasteboard contents with a snapshot (empty = clear it).
fn write_items(pb: &NSPasteboard, items: &[Item]) {
    pb.clearContents();
    let objects: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = items
        .iter()
        .map(|data| {
            let item = NSPasteboardItem::new();
            for (kind, bytes) in data {
                item.setData_forType(&NSData::with_bytes(bytes), &NSString::from_str(kind));
            }
            ProtocolObject::from_retained(item)
        })
        .collect();
    if !objects.is_empty() {
        pb.writeObjects(&NSArray::from_retained_slice(&objects));
    }
}

/// Put plain text on the pasteboard; its change count afterwards, or None if macOS refused.
fn set_text(pb: &NSPasteboard, text: &str) -> Option<isize> {
    pb.clearContents();
    pb.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString }).then(|| pb.changeCount())
}

// ---------------------------------------------------------------- inserting

/// The restore scheduled by the latest paste.
struct Pending {
    id: u64,
    items: Vec<Item>,
    /// The change count right after our paste: a different one means that someone copied something.
    ours: isize,
    due: Instant,
    timer: Timer,
}

#[derive(Default)]
struct Clipboard {
    pending: Option<Pending>,
    pastes: u64,
}

#[derive(Clone)]
pub struct Typer {
    /// A private pasteboard for tests; None = the system clipboard.
    board: Option<String>,
    press_paste: fn(),
    restore_delay: Duration,
    /// Also serialises clipboard access between pastes, copies and restores.
    clipboard: Arc<Mutex<Clipboard>>,
}

impl Default for Typer {
    fn default() -> Self {
        Typer { board: None, press_paste, restore_delay: RESTORE_DELAY, clipboard: Arc::default() }
    }
}

impl Typer {
    fn board(&self) -> Retained<NSPasteboard> {
        match &self.board {
            Some(name) => NSPasteboard::pasteboardWithName(&NSString::from_str(name)),
            None => NSPasteboard::generalPasteboard(),
        }
    }

    /// Put text on the clipboard and leave it there.
    pub fn copy(&self, text: &str) -> Result<(), String> {
        let mut clip = lock(&self.clipboard);
        if let Some(p) = clip.pending.take() {
            p.timer.cancel(); // an explicit copy must not be undone by a paste's restore
        }
        autoreleasepool(|_| set_text(&self.board(), text))
            .map(|_| ())
            .ok_or_else(|| "macOS refused the clipboard".into())
    }

    /// Type or paste text into the focused field. Paste mode returns right after ⌘V; the previous
    /// clipboard comes back a moment later.
    pub fn insert(&self, text: &str, method: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        if method == "type" {
            return type_text(text);
        }
        let mut clip = lock(&self.clipboard);
        autoreleasepool(|_| {
            let pb = self.board();
            let items = match clip.pending.take() {
                // Back-to-back pastes: the clipboard still holds our previous text, so keep the
                // user's original contents for the restore.
                Some(p) if p.ours == pb.changeCount() => {
                    p.timer.cancel();
                    p.items
                }
                other => {
                    if let Some(p) = other {
                        p.timer.cancel();
                    }
                    snapshot(&pb)
                }
            };
            let ours = set_text(&pb, text);
            if ours.is_some() {
                (self.press_paste)();
            }
            clip.pastes += 1;
            let id = clip.pastes;
            let this = self.clone();
            let timer = Timer::after(self.restore_delay, "whisperer-clipboard", move || this.restore(Some(id)));
            let refused = ours.is_none();
            let ours = ours.unwrap_or_else(|| pb.changeCount());
            clip.pending = Some(Pending { id, items, ours, due: Instant::now() + self.restore_delay, timer });
            if refused { Err("macOS refused the clipboard".into()) } else { Ok(()) }
        })
    }

    /// Put the saved contents back, unless the clipboard changed since our paste or (with `id`) a
    /// newer paste took over.
    fn restore(&self, id: Option<u64>) {
        let mut clip = lock(&self.clipboard);
        if id.is_some() && clip.pending.as_ref().map(|p| p.id) != id {
            return;
        }
        if let Some(p) = clip.pending.take() {
            autoreleasepool(|_| {
                let pb = self.board();
                if pb.changeCount() == p.ours {
                    write_items(&pb, &p.items);
                }
            });
        }
    }

    /// Wait for a scheduled restore, before the program exits.
    pub fn finish(&self) {
        let due = lock(&self.clipboard).pending.as_ref().map(|p| p.due);
        if let Some(due) = due {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            self.restore(None);
        }
    }
}

// ---------------------------------------------------------------- key presses

fn key(code: u16, down: bool, flags: CGEventFlags, text: Option<&str>) -> Result<(), String> {
    let event = CGEvent::new_keyboard_event(None, code, down).ok_or("macOS refused a key press")?;
    CGEvent::set_flags(Some(&event), flags); // not whatever the user happens to be holding down
    if let Some(text) = text {
        let units: Vec<u16> = text.encode_utf16().collect();
        unsafe { CGEvent::keyboard_set_unicode_string(Some(&event), units.len() as _, units.as_ptr()) };
    }
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    Ok(())
}

/// The key that types `text` in the current layout while `flags` are held.
fn code_for(text: &str, flags: CGEventFlags) -> Option<u16> {
    (0..128).find(|&code| {
        CGEvent::new_keyboard_event(None, code, true).is_some_and(|event| {
            CGEvent::set_flags(Some(&event), flags);
            typed(&event).as_deref() == Some(text)
        })
    })
}

fn press_paste() {
    const V: u16 = 0x09; // on QWERTY
    let command = CGEventFlags::MaskCommand;
    let v = code_for("v", command).or_else(|| code_for("v", CGEventFlags(0))).unwrap_or(V);
    let _ = key(KEY_COMMAND, true, command, None)
        .and_then(|()| key(v, true, command, None))
        .and_then(|()| key(v, false, command, None))
        .and_then(|()| key(KEY_COMMAND, false, CGEventFlags(0), None));
}

fn type_text(text: &str) -> Result<(), String> {
    let none = CGEventFlags(0);
    for c in text.chars() {
        let mut buf = [0; 4];
        let (code, text) = match c {
            '\n' | '\r' => (KEY_RETURN, None),
            '\t' => (KEY_TAB, None),
            _ => {
                let s = &*c.encode_utf8(&mut buf);
                (code_for(s, none).unwrap_or(0), Some(s))
            }
        };
        key(code, true, none, text)?;
        key(code, false, none, text)?;
        std::thread::sleep(Duration::from_millis(1)); // apps drop events that come all at once
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On a pasteboard of its own, and without pressing ⌘V.
    fn typer(name: &str, delay_ms: u64) -> (Typer, Retained<NSPasteboard>) {
        let name = format!("whisperer-test-{}-{name}", std::process::id());
        let t = Typer {
            board: Some(name),
            press_paste: || {},
            restore_delay: Duration::from_millis(delay_ms),
            clipboard: Arc::default(),
        };
        let pb = t.board();
        (t, pb)
    }

    fn put(pb: &NSPasteboard, data: &[(&'static str, &[u8])]) {
        write_items(pb, &[data.iter().map(|(t, d)| (*t, d.to_vec())).collect()]);
    }

    fn text_on(pb: &NSPasteboard) -> Option<String> {
        pb.stringForType(unsafe { NSPasteboardTypeString }).map(|s| s.to_string())
    }

    fn data_on(pb: &NSPasteboard, kind: &str) -> Option<Vec<u8>> {
        pb.dataForType(&NSString::from_str(kind)).map(|d| d.to_vec())
    }

    #[test]
    fn paste_returns_at_once_and_the_common_formats_come_back() {
        let (t, pb) = typer("formats", 30);
        put(
            &pb,
            &[
                ("public.utf8-plain-text", b"original"),
                ("public.rtf", b"{\\rtf1 original}"),
                ("com.example.private", b"\0x"),
            ],
        );
        t.insert("dictated ä🎙", "paste").unwrap();
        assert_eq!(text_on(&pb).as_deref(), Some("dictated ä🎙"));
        t.finish();
        assert_eq!(text_on(&pb).as_deref(), Some("original"));
        assert_eq!(data_on(&pb, "public.rtf").unwrap(), b"{\\rtf1 original}");
        assert_eq!(data_on(&pb, "com.example.private"), None);
    }

    #[test]
    fn a_picture_is_kept_in_one_format_and_only_without_text() {
        let (t, pb) = typer("picture", 1);
        put(&pb, &[("public.tiff", b"tiff"), ("public.png", b"png")]);
        t.insert("dictated", "paste").unwrap();
        t.finish();
        assert_eq!(snapshot(&pb), [vec![("public.png", b"png".to_vec())]]);
        let kept = |types: &[&str]| kept_types(&types.iter().map(|t| t.to_string()).collect::<Vec<_>>());
        assert_eq!(
            kept(&["public.tiff", "public.html", "com.adobe.pdf", "public.utf8-plain-text"]),
            ["public.utf8-plain-text", "public.html"]
        );
        assert_eq!(kept(&["public.file-url", "public.tiff"]), ["public.file-url", "public.tiff"]);
    }

    #[test]
    fn back_to_back_pastes_restore_what_the_user_had() {
        let (t, pb) = typer("twice", 30);
        put(&pb, &[("public.utf8-plain-text", b"original")]);
        t.insert("first", "paste").unwrap();
        t.insert("second", "paste").unwrap();
        assert_eq!(text_on(&pb).as_deref(), Some("second"));
        t.finish();
        assert_eq!(text_on(&pb).as_deref(), Some("original"));
    }

    #[test]
    fn something_copied_meanwhile_is_left_alone() {
        let (t, pb) = typer("copied", 1);
        put(&pb, &[("public.utf8-plain-text", b"original")]);
        t.insert("dictated", "paste").unwrap();
        put(&pb, &[("public.utf8-plain-text", b"copied by the user")]);
        t.finish();
        assert_eq!(text_on(&pb).as_deref(), Some("copied by the user"));
        t.insert("dictated", "paste").unwrap();
        t.copy("keep me").unwrap();
        t.finish();
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(text_on(&pb).as_deref(), Some("keep me"));
    }

    #[test]
    fn an_empty_clipboard_comes_back_empty() {
        let (t, pb) = typer("empty", 1);
        pb.clearContents();
        t.insert("dictated", "paste").unwrap();
        t.finish();
        assert_eq!(pb.pasteboardItems().map_or(0, |i| i.len()), 0);
    }
}
