"""Start/stop/error sounds, played with afplay so they never touch our audio streams.

The start sound is a two-note rising chime generated here (macOS's Tink is a
100 ms click that is easy to miss). Bluetooth headphones that have gone idle
drop the first few hundred milliseconds of new audio while the link wakes up,
which swallowed Tink completely. So when the default output is a Bluetooth
device that isn't already playing something, the chime gets a lead-in of
inaudible noise (digital silence may not keep a headset's own gate open).
"""

from __future__ import annotations

import ctypes
import io
import os
import subprocess
import sys
import wave
from pathlib import Path

SYSTEM_SOUNDS = {
    "stop": "/System/Library/Sounds/Pop.aiff",
    "error": "/System/Library/Sounds/Basso.aiff",
}
RATE = 44_100
BT_LEAD_IN = 0.3  # seconds; typical idle-Bluetooth wake-up clips 0.1-0.3 s
VERSION = 1  # bump when the generated sound changes, so the cached file is rebuilt


def play(name: str, enabled: bool = True) -> None:
    if not enabled or sys.platform != "darwin":
        return
    try:
        path = _path(name)
    except Exception:  # a sound must never break a dictation
        path = None
    if path and os.path.exists(path):
        subprocess.Popen(["afplay", str(path)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def _path(name: str) -> str | Path | None:
    if name != "start":
        return SYSTEM_SOUNDS.get(name)
    lead_in = BT_LEAD_IN if idle_bluetooth_output() else 0.0
    from . import config
    path = config.CACHE_DIR / "sounds" / f"start-v{VERSION}{'-bt' if lead_in else ''}.wav"
    if not path.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_suffix(f".{os.getpid()}.tmp")
        tmp.write_bytes(start_chime(lead_in))
        tmp.replace(path)
    return path


def start_chime(lead_in: float = 0.0) -> bytes:
    """Two short rising notes (G5 then D6), ~0.4 s, as 16-bit mono WAV."""
    import numpy as np

    def note(freq: float, length: float, decay: float) -> np.ndarray:
        t = np.arange(int(RATE * length)) / RATE
        tone = np.sin(2 * np.pi * freq * t) + 0.25 * np.sin(4 * np.pi * freq * t)
        env = np.minimum(t / 0.004, 1) * np.exp(-t / decay)
        return tone * env

    first, second = note(784, 0.12, 0.05), note(1175, 0.32, 0.09)
    gap = int(RATE * 0.09)
    out = np.zeros(gap + len(second))
    out[:len(first)] += first
    out[gap:] += second
    out *= 10 ** (-4 / 20) / np.abs(out).max()  # peak -4 dBFS
    if lead_in:
        noise = np.random.default_rng(0).uniform(-1, 1, int(RATE * lead_in)) * 10 ** (-66 / 20)
        out = np.concatenate([noise, out])
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(RATE)
        w.writeframes((out * 32767).astype(np.int16).tobytes())
    return buf.getvalue()


# ------------------------------------------------------------ CoreAudio


class _Address(ctypes.Structure):
    _fields_ = [("selector", ctypes.c_uint32), ("scope", ctypes.c_uint32), ("element", ctypes.c_uint32)]


def _fourcc(code: str) -> int:
    return int.from_bytes(code.encode(), "big")


def _property(obj: int, selector: str) -> int | None:
    from .permissions import _framework
    fn = _framework("CoreAudio").AudioObjectGetPropertyData
    fn.argtypes = [ctypes.c_uint32, ctypes.POINTER(_Address), ctypes.c_uint32, ctypes.c_void_p,
                   ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p]
    fn.restype = ctypes.c_int32
    addr = _Address(_fourcc(selector), _fourcc("glob"), 0)
    size, value = ctypes.c_uint32(4), ctypes.c_uint32(0)
    if fn(obj, ctypes.byref(addr), 0, None, ctypes.byref(size), ctypes.byref(value)):
        return None
    return value.value


def idle_bluetooth_output() -> bool:
    """True if the default output is Bluetooth and nothing is playing on it."""
    if sys.platform != "darwin":
        return False
    try:
        device = _property(1, "dOut")  # kAudioObjectSystemObject, default output device
        if not device:
            return False
        transport = _property(device, "tran")
        if transport not in (_fourcc("blue"), _fourcc("blea")):  # Bluetooth, Bluetooth LE
            return False
        return not _property(device, "gone")  # kAudioDevicePropertyDeviceIsRunningSomewhere
    except Exception:
        return False
