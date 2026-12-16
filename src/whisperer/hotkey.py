"""Global hotkey listener supporting press/release of a key combination.

On macOS, CoreGraphics can drop key-up events during Secure Input (password
fields, screen lock, sleep), and fast presses / macros can release modifiers
before Python handles the key-down. Reading each CGEvent's own modifier flags
(`CGEventGetFlags`) fixes both without racing live hardware state and keeps
the event tap listen-only.
"""

from __future__ import annotations

import logging
import sys
from typing import Callable

from pynput import keyboard

# CoreGraphics modifier bitmasks (IOKit/hidsystem/IOLLEvent.h / CGEventTypes.h).
_MODIFIER_MASKS: tuple[tuple[keyboard.Key, int], ...] = (
    (keyboard.Key.shift, 0x00020000),  # kCGEventFlagMaskShift
    (keyboard.Key.ctrl, 0x00040000),   # kCGEventFlagMaskControl
    (keyboard.Key.alt, 0x00080000),    # kCGEventFlagMaskAlternate
    (keyboard.Key.cmd, 0x00100000),    # kCGEventFlagMaskCommand
)
_MODIFIERS = frozenset(k for k, _ in _MODIFIER_MASKS)


def _flags_to_modifiers(flags: int) -> set[keyboard.Key]:
    return {key for key, mask in _MODIFIER_MASKS if flags & mask}


def _make_listener(on_press, on_release):
    """Create a listen-only keyboard.Listener. On macOS, capture each CGEvent's
    own modifier flags before pynput dispatches on_press / on_release."""
    if sys.platform != "darwin":
        return keyboard.Listener(on_press=on_press, on_release=on_release)
    import Quartz

    class _FlagListener(keyboard.Listener):
        event_flags: int | None = None

        def _handle_message(self, _proxy, event_type, event, _refcon, injected):
            self.event_flags = int(Quartz.CGEventGetFlags(event))
            try:
                return super()._handle_message(_proxy, event_type, event, _refcon, injected)
            finally:
                self.event_flags = None

    return _FlagListener(on_press=on_press, on_release=on_release)


class ComboListener:
    """Calls on_activate when the combo is pressed with exact modifiers,
    and on_deactivate when any key in the combo is released afterwards."""

    def __init__(
        self,
        spec: str,
        on_activate: Callable[[], None],
        on_deactivate: Callable[[], None] | None = None,
        *,
        event_modifiers: Callable[[], set[keyboard.Key] | None] | None = None,
    ) -> None:
        self.keys = set(keyboard.HotKey.parse(spec))
        self._req_mods = self.keys & _MODIFIERS
        self._req_keys = self.keys - _MODIFIERS
        self._tracked = self.keys | _MODIFIERS
        self.on_activate = on_activate
        self.on_deactivate = on_deactivate
        self._event_modifiers = event_modifiers
        self._pressed: set = set()
        self._active = False
        self._listener = _make_listener(on_press=self._press, on_release=self._release)

    def _current_event_modifiers(self) -> set[keyboard.Key] | None:
        """Modifier keys held at the instant the current event occurred, or None."""
        if self._event_modifiers is not None:
            return self._event_modifiers()
        flags = getattr(self._listener, "event_flags", None)
        if flags is not None:
            return _flags_to_modifiers(flags)
        return None

    def _sync_modifiers(self, *, pressed=None, released=None) -> None:
        """Replace tracked modifier state with the event's own modifier flags so
        dropped key-ups can't stick and fast presses aren't missed."""
        mods = self._current_event_modifiers()
        if mods is None:
            return
        self._pressed -= _MODIFIERS
        self._pressed |= mods
        if pressed in _MODIFIERS:
            self._pressed.add(pressed)
        if released in _MODIFIERS:
            self._pressed.discard(released)

    def _press(self, key) -> None:
        k = self._listener.canonical(key)
        self._sync_modifiers(pressed=k)
        # If the combo was left active after dropped key-ups (e.g. sleep/lock),
        # reset before evaluating the new press.
        if self._active and not (self._req_mods <= self._pressed):
            self._active = False
            self._pressed -= self._req_keys
            if self.on_deactivate:
                self._run(self.on_deactivate)
        if k in self._tracked:
            self._pressed.add(k)
        held_mods = self._pressed & _MODIFIERS
        # Trigger when a required non-modifier key is pressed (or a modifier for modifier-only combos)
        # so a dropped key-up on a regular key cannot fire when modifiers are pressed later.
        trigger = (k in self._req_keys) if self._req_keys else (k in self._req_mods)
        if not self._active and trigger and held_mods == self._req_mods and self._req_keys <= self._pressed:
            self._active = True
            self._run(self.on_activate)

    def _release(self, key) -> None:
        k = self._listener.canonical(key)
        self._pressed.discard(k)
        self._sync_modifiers(released=k)
        if self._active and (k in self.keys or not (self._req_mods <= self._pressed)):
            self._active = False
            if self.on_deactivate:
                self._run(self.on_deactivate)

    @staticmethod
    def _run(callback: Callable[[], None]) -> None:
        # pynput stops the listener for good when a callback raises: one bad
        # press would kill the hotkey until restart.
        try:
            callback()
        except Exception:
            logging.getLogger(__name__).exception("hotkey callback failed")

    def start(self) -> None:
        self._listener.start()

    def join(self) -> None:
        self._listener.join()

    def stop(self) -> None:
        self._listener.stop()
