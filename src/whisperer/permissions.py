"""macOS privacy permissions whisperer depends on, checked through the system
frameworks with ctypes (no extra dependencies).

macOS grants these to the app that launched whisperer (Terminal, iTerm,
Ghostty, VS Code…), not to whisperer or Python, so messages name that app.

Every check returns True (granted), False (missing) or None (can't tell:
not macOS, or the framework call failed). Callers treat None as "don't nag".
"""

from __future__ import annotations

import ctypes
import ctypes.util
import functools
import os
import subprocess
import sys
from dataclasses import dataclass

IS_MAC = sys.platform == "darwin"


@dataclass(frozen=True)
class Permission:
    key: str
    name: str  # as System Settings calls it
    why: str  # what breaks without it
    pane: str  # x-apple.systempreferences anchor


PERMISSIONS = {
    "input_monitoring": Permission("input_monitoring", "Input Monitoring", "hotkey",
                                   "Privacy_ListenEvent"),
    "accessibility": Permission("accessibility", "Accessibility", "pasting", "Privacy_Accessibility"),
    "microphone": Permission("microphone", "Microphone", "recording", "Privacy_Microphone"),
    # meeting-only: not in CHECKS, so dictation never asks for it
    "screen_recording": Permission("screen_recording", "Screen & System Audio Recording", "meeting recording",
                                   "Privacy_ScreenCapture"),
}


class NeedsPermission(RuntimeError):
    """Raised when an action was skipped because a permission is missing."""

    def __init__(self, key: str, message: str) -> None:
        super().__init__(message)
        self.key = key


# ---------------------------------------------------------------- which app


TERM_PROGRAMS = {
    "Apple_Terminal": "Terminal",
    "iTerm.app": "iTerm",
    "ghostty": "Ghostty",
    "vscode": "Visual Studio Code",
    "WezTerm": "WezTerm",
    "WarpTerminal": "Warp",
    "kitty": "kitty",
    "Hyper": "Hyper",
    "tabby": "Tabby",
    "zed": "Zed",
}


def _app_from_parents() -> str | None:
    """Walk up the process tree to the first process inside an .app bundle."""
    pid = os.getppid()
    for _ in range(20):
        try:
            out = subprocess.run(["ps", "-o", "ppid=,comm=", "-p", str(pid)],
                                 capture_output=True, text=True, timeout=2).stdout.strip()
        except (OSError, subprocess.SubprocessError):
            return None
        if not out:
            return None
        ppid, _, comm = out.partition(" ")
        if ".app/" in comm:
            return comm.split(".app/")[0].rsplit("/", 1)[-1]
        if not ppid.strip().isdigit() or int(ppid) <= 1:
            return None
        pid = int(ppid)
    return None


_app_name: str | None = None


def detect_host_app() -> str:
    prog = os.environ.get("TERM_PROGRAM", "")
    return TERM_PROGRAMS.get(prog) or _app_from_parents() or "your terminal app"


def host_app() -> str:
    """The app macOS will attribute whisperer's permission requests to (cached)."""
    global _app_name
    if _app_name is None:
        _app_name = detect_host_app()
    return _app_name


# ---------------------------------------------------------------- checks


@functools.cache
def _framework(name: str):
    """Load once: the dashboard re-checks every 2 s while something is missing."""
    path = f"/System/Library/Frameworks/{name}.framework/{name}"
    return ctypes.cdll.LoadLibrary(path)


@functools.cache
def _objc():
    return ctypes.cdll.LoadLibrary(ctypes.util.find_library("objc"))


def accessibility(prompt: bool = False) -> bool | None:
    """AXIsProcessTrusted. With prompt=True macOS adds the host app to the
    Accessibility list (switched off) and shows its 'open settings' dialog."""
    if not IS_MAC:
        return None
    try:
        ax = _framework("ApplicationServices")
        if not prompt:
            ax.AXIsProcessTrusted.restype = ctypes.c_bool
            return bool(ax.AXIsProcessTrusted())
        cf = _framework("CoreFoundation")
        key = ctypes.c_void_p.in_dll(ax, "kAXTrustedCheckOptionPrompt")
        true = ctypes.c_void_p.in_dll(cf, "kCFBooleanTrue")
        cf.CFDictionaryCreate.restype = ctypes.c_void_p
        cf.CFDictionaryCreate.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p),
                                          ctypes.POINTER(ctypes.c_void_p), ctypes.c_long,
                                          ctypes.c_void_p, ctypes.c_void_p]
        keys = (ctypes.c_void_p * 1)(key.value)
        values = (ctypes.c_void_p * 1)(true.value)
        options = cf.CFDictionaryCreate(None, keys, values, 1, None, None)
        ax.AXIsProcessTrustedWithOptions.restype = ctypes.c_bool
        ax.AXIsProcessTrustedWithOptions.argtypes = [ctypes.c_void_p]
        granted = bool(ax.AXIsProcessTrustedWithOptions(options))
        cf.CFRelease.argtypes = [ctypes.c_void_p]
        cf.CFRelease(options)
        return granted
    except (OSError, AttributeError, ValueError):
        return None


