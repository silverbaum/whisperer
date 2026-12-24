//! Global hotkey: press and release of a key combination, seen by a listen-only event tap.
//!
//! Every event's own modifier flags decide which modifiers are held, not the key-ups seen so far:
//! macOS drops key-ups during Secure Input (password fields, screen lock, sleep), and fast presses
//! or macros can release modifiers before we get to the key.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use objc2_app_kit::NSEvent;
use objc2_core_foundation::{CFMachPort, CFRetained, CFRunLoop, kCFRunLoopDefaultMode};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy,
    CGEventType,
};

use crate::engine::{Callback, Listener};
use crate::util::lock;

// ---------------------------------------------------------------- keys

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Modifier {
    Shift,
    Ctrl,
    Alt,
    Cmd,
}

const MODIFIER_FLAGS: [(Modifier, CGEventFlags); 4] = [
    (Modifier::Shift, CGEventFlags::MaskShift),
    (Modifier::Ctrl, CGEventFlags::MaskControl),
    (Modifier::Alt, CGEventFlags::MaskAlternate),
    (Modifier::Cmd, CGEventFlags::MaskCommand),
];

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Modifier(Modifier),
    /// A lowercase character
    Char(String),
    /// A virtual key code
    Code(u16),
    Media(u16),
}

pub const CAPS_LOCK: u16 = 0x39;

/// Virtual key codes of named keys, as in config.toml's `hotkey` (pynput's names).
const NAMED: [(&str, u16); 44] = [
    ("backspace", 0x33),
    ("caps_lock", CAPS_LOCK),
    ("delete", 0x75),
    ("down", 0x7D),
    ("end", 0x77),
    ("enter", 0x24),
    ("esc", 0x35),
    ("f1", 0x7A),
    ("f2", 0x78),
    ("f3", 0x63),
    ("f4", 0x76),
    ("f5", 0x60),
    ("f6", 0x61),
    ("f7", 0x62),
    ("f8", 0x64),
    ("f9", 0x65),
    ("f10", 0x6D),
    ("f11", 0x67),
    ("f12", 0x6F),
    ("f13", 0x69),
    ("f14", 0x6B),
    ("f15", 0x71),
    ("f16", 0x6A),
    ("f17", 0x40),
    ("f18", 0x4F),
    ("f19", 0x50),
    ("f20", 0x5A),
    ("home", 0x73),
    ("left", 0x7B),
    ("page_down", 0x79),
    ("page_up", 0x74),
    ("right", 0x7C),
    ("space", 0x31),
    ("tab", 0x30),
    ("up", 0x7E),
    // One particular modifier key; the plain names mean either side.
    ("shift_l", 0x38),
    ("shift_r", 0x3C),
    ("ctrl_l", 0x3B),
    ("ctrl_r", 0x3E),
    ("alt_l", 0x3A),
    ("alt_r", 0x3D),
    ("alt_gr", 0x3D),
    ("cmd_l", 0x37),
    ("cmd_r", 0x36),
];

const MEDIA: [(&str, u16); 7] = [
    ("media_play_pause", 16),
    ("media_volume_mute", 7),
    ("media_volume_down", 1),
    ("media_volume_up", 0),
    ("media_previous", 18),
    ("media_next", 17),
    ("media_eject", 14),
];

/// The modifier a key code belongs to.
fn modifier_of(code: u16) -> Option<Modifier> {
    Some(match code {
        0x38 | 0x3C => Modifier::Shift,
        0x3B | 0x3E => Modifier::Ctrl,
        0x3A | 0x3D => Modifier::Alt,
        0x37 | 0x36 => Modifier::Cmd,
        _ => return None,
    })
}

/// A parsed combination such as `<cmd>+<shift>+<space>`, `<ctrl>+d` or `<f13>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Combo {
    modifiers: BTreeSet<Modifier>,
    keys: BTreeSet<Key>,
}

