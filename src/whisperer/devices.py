"""Audio input device listing, selection and resolution.

Devices are remembered by name, not index: indices shift when devices are
plugged in or removed.
"""

from __future__ import annotations

from dataclasses import dataclass

import sounddevice as sd


@dataclass
class InputDevice:
    index: int
    name: str
    channels: int
    is_default: bool


_stuck = False  # a CoreAudio call hung; PortAudio must not be reset or shut down


def mark_stuck() -> None:
    """Called when a stream got stuck inside CoreAudio. Re-scanning devices and
    sounddevice's exit handler both stop open streams (Pa_Terminate), which
    would hang on the stuck one: skip them from now on."""
    global _stuck
    _stuck = True
    import atexit
    atexit.unregister(sd._exit_handler)


def _refresh() -> None:
    """Re-scan devices so hot-plugged ones (AirPods, USB mics) show up.
    Must not be called while a stream is open."""
    if _stuck:
        return
    sd._terminate()
    sd._initialize()


def list_inputs(refresh: bool = False) -> list[InputDevice]:
    if refresh:
        _refresh()
    default_in = sd.default.device[0]
    return [
        InputDevice(i, d["name"], d["max_input_channels"], i == default_in)
        for i, d in enumerate(sd.query_devices())
        if d["max_input_channels"] > 0
    ]


def _match(spec: str, devices: list[InputDevice]) -> InputDevice | None:
    if spec.isdigit():
        return next((d for d in devices if d.index == int(spec)), None)
    s = spec.casefold()
    return (next((d for d in devices if d.name.casefold() == s), None)
            or next((d for d in devices if s in d.name.casefold()), None))


def resolve(spec: str | None) -> InputDevice | None:
    """Find the input device for a name (exact, then substring) or index.
    Returns None for "use system default" or when the device isn't present."""
    if not spec or spec.casefold() == "default":
        return None
    return _match(spec, list_inputs()) or _match(spec, list_inputs(refresh=True))


def format_list(devices: list[InputDevice], selected: str | None = None) -> str:
    chosen = _match(selected, devices) if selected else None
    lines = []
    for n, d in enumerate(devices, 1):
        tags = []
        if d.is_default:
            tags.append("system default")
        if chosen and d.index == chosen.index:
            tags.append("whisperer default")
        mark = "*" if (chosen and d.index == chosen.index) or (not chosen and d.is_default) else " "
        lines.append(f" {mark} {n}) {d.name}" + (f"  ({', '.join(tags)})" if tags else ""))
    return "\n".join(lines)


def choose_interactive(selected: str | None = None) -> str | None:
    """Prompt for a device. Returns its name, "default" for the system default,
    or None if cancelled."""
    devices = list_inputs(refresh=True)
    print("Input devices:")
    print(format_list(devices, selected))
    print("  0) follow system default")
    while True:
        try:
            raw = input("Choose input (Enter keeps current): ").strip()
        except (EOFError, KeyboardInterrupt):
            print()
            return None
        if not raw:
            return None
        if raw == "0":
            return "default"
        if raw.isdigit() and 1 <= int(raw) <= len(devices):
            return devices[int(raw) - 1].name
        print(f"  enter a number 0-{len(devices)}")
