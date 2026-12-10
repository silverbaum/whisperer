"""Global hotkey listener supporting press/release of a key combination."""

from __future__ import annotations

import logging
from typing import Callable

from pynput import keyboard


class ComboListener:
    """Calls on_activate when every key in the combo is down, on_deactivate
    when any of them is released afterwards."""

    def __init__(
        self,
        spec: str,
        on_activate: Callable[[], None],
        on_deactivate: Callable[[], None] | None = None,
    ) -> None:
        self.keys = set(keyboard.HotKey.parse(spec))
        self.on_activate = on_activate
        self.on_deactivate = on_deactivate
        self._pressed: set = set()
        self._active = False
        self._listener = keyboard.Listener(on_press=self._press, on_release=self._release)

    def _press(self, key) -> None:
        k = self._listener.canonical(key)
        self._pressed.add(k)
        if not self._active and self.keys <= self._pressed:
            self._active = True
            self._run(self.on_activate)

    def _release(self, key) -> None:
        k = self._listener.canonical(key)
        if self._active and k in self.keys:
            self._active = False
            if self.on_deactivate:
                self._run(self.on_deactivate)
        self._pressed.discard(k)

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