impl Combo {
    pub fn parse(spec: &str) -> Result<Combo, String> {
        let bad = |part: &str| format!("invalid hotkey '{spec}': don't know the key '{part}'");
        let mut combo = Combo { modifiers: BTreeSet::new(), keys: BTreeSet::new() };
        for part in split(spec).ok_or_else(|| format!("invalid hotkey '{spec}'"))? {
            let mut chars = part.chars();
            let new = match (chars.next(), chars.next()) {
                (Some(c), None) => combo.keys.insert(Key::Char(c.to_lowercase().collect())),
                (Some('<'), Some(_)) if part.ends_with('>') => {
                    let name = part[1..part.len() - 1].to_lowercase();
                    let code = |keys: &[(&str, u16)]| keys.iter().find(|(n, _)| *n == name).map(|(_, c)| *c);
                    match name.as_str() {
                        "shift" => combo.modifiers.insert(Modifier::Shift),
                        "ctrl" => combo.modifiers.insert(Modifier::Ctrl),
                        "alt" => combo.modifiers.insert(Modifier::Alt),
                        "cmd" => combo.modifiers.insert(Modifier::Cmd),
                        _ => {
                            if let Some(media) = code(&MEDIA) {
                                combo.keys.insert(Key::Media(media))
                            } else {
                                let code = code(&NAMED).or_else(|| name.parse().ok()).ok_or_else(|| bad(part))?;
                                // The right ⌘ alone also sets the ⌘ flag, so it has to be expected.
                                combo.modifiers.extend(modifier_of(code));
                                combo.keys.insert(Key::Code(code))
                            }
                        }
                    }
                }
                _ => return Err(bad(part)),
            };
            if !new {
                return Err(format!("invalid hotkey '{spec}': '{part}' is there twice"));
            }
        }
        Ok(combo)
    }
}

/// The parts between plus signs; a plus sign that starts a part is the key itself (`<ctrl>++`).
fn split(spec: &str) -> Option<Vec<&str>> {
    let mut parts = vec![];
    let mut start = 0;
    for (i, _) in spec.match_indices('+') {
        if i != start && i > start {
            parts.push(&spec[start..i]);
            start = i + 1;
        }
    }
    parts.push(spec.get(start..).filter(|p| !p.is_empty())?);
    Some(parts)
}

// ---------------------------------------------------------------- matching

struct KeyEvent {
    press: bool,
    /// Every way a combination may name this key.
    keys: Vec<Key>,
    /// Modifiers held at the instant of the event, by its own flags.
    held: BTreeSet<Modifier>,
}

#[derive(Debug, PartialEq, Eq)]
enum Fired {
    Activate,
    Deactivate,
}

struct Matcher {
    combo: Combo,
    /// Keys of the combination that are down.
    down: BTreeSet<Key>,
    active: bool,
}

impl Matcher {
    fn new(combo: Combo) -> Self {
        Matcher { combo, down: BTreeSet::new(), active: false }
    }

    fn handle(&mut self, event: KeyEvent) -> Vec<Fired> {
        let mut fired = vec![];
        let own_modifier = event.keys.iter().find_map(|k| if let Key::Modifier(m) = k { Some(*m) } else { None });
        let mut held = event.held;
        if let Some(m) = own_modifier {
            if event.press {
                held.insert(m)
            } else {
                held.remove(&m)
            };
        }
        let ours: Vec<Key> = event.keys.into_iter().filter(|k| self.combo.keys.contains(k)).collect();
        let modifier_is_ours = own_modifier.is_some_and(|m| self.combo.modifiers.contains(&m));
        let modifiers_held = self.combo.modifiers.is_subset(&held);

        if !event.press {
            self.down.retain(|k| !ours.contains(k));
            if self.active && (!ours.is_empty() || modifier_is_ours || !modifiers_held) {
                self.active = false;
                fired.push(Fired::Deactivate);
            }
            return fired;
        }
        // Left active by key-ups that never came (sleep, lock screen): start over.
        if self.active && !modifiers_held {
            self.active = false;
            self.down.clear();
            fired.push(Fired::Deactivate);
        }
        // Only the combination's own key triggers it (a modifier when it has nothing else), so a
        // lost key-up can't make it fire when the modifiers are pressed later.
        let trigger = if self.combo.keys.is_empty() { modifier_is_ours } else { !ours.is_empty() };
        self.down.extend(ours);
        if !self.active && trigger && held == self.combo.modifiers && self.combo.keys.is_subset(&self.down) {
            self.active = true;
            fired.push(Fired::Activate);
        }
        fired
    }
}

// ---------------------------------------------------------------- the event tap

const NS_SYSTEM_DEFINED: u32 = 14;
const MEDIA_KEYS_SUBTYPE: i16 = 8;

