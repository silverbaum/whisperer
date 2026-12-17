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
import threading
import time
from contextlib import contextmanager
from dataclasses import dataclass, field, replace
from datetime import datetime
from pathlib import Path
from typing import Callable, Union

from .openrouter import TranscriptionError, stt_timeout, usage_cost
from .sounds import play

MIN_SECONDS = 0.3
# Safety net if a microphone call into CoreAudio ever hangs.
# Starting gets longer: waking a Bluetooth headset's mic can take seconds.
START_DEADLINE = 10.0
STOP_DEADLINE = 4.0
STUCK_AGAIN = "Recording is unavailable because macOS audio is stuck. Restart whisperer to dictate again."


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
    data_policy: str = "zdr"  # zdr | deny | any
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
    max_record_seconds: int = 600  # 0 = no limit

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
    queued: int = 0  # additional recordings waiting behind the current one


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
    retryable: bool = False  # True when a failed clip is saved and can be retried (e.g. dashboard Shift+R)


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


def _default_copy(text: str) -> None:
    from .typer import copy_to_clipboard
    copy_to_clipboard(text)


def _default_recorder():
    from .recorder import Recorder
    return Recorder()


def _default_resolve_device(spec: str | None):
    from .devices import resolve
    return resolve(spec)


def _default_listener(spec, on_activate, on_deactivate=None):
    from .hotkey import ComboListener
    return ComboListener(spec, on_activate=on_activate, on_deactivate=on_deactivate)


@dataclass(frozen=True)
class _Job:
    audio: bytes
    seconds: float
    epoch: int
    queued_at: float
    insert: bool = True
    copy_only: bool = False  # retries copy to clipboard instead of inserting into the focused dashboard
    source_clip: Path | None = None  # existing failed clip being retried (reused instead of duplicating)


class _AudioCommand:
    def __init__(self, fn: Callable[[], None], epoch: int,
                 on_overdue: Callable[[str], None] | None = None) -> None:
        self.fn = fn
        self.epoch = epoch  # a cancel() after posting discards what this command records
        self.on_overdue = on_overdue  # notified if a watched mic call exceeds its deadline
        self.done = threading.Event()
        self.doing: str | None = None  # "starting" / "stopping" while inside a watched mic call


