"""The dictation engine: hotkey → record → transcribe → optional cleanup → insert.

It has no terminal or UI code. Everything that happens is reported as an event
to a single callback, so the plain log mode, the dashboard and a future menu
bar app can all drive the same engine. Settings are read at the start of each
dictation, so a UI can change them (e.g. toggle cleanup) while it runs.

Callbacks run on the engine's threads (hotkey listener, worker). A UI must
hand them over to its own thread if it needs to (Textual: call_from_thread).
"""

from __future__ import annotations

import enum
import os
import queue
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field, replace
from datetime import datetime
from pathlib import Path
from typing import Callable, Union

from .openrouter import TranscriptionError, usage_cost

MIN_SECONDS = 0.3

SOUNDS = {
    "start": "/System/Library/Sounds/Tink.aiff",
    "stop": "/System/Library/Sounds/Pop.aiff",
    "error": "/System/Library/Sounds/Basso.aiff",
}


def play(name: str, enabled: bool = True) -> None:
    path = SOUNDS.get(name)
    if enabled and sys.platform == "darwin" and path and os.path.exists(path):
        subprocess.Popen(["afplay", path], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def write_private(path: Path, data: bytes) -> None:
    """Write a file only this user can read (dictated audio and text are private)."""
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "wb") as f:
        f.write(data)


def save_clip(directory: Path, wav: bytes) -> Path:
    """Save a recording as <timestamp>.wav (0600, in a 0700 directory). Never
    overwrites: two clips in the same millisecond get -2, -3, … suffixes."""
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    stem = f"{datetime.now():%Y%m%d-%H%M%S-%f}"[:-3]
    for n in range(1, 100):
        path = directory / (f"{stem}.wav" if n == 1 else f"{stem}-{n}.wav")
        try:
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        except FileExistsError:
            continue
        with os.fdopen(fd, "wb") as f:
            f.write(wav)
        return path
    raise FileExistsError(f"no free file name for {stem}.wav in {directory}")


def failed_dir() -> Path:
    from .config import DATA_DIR
    return DATA_DIR / "failed"


# ---------------------------------------------------------------- settings


@dataclass
class Settings:
    model: str
    language: str | None = None
    keyterms: list[str] = field(default_factory=list)
    use_keyterms: bool = True
    prompt: str | None = None
    audio_format: str = "flac"  # upload format: wav | flac | opus | vorbis
    trim_silence: bool = False
    cleanup: bool = False
    cleanup_model: str = ""
    cleanup_reasoning: str = "auto"
    cleanup_routing: str = "auto"
    cleanup_instructions: str | None = None
    cleanup_guide: bool = True
    cleanup_guide_text: str | None = None  # None = built-in guide
    insert: str = "paste"
    trailing_space: bool = False
    sounds: bool = True
    save_dir: Path | None = None
    device: str | None = None  # name/index spec, resolved at each recording
    hotkey: str = "<ctrl>+<alt>+<space>"
    mode: str = "toggle"
    history_size: int = 200  # used by the front ends, not the engine

    def active_keyterms(self) -> list[str]:
        return self.keyterms if self.use_keyterms else []

    def guide(self) -> str | None:
        """The guide text sent with cleanup, or None when switched off."""
        if not self.cleanup_guide:
            return None
        from .cleanup import DEFAULT_GUIDE
        return self.cleanup_guide_text or DEFAULT_GUIDE

    @classmethod
    def from_args(cls, args, keyterms: list[str]) -> "Settings":
        """Build from the CLI namespace (fields missing on a subcommand keep defaults)."""
        values = {f: getattr(args, f) for f in cls.__dataclass_fields__ if hasattr(args, f)}
        values["keyterms"] = keyterms
        return cls(**values)


# ---------------------------------------------------------------- events


class Phase(enum.Enum):
    IDLE = "idle"
    TRANSCRIBING = "transcribing"
    CLEANING = "cleaning up"


@dataclass(frozen=True)
class RecordingStarted:
    pass


@dataclass(frozen=True)
class RecordingStopped:
    seconds: float
    accepted: bool  # False when too short and discarded


@dataclass(frozen=True)
class PhaseChanged:
    phase: Phase
    model: str | None = None  # the model doing the work, for display