_LISTEN_EVENT = 1  # kIOHIDRequestTypeListenEvent
_GRANTED, _DENIED = 0, 1  # kIOHIDAccessTypeGranted / Denied (2 = unknown)


def input_monitoring(prompt: bool = False) -> bool | None:
    """IOHIDCheckAccess for listening to keyboard events. With prompt=True
    asks macOS to show its permission dialog (first time only)."""
    if not IS_MAC:
        return None
    try:
        iokit = _framework("IOKit")
        if prompt:
            iokit.IOHIDRequestAccess.restype = ctypes.c_bool
            iokit.IOHIDRequestAccess.argtypes = [ctypes.c_uint]
            iokit.IOHIDRequestAccess(_LISTEN_EVENT)
        iokit.IOHIDCheckAccess.restype = ctypes.c_uint
        iokit.IOHIDCheckAccess.argtypes = [ctypes.c_uint]
        status = iokit.IOHIDCheckAccess(_LISTEN_EVENT)
        return {_GRANTED: True, _DENIED: False}.get(status, False)
    except (OSError, AttributeError):
        return None


def microphone() -> bool | None:
    """[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio].
    'Not determined' counts as granted: macOS asks on first recording."""
    if not IS_MAC:
        return None
    try:
        objc = _objc()
        av = _framework("AVFoundation")
        objc.objc_getClass.restype = ctypes.c_void_p
        objc.objc_getClass.argtypes = [ctypes.c_char_p]
        objc.sel_registerName.restype = ctypes.c_void_p
        objc.sel_registerName.argtypes = [ctypes.c_char_p]
        send = objc.objc_msgSend
        send.restype = ctypes.c_long
        send.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p]
        cls = objc.objc_getClass(b"AVCaptureDevice")
        media = ctypes.c_void_p.in_dll(av, "AVMediaTypeAudio")
        status = send(cls, objc.sel_registerName(b"authorizationStatusForMediaType:"), media)
        return {0: True, 1: False, 2: False, 3: True}.get(status)  # notDetermined/restricted/denied/authorized
    except (OSError, AttributeError, ValueError, TypeError):
        return None


def screen_recording(prompt: bool = False) -> bool | None:
    """CGPreflightScreenCaptureAccess: whether this app may capture the screen and system audio.
    With prompt=True macOS shows its dialog (first time only) and adds the host app to the list
    in System Settings; without that the user may not find it there."""
    if not IS_MAC:
        return None
    try:
        cg = _framework("CoreGraphics")
        if prompt:
            cg.CGRequestScreenCaptureAccess.restype = ctypes.c_bool
            cg.CGRequestScreenCaptureAccess.argtypes = []
            cg.CGRequestScreenCaptureAccess()
        cg.CGPreflightScreenCaptureAccess.restype = ctypes.c_bool
        cg.CGPreflightScreenCaptureAccess.argtypes = []
        return bool(cg.CGPreflightScreenCaptureAccess())
    except (OSError, AttributeError):
        return None


CHECKS = {"input_monitoring": input_monitoring, "accessibility": accessibility, "microphone": microphone}


def missing(only: list[str] | None = None) -> list[Permission]:
    """Permissions known to be missing. Empty when all granted or unknowable.
    `only` limits the check to those keys (each check is an IPC call to macOS)."""
    return [PERMISSIONS[k] for k, check in CHECKS.items() if (only is None or k in only) and check() is False]


def request(key: str) -> None:
    """Trigger the system prompt where one exists, then open the right pane."""
    if key == "accessibility":
        accessibility(prompt=True)
    elif key == "input_monitoring":
        input_monitoring(prompt=True)
    elif key == "screen_recording":
        screen_recording(prompt=True)
    open_settings(key)


def open_settings(key: str) -> None:
    if IS_MAC:
        url = f"x-apple.systempreferences:com.apple.preference.security?{PERMISSIONS[key].pane}"
        subprocess.Popen(["open", url], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def summary(perms: list[Permission]) -> str:
    """'iTerm needs Input Monitoring (hotkey) and Accessibility (pasting)'."""
    items = [f"{p.name} ({p.why})" for p in perms]
    joined = items[0] if len(items) == 1 else ", ".join(items[:-1]) + " and " + items[-1]
    return f"{host_app()} needs {joined}"