struct Tap {
    matcher: Mutex<Matcher>,
    on_activate: Callback,
    on_deactivate: Option<Callback>,
    /// Set once created, so the callback can switch it back on.
    port: Mutex<Option<Port>>,
}

struct Port(CFRetained<CFMachPort>);
// CGEventTapEnable may be called from any thread.
unsafe impl Send for Port {}

struct Loop(CFRetained<CFRunLoop>);
// CFRunLoopStop is documented to be thread-safe.
unsafe impl Send for Loop {}
unsafe impl Sync for Loop {}

struct TapListener {
    run_loop: Option<Loop>,
    running: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Listener for TapListener {
    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(l) = &self.run_loop {
            l.0.stop();
        }
    }
    fn alive(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

/// Call `on_activate` when the combination is pressed with exactly its modifiers, and
/// `on_deactivate` when any of its keys is released afterwards. The callbacks run on the tap's
/// thread and must return at once. Err when the combination can't be parsed; without permission
/// the listener is returned dead (`alive()` is false).
pub fn listen(spec: &str, on_activate: Callback, on_deactivate: Option<Callback>) -> Result<Box<dyn Listener>, String> {
    let matcher = Mutex::new(Matcher::new(Combo::parse(spec)?));
    let tap = Tap { matcher, on_activate, on_deactivate, port: Mutex::new(None) };
    let (stop, running) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (ready, started) = mpsc::channel();
    let (stop_flag, running_flag) = (stop.clone(), running.clone());
    let thread = move || {
        run_tap(Box::new(tap), &stop_flag, |run_loop| {
            running_flag.store(true, Ordering::Release);
            let _ = ready.send(Loop(run_loop));
        });
        running_flag.store(false, Ordering::Release);
    };
    std::thread::Builder::new().name("whisperer-hotkey".into()).spawn(thread).map_err(|e| e.to_string())?;
    // The channel closes without a run loop when there is no permission.
    let run_loop = started.recv_timeout(Duration::from_secs(5)).ok();
    Ok(Box::new(TapListener { run_loop, running, stop }))
}

// The tap's callback holds a pointer to the box's content.
#[allow(clippy::boxed_local)]
fn run_tap(tap: Box<Tap>, stop: &AtomicBool, ready: impl FnOnce(CFRetained<CFRunLoop>)) {
    let bit = |t: u32| 1u64 << t;
    let events = bit(CGEventType::KeyDown.0)
        | bit(CGEventType::KeyUp.0)
        | bit(CGEventType::FlagsChanged.0)
        | bit(NS_SYSTEM_DEFINED);
    let user = &raw const *tap as *mut c_void;
    let port = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::ListenOnly,
            events,
            Some(on_event),
            user,
        )
    };
    let (Some(port), Some(run_loop)) = (port, CFRunLoop::current()) else { return };
    let Some(source) = CFMachPort::new_run_loop_source(None, Some(&port), 0) else { return };
    let mode = unsafe { kCFRunLoopDefaultMode };
    run_loop.add_source(Some(&source), mode);
    CGEvent::tap_enable(&port, true);
    *lock(&tap.port) = Some(Port(port.clone()));
    ready(run_loop);
    while !stop.load(Ordering::Acquire) {
        CFRunLoop::run_in_mode(mode, 1.0, false);
    }
    CGEvent::tap_enable(&port, false);
    port.invalidate(); // no callback after this, so `tap` can go
}

unsafe extern "C-unwind" fn on_event(
    _: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    user: *mut c_void,
) -> *mut CGEvent {
    let tap = unsafe { &*(user as *const Tap) };
    if kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput {
        // macOS switches off a tap it thinks is slow; without this the hotkey would stay dead.
        if let Some(port) = &*lock(&tap.port) {
            CGEvent::tap_enable(&port.0, true);
        }
        return event.as_ptr();
    }
    // One bad key press must not kill the hotkey, nor unwind into CoreGraphics.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        objc2::rc::autoreleasepool(|_| {
            for event in translate(kind, unsafe { event.as_ref() }) {
                let fired = lock(&tap.matcher).handle(event);
                for f in fired {
                    match f {
                        Fired::Activate => (tap.on_activate)(),
                        Fired::Deactivate => {
                            if let Some(f) = &tap.on_deactivate {
                                f()
                            }
                        }
                    }
                }
            }
        })
    }));
    event.as_ptr()
}