@dataclass(frozen=True)
class Dictation:
    """One finished dictation. `text` is what was (or would be) inserted."""
    raw: str
    text: str
    seconds: float
    model: str
    cleanup_model: str | None  # None when cleanup was off
    stt_cost: float | None
    cleanup_cost: float | None
    inserted: bool
    # Seconds per stage (None when the stage didn't run) and where time went.
    queue_s: float | None = None  # waiting behind an earlier dictation
    stt_s: float | None = None
    cleanup_s: float | None = None
    insert_s: float | None = None
    total_s: float | None = None  # from the end of recording until the text was pasted
    cleanup_outcome: str | None = None  # "changed", "unchanged", "fallback: <reason>"; None = off
    stt_provider: str | None = None
    cleanup_provider: str | None = None

    @property
    def cost(self) -> float | None:
        known = [c for c in (self.stt_cost, self.cleanup_cost) if c is not None]
        return sum(known) if known else None


def timing_text(d) -> str:
    """'1.42 s (transcribe 0.91 · cleanup 0.38 · paste 0.13)' for a Dictation
    or history Entry; '' when nothing was measured (older entries)."""
    if d.total_s is None:
        return ""
    parts = [(label, v) for label, v in (("queue", d.queue_s), ("transcribe", d.stt_s),
                                         ("cleanup", d.cleanup_s), ("paste", d.insert_s))
             if v is not None and not (label == "queue" and v < 0.05)]
    detail = " · ".join(f"{label} {v:.2f}" for label, v in parts)
    return f"{d.total_s:.2f} s" + (f" ({detail})" if detail else "")


@dataclass(frozen=True)
class Notice:
    message: str
    level: str = "info"  # info | warn | error


Event = Union[RecordingStarted, RecordingStopped, PhaseChanged, Dictation, Notice]


# ---------------------------------------------------------------- engine


def _default_transcribe(*args, **kwargs):
    from .openrouter import transcribe_full
    return transcribe_full(*args, **kwargs)


def _default_cleanup(*args, **kwargs):
    from .cleanup import cleanup
    return cleanup(*args, **kwargs)


def _default_insert(text: str, method: str) -> None:
    from .permissions import NeedsPermission, accessibility, host_app
    from .typer import copy_to_clipboard, insert_text

    # Without Accessibility macOS silently drops the simulated keys, and the
    # paste routine would then restore the old clipboard: the text would be
    # lost. Leave it on the clipboard instead and say so.
    if accessibility() is False:
        copy_to_clipboard(text)
        raise NeedsPermission("accessibility", "Copied to the clipboard, press ⌘V. To paste automatically, "
                                               f"give {host_app()} Accessibility permission.")
    insert_text(text, method=method)


def _default_recorder():
    from .recorder import Recorder
    return Recorder()


def _default_resolve_device(spec: str | None):
    from .devices import resolve
    return resolve(spec)


def _default_listener(spec, on_activate, on_deactivate=None):
    from .hotkey import ComboListener
    return ComboListener(spec, on_activate=on_activate, on_deactivate=on_deactivate)