class Engine:
    """Owns the recorder, the hotkey listener and a worker thread that
    processes recordings one at a time, in order.

    Every microphone call runs on one audio thread, fed by a command queue.
    The hotkey and cancel() only post commands, and the engine lock is never
    held across a call into CoreAudio, so a stuck audio call can't freeze the
    hotkey or the UI. A call that misses its deadline is reported, and
    recording stays off until restart: a thread stuck in CoreAudio can't be freed."""

    def __init__(
        self,
        settings: Settings,
        on_event: Callable[[Event], None],
        *,
        transcribe=_default_transcribe,
        cleanup=_default_cleanup,
        insert=_default_insert,
        copy=_default_copy,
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
        self._copy = copy
        self._recorder_obj = recorder  # created on first use: `transcribe` never needs a mic
        self._resolve_device = resolve_device
        self._listener_factory = listener_factory
        self._sound = sound
        self._lock = threading.Lock()
        self._wav_only: set[str] = set()  # models that refused a compressed upload this session
        # _Job items carry an epoch bumped by cancel(), so queued work is dropped
        # even if the worker already took it.
        self._jobs: queue.Queue[_Job] = queue.Queue()
        self._epoch = 0
        self._listener = None
        self._worker: threading.Thread | None = None
        self.session_cost = 0.0
        # cancel() bumps the generation; a worker still waiting on a request
        # from an older generation drops its result and exits.
        self._gen = 0
        self._busy = False  # the worker is processing a recording
        self._phase = Phase.IDLE
        self._phase_model: str | None = None
        self._local = threading.local()
        self._recording = False
        self._starting = False  # True while Recorder.start() is running
        self._record_seq = 0
        self._cap_timer: threading.Timer | None = None
        self.last_failed: tuple[Path, float] | None = None
        self._audio_q: queue.Queue[_AudioCommand] = queue.Queue()
        self._audio_thread: threading.Thread | None = None
        self._audio_current: _AudioCommand | None = None
        self._audio_stuck = False

    def _stale(self) -> bool:
        gen = getattr(self._local, "gen", None)
        return gen is not None and gen != self._gen

    def _emit(self, event: Event) -> None:
        if not self._stale():
            self._emit_raw(event)

    def _set_phase(self, phase: Phase, model: str | None = None) -> None:
        with self._lock:
            if self._stale():
                return
            self._phase = phase
            self._phase_model = model
            queued = self._jobs.qsize()
        self._emit(PhaseChanged(phase, model, queued))

    def _cancel_cap_locked(self) -> None:
        timer, self._cap_timer = self._cap_timer, None
        if timer is not None:
            timer.cancel()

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
        # The hotkey only posts: the event tap must never wait for CoreAudio.
        if s.mode == "hold":
            self._listener = self._listener_factory(s.hotkey, lambda: self._post(self._start_recording),
                                                    lambda: self._post(self._stop_recording))
        else:
            self._listener = self._listener_factory(s.hotkey, lambda: self._post(self._toggle))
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
            self._cancel_cap_locked()
            if self._recording or self._starting:
                self._recording = False
                stopped = True
            if self._recorder_obj is not None and not self._audio_stuck:
                self._post_locked(self._discard)  # also drops a start that is still queued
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
                self._phase = Phase.IDLE
                self._phase_model = None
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
        self._call(lambda: None)  # let any in-flight discard finish cleanly before exit

    def wait_idle(self) -> None:
        """Block until queued microphone commands and recordings have been processed (for tests)."""
        self._call(lambda: None)
        self._jobs.join()

    # ------------------------------------------------------------ audio thread

    def _post_locked(self, fn: Callable[[], None],
                     on_overdue: Callable[[str], None] | None = None) -> _AudioCommand:
        cmd = _AudioCommand(fn, self._epoch, on_overdue=on_overdue)
        if self._audio_stuck:
            cmd.done.set()
            return cmd
        if self._audio_thread is None:
            self._audio_thread = threading.Thread(target=self._audio_loop, daemon=True, name="whisperer-audio")
            self._audio_thread.start()
        self._audio_q.put(cmd)
        return cmd

    def _post(self, fn: Callable[[], None],
              on_overdue: Callable[[str], None] | None = None) -> _AudioCommand:
        """Queue a microphone command and return at once."""
        with self._lock:
            stuck = self._audio_stuck
            cmd = self._post_locked(fn, on_overdue=on_overdue)
        if stuck and fn in (self._toggle, self._start_recording, self._stop_recording):
            self._emit(Notice(STUCK_AGAIN, "error"))
            self._sound("error", self.settings.sounds)
        return cmd

    def _call(self, fn: Callable[[], None]) -> None:
        """Run a microphone command and wait for it (or for it to be declared stuck)."""
        if threading.current_thread() is self._audio_thread:
            fn()
        else:
            self._post(fn).done.wait()

    def _audio_loop(self) -> None:
        while True:
            cmd = self._audio_q.get()
            with self._lock:
                self._audio_current = cmd
            try:
                cmd.fn()
            except Exception as e:  # never let one bad command kill the audio thread
                self._emit(Notice(f"microphone error: {e}", "error"))
                self._sound("error", self.settings.sounds)
            finally:
                with self._lock:
                    self._audio_current = None
                cmd.done.set()

    @contextmanager
    def _watch(self, doing: str, seconds: float):
        """Declare the audio thread stuck if the block takes longer than `seconds`."""
        cmd = self._audio_current
        if cmd is None:  # not on the audio thread
            yield
            return
        timer = threading.Timer(seconds, self._overdue, (cmd, doing))
        timer.daemon = True
        cmd.doing = doing
        timer.start()
        try:
            yield
        finally:
            with self._lock:
                cmd.doing = None
            timer.cancel()

    def _overdue(self, cmd: _AudioCommand, doing: str) -> None:
        with self._lock:
            if self._audio_stuck or cmd.doing != doing or self._audio_current is not cmd:
                return  # finished just in time
            self._cancel_cap_locked()
            self._audio_stuck = True
            self._recording = False
            self._starting = False
            pending = [cmd]
            while True:
                try:
                    pending.append(self._audio_q.get_nowait())
                except queue.Empty:
                    break
        abandon = getattr(self._recorder_obj, "abandon", None)
        if abandon is not None:
            abandon()
        self._emit(Notice(f"The microphone stopped responding: macOS audio got stuck while {doing} the "
                          "recording, and only a restart frees it. This recording is lost. "
                          "Restart whisperer to dictate again.", "error"))
        self._sound("error", self.settings.sounds)
        self._emit(PhaseChanged(Phase.IDLE))
        for c in pending:  # release anyone waiting on them
            if c.on_overdue is not None:
                try:
                    c.on_overdue(doing)
                except Exception:
                    pass
            c.done.set()

    @property
    def audio_stuck(self) -> bool:
        """True after a microphone call hung; recording is off until restart."""
        return self._audio_stuck

    @property
    def active(self) -> bool:
        """True while recording, starting the mic, processing, or with queued work."""
        with self._lock:
            return self._recording or self._starting or self._busy or not self._jobs.empty()

    def start_mic_test(self, device: str | None, on_done: Callable[[str | None], None]) -> None:
        """Open the mic on the audio thread for a live level check (with START_DEADLINE).
        Does not emit recording events or enqueue audio for transcription."""
        if self._audio_stuck:
            on_done(STUCK_AGAIN)
            return

        def run() -> None:
            try:
                if self._recorder.recording:
                    with self._watch("stopping", STOP_DEADLINE):
                        self._recorder.stop()
                with self._watch("starting", START_DEADLINE):
                    dev = self._resolve_device(device)
                    self._recorder.device = (dev.uid or dev.index) if dev else None
                    self._recorder.start()
            except Exception as e:
                if not self._audio_stuck:
                    on_done(str(e))
                return
            if not self._audio_stuck:
                on_done(None)

        self._post(run, on_overdue=lambda doing: on_done(
            f"macOS audio stopped responding while {doing} the mic test."))

    def stop_mic_test(self, on_done: Callable[[int | None, str | None], None] | None = None) -> None:
        """Stop an active mic test on the audio thread (with STOP_DEADLINE)."""
        if self._audio_stuck:
            if on_done is not None:
                on_done(None, STUCK_AGAIN)
            return

        def run() -> None:
            if not self._recorder.recording:
                if on_done is not None and not self._audio_stuck:
                    on_done(None, None)
                return
            try:
                with self._watch("stopping", STOP_DEADLINE):
                    self._recorder.stop()
            except Exception as e:
                if on_done is not None and not self._audio_stuck:
                    on_done(None, str(e))
                return
            if on_done is not None and not self._audio_stuck:
                on_done(getattr(self._recorder, "peak", 0), None)

        overdue = (lambda doing: on_done(None, f"macOS audio stopped responding while {doing} the mic test.")) if on_done else None
        self._post(run, on_overdue=overdue)

    # ------------------------------------------------------------ recording

    @property
    def recording(self) -> bool:
        return self._recording

    @property
    def level(self) -> float:
        """Current microphone loudness, 0..1, for level meters."""
        return getattr(self._recorder, "level", 0.0)

    def start_recording(self) -> None:
        self._call(self._start_recording)

    def stop_recording(self) -> None:
        self._call(self._stop_recording)

    def toggle(self) -> None:
        self._call(self._toggle)

    # These run on the audio thread, the only one that touches the recorder.

    def _toggle(self) -> None:
        if self._recorder.recording:
            self._stop_recording()
        else:
            self._start_recording()

    def _discard(self) -> None:
        with self._lock:
            self._cancel_cap_locked()
        if self._recorder.recording:
            with self._watch("stopping", STOP_DEADLINE):
                self._recorder.stop()
        with self._lock:
            self._recording = False
            idle = not self._busy and self._jobs.empty()
        if idle:
            self._set_phase(Phase.IDLE)

    def _auto_stop(self, seq: int, limit: float) -> None:
        def run() -> None:
            with self._lock:
                if self._record_seq != seq or not self._recording:
                    return
            span = f"{int(limit) // 60}m" if limit >= 60 and limit % 60 == 0 else f"{limit:g}s"
            self._emit(Notice(f"Reached {span} recording limit; stopping and transcribing.", "warn"))
            self._stop_recording()
        self._post(run)

    def _start_recording(self) -> None:
        s = self.settings
        if self._recorder.recording:
            return
        with self._lock:
            cmd = self._audio_current
            epoch = cmd.epoch if cmd is not None else self._epoch
            self._starting = True
        try:
            with self._watch("starting", START_DEADLINE):
                # Resolve per recording so an unplugged/re-plugged mic is handled.
                dev = self._resolve_device(s.device)
                if s.device and s.device.casefold() != "default" and dev is None:
                    self._emit(Notice(f"input '{s.device}' not found, using system default", "warn"))
                self._recorder.device = dev.index if dev else None
                self._recorder.start()
        except Exception as e:  # mic unavailable / permission denied
            with self._lock:
                self._starting = False
            self._emit(Notice(f"could not start recording: {e}", "error"))
            self._sound("error", s.sounds)
            return
        cancelled = False
        with self._lock:
            self._starting = False
            if self._audio_stuck:  # finished after its deadline: too late
                return
            if self._epoch != epoch:  # cancelled while start() was running
                cancelled = True
            else:
                self._recording = True
                self._record_seq += 1
                seq = self._record_seq
                self._cancel_cap_locked()
                limit = max(0.0, float(getattr(s, "max_record_seconds", 0) or 0))
                if limit > 0:
                    self._cap_timer = threading.Timer(limit, self._auto_stop, (seq, limit))
                    self._cap_timer.daemon = True
                    self._cap_timer.start()
        if cancelled:
            if self._recorder.recording:
                with self._watch("stopping", STOP_DEADLINE):
                    self._recorder.stop()
            with self._lock:
                idle = not self._busy and self._jobs.empty()
            if idle:
                self._set_phase(Phase.IDLE)
            return
        self._sound("start", s.sounds)
        self._emit(RecordingStarted())

    def _stop_recording(self) -> None:
        with self._lock:
            self._cancel_cap_locked()
        if not self._recorder.recording:
            return
        with self._lock:
            cmd = self._audio_current
            epoch = cmd.epoch if cmd is not None else self._epoch
        try:
            with self._watch("stopping", STOP_DEADLINE):
                wav, seconds = self._recorder.stop()
        except Exception as e:
            with self._lock:
                self._recording = False
            self._emit(Notice(f"could not stop the recording: {e}", "error"))
            self._sound("error", self.settings.sounds)
            self._emit(PhaseChanged(Phase.IDLE))
            return
        with self._lock:
            if self._audio_stuck or self._epoch != epoch:  # stuck, or cancelled while stopping
                return
            self._recording = False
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

    def enqueue(self, wav: bytes, seconds: float, *,
                insert: bool = True, copy_only: bool = False, source_clip: Path | None = None) -> None:
        """Queue a recording for the worker."""
        reemit = None
        with self._lock:
            self._jobs.put(_Job(wav, seconds, self._epoch, time.monotonic(),
                                insert=insert, copy_only=copy_only, source_clip=source_clip))
            if self._busy and self._phase is not Phase.IDLE:
                reemit = (self._phase, self._phase_model, self._jobs.qsize())
        if reemit is not None:
            self._emit(PhaseChanged(*reemit))

    def retry_last_failed(self) -> bool:
        """Re-queue the audio from the most recent failed transcription using current settings.
        Retries copy to the clipboard rather than inserting (so triggering retry from the
        dashboard never types or pastes into whisperer itself), and keep last_failed until
        this same clip succeeds."""
        with self._lock:
            failed = self.last_failed
        if failed is None:
            return False
        path, seconds = failed
        try:
            wav = path.read_bytes()
        except OSError as e:
            self._emit(Notice(f"could not read saved clip {path}: {e}", "error"))
            with self._lock:
                if self.last_failed is not None and self.last_failed[0] == path:
                    self.last_failed = None
            return False
        self.enqueue(wav, seconds, insert=False, copy_only=True, source_clip=path)
        return True

    # ------------------------------------------------------------ processing

    def _work(self, gen: int) -> None:
        self._local.gen = gen
        while not self._stale():
            raw_job = self._jobs.get()
            with self._lock:
                if self._stale():  # cancelled while waiting: hand the job to the new worker
                    self._jobs.put(raw_job)
                    self._jobs.task_done()
                    return
                if isinstance(raw_job, _Job):
                    job = raw_job
                else:  # backwards compatibility for tests putting raw 4-tuples into _jobs
                    wav, seconds, epoch, queued_at = raw_job
                    job = _Job(wav, seconds, epoch, queued_at)
                if job.epoch != self._epoch:  # cancelled after it was queued
                    self._jobs.task_done()
                    continue
                self._busy = True
            try:
                self.process(job.audio, seconds=job.seconds, insert=job.insert,
                             queued_at=job.queued_at, copy_only=job.copy_only,
                             source_clip=job.source_clip)
            except Exception as e:  # never let one bad job kill the worker
                self._emit(Notice(f"unexpected error: {e}", "error"))
                self._set_phase(Phase.IDLE)
            finally:
                with self._lock:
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
                insert: bool = True, queued_at: float | None = None,
                copy_only: bool = False, source_clip: Path | None = None) -> Dictation | None:
        """Transcribe (and maybe clean up and insert) one recording.
        Returns the Dictation, or None if nothing usable came back."""
        # A frozen copy: changes made while this dictation runs apply from the next one.
        s = replace(self.settings, keyterms=list(self.settings.keyterms))
        try:
            return self._process(s, audio, seconds, audio_format, insert, queued_at,
                                 copy_only=copy_only, source_clip=source_clip)
        finally:
            self._set_phase(Phase.IDLE)

    def _process(self, s: Settings, audio: bytes, seconds: float, audio_format: str,
                 insert: bool, queued_at: float | None = None, *,
                 copy_only: bool = False, source_clip: Path | None = None) -> Dictation | None:
        started = time.monotonic()
        queue_s = started - queued_at if queued_at is not None else None
        clip = source_clip
        if clip is None and s.save_dir and audio_format == "wav":  # keep every clip, also when transcription fails
            clip = self._save(Path(s.save_dir), audio)
        self._set_phase(Phase.TRANSCRIBING, s.model)
        t = time.monotonic()
        send, send_format = self._shrink(s, audio, audio_format)
        timeout = stt_timeout(seconds)
        try:
            try:
                res = self._transcribe(send, model=s.model, audio_format=send_format, language=s.language,
                                       keyterms=s.active_keyterms(), prompt=s.prompt, data_policy=s.data_policy, timeout=timeout)
            except TranscriptionError as e:
                if send is audio or e.status != 400:
                    raise
                # The provider may not take this format: the recording as recorded always works.
                res = self._transcribe(audio, model=s.model, audio_format=audio_format, language=s.language,
                                       keyterms=s.active_keyterms(), prompt=s.prompt, data_policy=s.data_policy, timeout=timeout)
                # It did: send this model WAV for the rest of the session instead of asking twice each time.
                self._wav_only.add(s.model)
                self._emit(Notice(f"{s.model} rejected the {send_format} upload ({e}); "
                                  "sent WAV, and will for this model until restart", "warn"))
        except TranscriptionError as e:
            if self._stale():
                return None
            if clip is None and audio_format == "wav":
                clip = self._save(failed_dir(), audio)
            if clip is not None:
                with self._lock:
                    self.last_failed = (clip, seconds)
            kept = f"; the recording is saved at {clip}" if clip else ""
            self._emit(Notice(f"transcription failed: {e}{kept}", "error", retryable=clip is not None))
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
        if clip is not None and s.save_dir:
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
            self._set_phase(Phase.CLEANING, s.cleanup_model)
            usage: dict = {}
            t = time.monotonic()
            try:
                text, problem = self._cleanup(res.text, model=s.cleanup_model, keyterms=s.active_keyterms(),
                                              instructions=s.cleanup_instructions, guide=s.guide(),
                                              reasoning=s.cleanup_reasoning, routing=s.cleanup_routing,
                                              data_policy=s.data_policy, usage=usage)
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
        if source_clip is not None:
            with self._lock:
                if self.last_failed is not None and self.last_failed[0] == source_clip:
                    self.last_failed = None
        inserted = False
        insert_s = None
        if copy_only:
            t = time.monotonic()
            try:
                self._copy(text)
                self._emit(Notice("Retried clip copied to the clipboard. Paste with ⌘V.", "info"))
            except Exception as e:
                self._emit(Notice(f"could not copy retried transcript: {e}", "error"))
                self._sound("error", s.sounds)
            insert_s = time.monotonic() - t
        elif insert:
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