fn translate(kind: CGEventType, event: &CGEvent) -> Vec<KeyEvent> {
    let flags = CGEvent::flags(Some(event));
    let held: BTreeSet<Modifier> = MODIFIER_FLAGS.iter().filter(|(_, f)| flags.contains(*f)).map(|(m, _)| *m).collect();
    let key_event = |press, keys| KeyEvent { press, keys, held: held.clone() };
    if kind.0 == NS_SYSTEM_DEFINED {
        let Some(e) = NSEvent::eventWithCGEvent(event).filter(|e| e.subtype().0 == MEDIA_KEYS_SUBTYPE) else {
            return vec![];
        };
        let data = e.data1();
        return vec![key_event((data & 0xFF00) >> 8 == 0x0A, vec![Key::Media((data >> 16) as u16)])];
    }
    let code = CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode) as u16;
    if kind == CGEventType::FlagsChanged {
        if code == CAPS_LOCK {
            // There is only one event when it is toggled.
            return vec![key_event(true, vec![Key::Code(code)]), key_event(false, vec![Key::Code(code)])];
        }
        let Some(m) = modifier_of(code) else { return vec![] };
        return vec![key_event(held.contains(&m), vec![Key::Modifier(m), Key::Code(code)])];
    }
    // What the key types with the modifiers held, and without: ⌥D types "∂" and ⌃D a control
    // character, but both are "d" with a modifier.
    let characters = [typed(event), unmodified(code)].into_iter().flatten().map(|t| Key::Char(t.to_lowercase()));
    vec![key_event(kind == CGEventType::KeyDown, std::iter::once(Key::Code(code)).chain(characters).collect())]
}

/// The characters a keyboard event types, in the user's layout.
pub fn typed(event: &CGEvent) -> Option<String> {
    let mut buf = [0u16; 8];
    let mut len = 0;
    unsafe { CGEvent::keyboard_get_unicode_string(Some(event), buf.len() as _, &mut len, buf.as_mut_ptr()) };
    let text = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    (!text.is_empty()).then_some(text)
}

/// Load the keyboard layout. macOS only does that on the main thread; until then `typed` finds
/// nothing for events made on other threads. Call it before starting any.
pub fn prepare() {
    unmodified(0);
}