class Engine:
    """Owns the recorder, the hotkey listener and a worker thread that
    processes recordings one at a time, in order."""

    def __init__(
        self,
        settings: Settings,
        on_event: Callable[[Event], None],
        *,
        transcribe=_default_transcribe,
        cleanup=_default_cleanup,
        insert=_default_insert,
        recorder=None,
        resolve_device=_default_resolve_device,
        listener_factory=_default_listener,
        sound=play,
    ) -> None:
        self.settings = settings
        self._emit_raw = on_event
        self._transcribe = transcribe
        self._cleanup = cleanup
        self._insert = insert
        self._recorder_obj = recorder  # created on first use: `transcribe` never needs a mic
        self._resolve_device = resolve_device
        self._listener_factory = listener_factory
        self._sound = sound
        self._lock = threading.Lock()
        self._wav_only: set[str] = set()  # models that refused a compressed upload this session
        # (audio, seconds, epoch, queued_at). cancel() bumps the epoch, so a job that was
        # queued before a cancel is dropped even if the worker already took it.
        self._jobs: queue.Queue[tuple[bytes, float, int, float]] = queue.Queue()
        self._epoch = 0
        self._listener = None
        self._worker: threading.Thread | None = None
        self.session_cost = 0.0
        # cancel() bumps the generation; a worker still waiting on a request
        # from an older generation drops its result and exits.
        self._gen = 0
        self._busy = False  # the worker is processing a recording
        self._local = threading.local()

    def _stale(self) -> bool:
        gen = getattr(self._local, "gen", None)
        return gen is not None and gen != self._gen

    def _emit(self, event: Event) -> None:
        if not self._stale():
            self._emit_raw(event)

    @property
    def _recorder(self):
        if self._recorder_obj is None:
            self._recorder_obj = _default_recorder()
        return self._recorder_obj

    # ------------------------------------------------------------ lifecycle

    def start(self) -> None:
        """Start the worker and the global hotkey listener."""
        self.start_worker()
        self._start_listener()

    def _start_listener(self) -> None:
        s = self.settings
        if s.mode == "hold":
            self._listener = self._listener_factory(s.hotkey, self.start_recording, self.stop_recording)
        else:
            self._listener = self._listener_factory(s.hotkey, self.toggle)
        self._listener.start()

    def restart_listener(self) -> None:
        """Apply a changed settings.hotkey / settings.mode. Raises ValueError
        (and keeps the old listener running) if the hotkey can't be parsed."""
        old = self._listener
        try:
            self._start_listener()
        except Exception:
            self._listener = old
            raise
        if old is not None:
            old.stop()

    def start_worker(self) -> None:
        if self._worker is None:
            self._worker = threading.Thread(target=self._work, args=(self._gen,), daemon=True,
                                            name="whisperer-worker")
            self._worker.start()

    def cancel(self) -> bool:
        """Stop everything in flight: discard the recording, queued recordings
        and the result of a running transcription or cleanup (the request may
        still finish in the background, but nothing is inserted or saved).
        Returns True if there was something to stop."""
        stopped = self._abandon()
        if stopped:
            self._sound("stop", self.settings.sounds)
            self._emit(Notice("stopped; nothing inserted", "info"))
            self._emit(PhaseChanged(Phase.IDLE))
        return stopped

    def _abandon(self) -> bool:
        """Drop the recording, queued jobs and the running job's result."""
        stopped = False
        with self._lock:
            if self._recorder_obj is not None and self._recorder.recording:
                self._recorder.stop()
                stopped = True
            self._epoch += 1
            while True:
                try:
                    self._jobs.get_nowait()
                    self._jobs.task_done()
                    stopped = True
                except queue.Empty:
                    break
            if self._busy:
                stopped = True
                self._gen += 1
                self._busy = False
                self._jobs.task_done()  # the abandoned job; its worker won't count it again
                if self._worker is not None:
                    self._worker = None  # the old one exits after its request returns
                    self.start_worker()
        return stopped

    def wait(self) -> None:
        """Block until the hotkey listener stops (Ctrl+C raises here)."""
        if self._listener is not None:
            self._listener.join()

    def shutdown(self) -> None:
        """Stop listening and drop work in flight, so nothing is pasted after
        the front end has gone away."""
        if self._listener is not None:
            self._listener.stop()
        self._abandon()

    def wait_idle(self) -> None:
        """Block until every queued recording has been processed (for tests)."""
        self._jobs.join()

    # ------------------------------------------------------------ recording

    @property
    def recording(self) -> bool:
        return self._recorder.recording

    @property
    def level(self) -> float:
        """Current microphone loudness, 0..1, for level meters."""
        return getattr(self._recorder, "level", 0.0)

    def start_recording(self) -> None:
        s = self.settings
        with self._lock:
            if self._recorder.recording:
                return
            try:
                # Resolve per recording so an unplugged/re-plugged mic is handled.
                dev = self._resolve_device(s.device)
                if s.device and s.device.casefold() != "default" and dev is None:
                    self._emit(Notice(f"input '{s.device}' not found, using system default", "warn"))
                self._recorder.device = dev.index if dev else None
                self._recorder.start()
            except Exception as e:  # mic unavailable / permission denied
                self._emit(Notice(f"could not start recording: {e}", "error"))
                self._sound("error", s.sounds)
                return
        self._sound("start", s.sounds)
        self._emit(RecordingStarted())

    def stop_recording(self) -> None:
        with self._lock:
            if not self._recorder.recording:
                return
            wav, seconds = self._recorder.stop()
        self._sound("stop", self.settings.sounds)
        accepted = seconds >= MIN_SECONDS
        self._emit(RecordingStopped(seconds, accepted))
        if not accepted:
            return
        if getattr(self._recorder, "peak", None) == 0:
            # Exactly zero signal: macOS hands out silence when the microphone
            # permission is missing (or the input is muted). Don't pay for it.
            from .permissions import host_app
            self._emit(Notice("The microphone recorded pure silence. If it keeps happening, check that "
                              f"{host_app()} has Microphone permission and the input isn't muted.", "warn"))
            self._sound("error", self.settings.sounds)
            self._emit(PhaseChanged(Phase.IDLE))
            return
        self.enqueue(wav, seconds)

    def enqueue(self, wav: bytes, seconds: float) -> None:
        """Queue a recording for the worker."""
        with self._lock:
            self._jobs.put((wav, seconds, self._epoch, time.monotonic()))

    def toggle(self) -> None:
        if self.recording:
            self.stop_recording()
        else:
            self.start_recording()

    # ------------------------------------------------------------ processing

    def _work(self, gen: int) -> None:
        self._local.gen = gen
        while not self._stale():
            job = self._jobs.get()
            with self._lock:
                if self._stale():  # cancelled while waiting: hand the job to the new worker
                    self._jobs.put(job)
                    self._jobs.task_done()
                    return
                wav, seconds, epoch, queued_at = job
                if epoch != self._epoch:  # cancelled after it was queued
                    self._jobs.task_done()
                    continue
                self._busy = True
            try:
                self.process(wav, seconds=seconds, queued_at=queued_at)
            except Exception as e:  # never let one bad job kill the worker
                self._emit(Notice(f"unexpected error: {e}", "error"))
                self._emit(PhaseChanged(Phase.IDLE))
            finally:
                if not self._stale():  # if stale, cancel() already marked the job done
                    self._busy = False
                    self._jobs.task_done()

    def _save(self, directory: Path, audio: bytes) -> Path | None:
        try:
            return save_clip(directory, audio)
        except OSError as e:
            self._emit(Notice(f"could not save the recording in {directory}: {e}", "warn"))
            return None

    def _shrink(self, s: Settings, audio: bytes, audio_format: str) -> tuple[bytes, str]:
        """The recording as it is uploaded: trimmed and/or compressed when the
        settings ask for it. Any problem sends the original instead."""
        fmt = "wav" if s.model in self._wav_only else s.audio_format
        if audio_format != "wav" or (fmt == "wav" and not s.trim_silence):
            return audio, audio_format
        from .audio import NotARecording, prepare
        try:
            data, fmt, _ = prepare(audio, fmt, s.trim_silence)
            return data, fmt
        except NotARecording:  # someone else's file: upload it untouched
            return audio, audio_format
        except Exception as e:  # e.g. libsndfile broken: never lose the dictation over it
            self._emit(Notice(f"could not shrink the recording ({e or type(e).__name__}); sending it as WAV", "warn"))
            return audio, audio_format

    def process(self, audio: bytes, *, seconds: float = 0.0, audio_format: str = "wav",
                insert: bool = True, queued_at: float | None = None) -> Dictation | None:
        """Transcribe (and maybe clean up and insert) one recording.
        Returns the Dictation, or None if nothing usable came back."""
        # A frozen copy: changes made while this dictation runs apply from the next one.
        s = replace(self.settings, keyterms=list(self.settings.keyterms))
        try:
            return self._process(s, audio, seconds, audio_format, insert, queued_at)
        finally:
            self._emit(PhaseChanged(Phase.IDLE))

    def _process(self, s: Settings, audio: bytes, seconds: float, audio_format: str,
                 insert: bool, queued_at: float | None = None) -> Dictation | None:
        started = time.monotonic()
        queue_s = started - queued_at if queued_at is not None else None
        clip = None
        if s.save_dir and audio_format == "wav":  # keep every clip, also when transcription fails
            clip = self._save(Path(s.save_dir), audio)
        self._emit(PhaseChanged(Phase.TRANSCRIBING, s.model))
        t = time.monotonic()
        send, send_format = self._shrink(s, audio, audio_format)
        try:
            try:
                res = self._transcribe(send, model=s.model, audio_format=send_format, language=s.language,
                                       keyterms=s.active_keyterms(), prompt=s.prompt)
            except TranscriptionError as e:
                if send is audio or e.status != 400:
                    raise
                # The provider may not take this format: the recording as recorded always works.
                res = self._transcribe(audio, model=s.model, audio_format=audio_format, language=s.language,
                                       keyterms=s.active_keyterms(), prompt=s.prompt)
                # It did: send this model WAV for the rest of the session instead of asking twice each time.
                self._wav_only.add(s.model)
                self._emit(Notice(f"{s.model} rejected the {send_format} upload ({e}); "
                                  "sent WAV, and will for this model until restart", "warn"))
        except TranscriptionError as e:
            if clip is None and audio_format == "wav":
                clip = self._save(failed_dir(), audio)
            kept = f"; the recording is saved at {clip}" if clip else ""
            self._emit(Notice(f"transcription failed: {e}{kept}", "error"))
            self._sound("error", s.sounds)
            return None
        stt_s = time.monotonic() - t
        if self._stale():
            return None
        if res.keyterms_dropped:
            if s.active_keyterms():
                msg = (f"{s.model} doesn't accept key terms; transcribed without them. "
                       "Turn key terms off (k) to skip the retry.")
            else:
                msg = f"{s.model} doesn't accept the prompt hint; transcribed without it"
            self._emit(Notice(msg, "warn"))
        if clip is not None:
            try:
                write_private(clip.with_suffix(".draft.txt"), (res.text + "\n").encode())
            except OSError as e:
                self._emit(Notice(f"could not save the draft transcript: {e}", "warn"))
        if not res.text:
            self._emit(Notice("empty transcript", "warn"))
            return None

        text, cleanup_cost = res.text, None
        cleanup_s = outcome = cleanup_provider = None
        if s.cleanup:
            self._emit(PhaseChanged(Phase.CLEANING, s.cleanup_model))
            usage: dict = {}
            t = time.monotonic()
            try:
                text, problem = self._cleanup(res.text, model=s.cleanup_model, keyterms=s.active_keyterms(),
                                              instructions=s.cleanup_instructions, guide=s.guide(),
                                              reasoning=s.cleanup_reasoning, routing=s.cleanup_routing,
                                              usage=usage)
            except Exception as e:  # cleanup is optional: never lose the transcript to it
                text, problem = res.text, f"failed unexpectedly ({e})"
            cleanup_s = time.monotonic() - t
            if problem:
                self._emit(Notice(f"cleanup {problem}; using raw transcript", "warn"))
            outcome = f"fallback: {problem}" if problem else ("changed" if text != res.text else "unchanged")
            cleanup_cost = usage_cost(usage)
            cleanup_provider = usage.get("provider")

        if self._stale():
            return None
        inserted = False
        insert_s = None
        if insert:
            from .permissions import NeedsPermission

            t = time.monotonic()
            try:
                self._insert(text + (" " if s.trailing_space else ""), s.insert)
                inserted = True
            except NeedsPermission as e:
                self._emit(Notice(str(e), "warn"))
            except Exception as e:
                self._emit(Notice(f"could not insert text: {e}", "error"))
                self._sound("error", s.sounds)
            insert_s = time.monotonic() - t

        total_s = time.monotonic() - started + (queue_s or 0.0)
        d = Dictation(raw=res.text, text=text, seconds=seconds, model=s.model,
                      cleanup_model=s.cleanup_model if s.cleanup else None,
                      stt_cost=res.cost, cleanup_cost=cleanup_cost, inserted=inserted,
                      queue_s=queue_s, stt_s=stt_s, cleanup_s=cleanup_s, insert_s=insert_s,
                      total_s=total_s, cleanup_outcome=outcome,
                      stt_provider=getattr(res, "provider", None), cleanup_provider=cleanup_provider)
        self.session_cost += d.cost or 0.0
        self._emit(d)
        return d