fn unmodified(code: u16) -> Option<String> {
    let event = CGEvent::new_keyboard_event(None, code, true)?;
    CGEvent::set_flags(Some(&event), CGEventFlags(0));
    typed(&event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Fired::*;
    use Modifier::*;

    fn press(m: &mut Matcher, keys: &[Key], held: &[Modifier]) -> Vec<Fired> {
        m.handle(KeyEvent { press: true, keys: keys.to_vec(), held: held.iter().copied().collect() })
    }
    fn release(m: &mut Matcher, keys: &[Key], held: &[Modifier]) -> Vec<Fired> {
        m.handle(KeyEvent { press: false, keys: keys.to_vec(), held: held.iter().copied().collect() })
    }
    fn matcher(spec: &str) -> Matcher {
        Matcher::new(Combo::parse(spec).unwrap())
    }
    const SPACE: Key = Key::Code(0x31);

    #[test]
    fn combinations_are_parsed_like_pynput_does() {
        let combo = |m: &[Modifier], k: &[Key]| Combo {
            modifiers: m.iter().copied().collect(),
            keys: k.iter().cloned().collect(),
        };
        assert_eq!(Combo::parse("<ctrl>+<alt>+<space>"), Ok(combo(&[Ctrl, Alt], &[SPACE])));
        assert_eq!(Combo::parse("<CMD>+D"), Ok(combo(&[Cmd], &[Key::Char("d".into())])));
        assert_eq!(Combo::parse("<ctrl>++"), Ok(combo(&[Ctrl], &[Key::Char("+".into())])));
        assert_eq!(Combo::parse("<f13>"), Ok(combo(&[], &[Key::Code(0x69)])));
        assert_eq!(Combo::parse("<105>"), Combo::parse("<f13>"));
        assert_eq!(Combo::parse("<cmd>+<shift>"), Ok(combo(&[Cmd, Shift], &[])));
        assert_eq!(Combo::parse("ä"), Ok(combo(&[], &[Key::Char("ä".into())])));
        for bad in ["", "<ctrl>+", "ctrl+a", "<nope>", "<ctrl>+<ctrl>", "a+A", "<>"] {
            assert!(Combo::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn it_fires_only_with_exactly_its_modifiers() {
        let mut m = matcher("<ctrl>+<alt>+<space>");
        assert_eq!(press(&mut m, &[SPACE], &[Ctrl]), []);
        release(&mut m, &[SPACE], &[Ctrl]);
        assert_eq!(press(&mut m, &[SPACE], &[Ctrl, Alt, Shift]), []);
        release(&mut m, &[SPACE], &[Ctrl, Alt, Shift]);
        assert_eq!(press(&mut m, &[SPACE], &[Ctrl, Alt]), [Activate]);
        assert_eq!(press(&mut m, &[SPACE], &[Ctrl, Alt]), [], "key repeat");
        assert_eq!(release(&mut m, &[SPACE], &[Ctrl, Alt]), [Deactivate]);
    }

    #[test]
    fn a_lost_key_up_neither_sticks_nor_fires_later() {
        let mut m = matcher("<ctrl>+<alt>+<space>");
        press(&mut m, &[SPACE], &[Ctrl, Alt]);
        // Every key-up was lost (sleep). Typing a plain space ends it and doesn't start it.
        assert_eq!(press(&mut m, &[SPACE], &[]), [Deactivate]);
        // The space's key-up is lost too; the modifiers alone must not fire.
        assert_eq!(press(&mut m, &[Key::Modifier(Ctrl), Key::Code(0x3B)], &[Ctrl]), []);
        assert_eq!(press(&mut m, &[Key::Modifier(Alt), Key::Code(0x3A)], &[Ctrl, Alt]), []);
        assert_eq!(press(&mut m, &[SPACE], &[Ctrl, Alt]), [Activate]);
    }

    #[test]
    fn letting_go_of_any_key_ends_it() {
        let mut m = matcher("<ctrl>+<alt>+<space>");
        press(&mut m, &[SPACE], &[Ctrl, Alt]);
        assert_eq!(release(&mut m, &[Key::Modifier(Alt), Key::Code(0x3A)], &[Ctrl]), [Deactivate]);
        assert_eq!(release(&mut m, &[SPACE], &[Ctrl]), []);
    }

    #[test]
    fn modifiers_alone_and_one_sided_modifiers_work() {
        let (left, right) = ([Key::Modifier(Cmd), Key::Code(0x37)], [Key::Modifier(Cmd), Key::Code(0x36)]);
        let mut m = matcher("<cmd>+<shift>");
        assert_eq!(press(&mut m, &left, &[Cmd]), []);
        assert_eq!(press(&mut m, &[Key::Modifier(Shift), Key::Code(0x38)], &[Cmd, Shift]), [Activate]);
        let mut m = matcher("<cmd_r>");
        assert_eq!(press(&mut m, &left, &[Cmd]), []);
        release(&mut m, &left, &[]);
        assert_eq!(press(&mut m, &right, &[Cmd]), [Activate]);
        assert_eq!(release(&mut m, &right, &[]), [Deactivate]);
    }

    #[test]
    fn events_carry_their_modifiers_and_every_name_of_the_key() {
        // Built, never posted. What a key types without modifiers needs the main thread (`prepare`).
        let event = CGEvent::new_keyboard_event(None, 0x02, true).unwrap();
        CGEvent::set_flags(Some(&event), CGEventFlags::MaskAlternate);
        let text: Vec<u16> = "Å".encode_utf16().collect();
        unsafe { CGEvent::keyboard_set_unicode_string(Some(&event), 1, text.as_ptr()) };
        let [event] = translate(CGEventType::KeyDown, &event).try_into().ok().unwrap();
        assert!(event.press && event.held == BTreeSet::from([Alt]));
        assert_eq!(event.keys[..2], [Key::Code(0x02), Key::Char("å".into())]);

        let event = CGEvent::new_keyboard_event(None, 0x36, true).unwrap();
        CGEvent::set_flags(Some(&event), CGEventFlags::MaskCommand);
        let [event] = translate(CGEventType::FlagsChanged, &event).try_into().ok().unwrap();
        assert!(event.press);
        assert_eq!(event.keys, [Key::Modifier(Cmd), Key::Code(0x36)]);
    }
}
