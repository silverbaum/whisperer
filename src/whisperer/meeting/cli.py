"""`whisperer meetings`: record (`start`), browse, re-run and delete meetings."""

from __future__ import annotations

import argparse
import contextlib
import datetime
import json
import os
import re
import signal
import sys
import threading
import time

import numpy as np

from .. import config, credentials, devices, openrouter, permissions, sounds
from ..config import resolve
from . import capture, query, speakers, store, summary, voices
from . import cleanup as tcleanup
from .chunker import Chunker
from .pipeline import Pipeline
from .store import Meeting

STATUS_EVERY_S = 2.0
STDIN_FD = 0
CHECKPOINT_EVERY_S = 20.0  # how often the chunk being recorded is saved
MIN_CHUNK_S = 180.0  # longer chunks: fewer speaker labels to merge, better diarization
STALL_AFTER_S = 10.0  # no audio buffer for this long: say so on the status line


def _min_chunk_s(max_s: float) -> float:
    """Where the search for a pause to cut at starts; never so late that there is none."""
    return min(MIN_CHUNK_S, max_s / 2)


def _clock(seconds: float) -> str:
    m, s = divmod(int(seconds), 60)
    return f"{m}:{s:02d}" if m < 100 else f"{m // 60}:{m % 60:02d}:{s:02d}"


def _settings() -> dict:
    keyterms = []
    if resolve("use_keyterms")[0]:
        keyterms = config.load_keyterms(None, None, resolve("keyterms")[0])
    return {
        "model": resolve("meeting_model")[0],
        "language": resolve("language")[0],
        "summary_model": resolve("meeting_summary_model")[0],
        "summary_instructions": resolve("meeting_summary_instructions")[0],
        "label_you": resolve("meeting_label_you")[0],
        "cleanup": resolve("meeting_cleanup")[0],
        "cleanup_model": resolve("meeting_cleanup_model")[0] or resolve("cleanup_model")[0],
        "cleanup_instructions": resolve("cleanup_instructions")[0],
        "cleanup_reasoning": resolve("cleanup_reasoning")[0],
        "cleanup_routing": resolve("cleanup_routing")[0],
        "data_policy": resolve("data_policy")[0],
        "keyterms": keyterms,
    }


def _finalize_settings(cfg: dict) -> dict:
    """The part of `_settings()` that `finalize` takes."""
    return {**{k: cfg[k] for k in ("data_policy", "language", "keyterms", "summary_model", "summary_instructions",
                                   "cleanup_instructions", "cleanup_reasoning", "cleanup_routing", "label_you")},
            "cleanup_model": cfg["cleanup_model"] if cfg["cleanup"] else None}


def _microphone(spec: str | None, out) -> tuple[str | None, str | None]:
    """The UID of the microphone to record (None for the system default) and its name."""
    try:
        found = devices.list_inputs()
        chosen = devices.resolve(spec)
    except Exception:  # CoreAudio trouble must not stop the meeting: SCK has its own default
        return None, None
    if chosen is None and spec and spec.casefold() != "default":
        out(f"{spec} isn't connected; using the system default")
    used = chosen or next((d for d in found if d.is_default), None)
    return (chosen.uid or None) if chosen else None, used.name if used else None


KEYTERMS_REFUSED = ("doesn't accept key terms; transcribing without them "
                    "(they still guide the cleanup and the summary)")


def _status_line(elapsed: float, st: dict, stall_s: float | None = None, *,
                 capture_errors: int = 0, capture_error: str | None = None,
                 skew_dropped: int = 0) -> str:
    line = f"recording {_clock(elapsed)} · chunks {st['done']} done, {st['pending']} pending"
    if st["failed"]:
        line += f", {st['failed']} failed"
    if st.get("lost"):
        line += f", {st['lost']} LOST"
    if st["last_text"] and st["last_age_s"] is not None:
        text = " ".join(st["last_text"].split())[:60]  # one line, whatever the transcript holds
        line += f' · last {int(st["last_age_s"])}s ago: "{text}"'
    return " · ".join([line, *_problems(st, stall_s, capture_errors, capture_error, skew_dropped)])


def _problems(st: dict, stall_s: float | None = None, capture_errors: int = 0, capture_error: str | None = None,
              skew_dropped: int = 0) -> list[str]:
    found = []
    if st.get("error"):
        found.append(f"error: {st['error']}")
    if stall_s is not None and stall_s >= STALL_AFTER_S:
        found.append(f"no audio for {int(stall_s)}s")
    if capture_errors:
        found.append(f"capture errors: {capture_errors}" + (f" (last: {capture_error})" if capture_error else ""))
    if skew_dropped:
        found.append(f"{skew_dropped / 16000:.1f}s of late audio dropped")
    return found


def _summarize(meeting: Meeting, transcript: str, *, summary_model: str, summary_instructions: str | None,
               keyterms: list[str] | None = None,
               data_policy: str, api_key: str | None, summarize, out) -> bool:
    if not re.search(r"^\*\*[^*\n]+\*\* \(", transcript, re.M):  # nothing said: don't pay for a call
        meeting.summary_status = "failed: no speech transcribed"
        out("no speech was transcribed; skipped the summary")
        return False
    try:
        text, usage = summarize(transcript, model=summary_model, instructions=summary_instructions, keyterms=keyterms,
                                data_policy=data_policy, api_key=api_key)
    except Exception as e:
        meeting.summary_status = f"failed: {e}"
        out(f"summary failed: {e} (retry with `whisperer meetings summarize N`)")
        return False
    title, text = summary.split_title(text)
    if title and not meeting.title:  # never replace a name the user gave
        meeting.title = title
    config._write_atomic(meeting.summary_path(), text if text.endswith("\n") else text + "\n")
    meeting.summary_status = "ok"
    meeting.cost_summary += openrouter.usage_cost(usage or {}) or 0.0
    return True


def _clean(meeting: Meeting, transcript: str, *, cleanup_model: str, cleanup_instructions: str | None,
           cleanup_reasoning: str = "auto", cleanup_routing: str = "auto", keyterms: list[str] | None = None,
           data_policy: str, api_key: str | None, clean, out) -> str | None:
    """LLM-clean `transcript`; write transcript.md and return its text if any turn could be
    cleaned, else keep transcript.md as it is and return None."""
    res = clean(transcript, model=cleanup_model, instructions=cleanup_instructions, keyterms=keyterms,
                reasoning=cleanup_reasoning, routing=cleanup_routing,
                data_policy=data_policy, api_key=api_key)
    meeting.cost_cleanup += res.cost
    if res.kept == res.turns:
        meeting.cleanup_status = f"failed: {res.problem}"
        out(f"transcript cleanup failed: {res.problem}; kept transcript.md as it was "
            "(retry with `whisperer meetings clean N`)")
        return None
    config._write_atomic(meeting.transcript_path(), res.text)
    if res.kept:
        meeting.cleanup_status = f"partial: {res.kept} of {res.turns} turns kept as transcribed ({res.problem})"
        out(f"transcript cleanup: {res.kept} of {res.turns} turns kept as transcribed ({res.problem})")
    else:
        meeting.cleanup_status = "ok"
    return res.text


def _render(meeting: Meeting) -> str:
    """transcript.md (uncleaned) from the chunks in meta and the stored speaker map."""
    segs = {c.index: [openrouter.Segment(d["start"], d["end"], d["speaker"], d["text"]) for d in c.segments]
            for c in meeting.chunks if c.status == "done"}
    mapping = {}
    for c, ss in segs.items():
        for seg in ss:
            mapping[(c, seg.speaker)] = meeting.speakers.get(f"c{c}:{seg.speaker}", f"Speaker c{c}-{seg.speaker}")
    offsets = {c.index: c.offset_s for c in meeting.chunks}
    gaps = [(c.offset_s, c.duration_s, c.index) for c in meeting.chunks if c.status != "done"]
    return speakers.render(segs, mapping, offsets, gaps, meeting.you)


def _sides(meeting: Meeting) -> dict[tuple[int, int], str]:
    return {(c.index, int(s)): side for c in meeting.chunks for s, side in c.sides.items()}


def _keep_you(before: dict[str, str], you: list[str], after: dict[str, str]) -> list[str]:
    """The user's choice after the speakers were numbered again: the labels that now cover
    the same (chunk, speaker) pairs."""
    return sorted({after[pair] for pair, who in before.items() if who in you and pair in after})


def finalize(
    meeting: Meeting,
    *,
    model: str,
    data_policy: str,
    summary_model: str,
    summary_instructions: str | None = None,
    keyterms: list[str] | None = None,
    language: str | None = None,
    api_key: str | None = None,
    pipeline_factory=Pipeline,
    reconcile=speakers.reconcile,
    summarize=summary.summarize,
    cleanup_model: str | None = None,
    cleanup_instructions: str | None = None,
    cleanup_reasoning: str = "auto",
    cleanup_routing: str = "auto",
    clean=tcleanup.clean_transcript,
    label_you: bool = True,
    out=print,
) -> int:
    """Re-transcribe chunks that are not done (from their audio on disk), merge speakers,
    write transcript.md (LLM-cleaned when `cleanup_model` is set) and summary.md. Returns 1 if a chunk or the summary still failed."""
    ok = True
    if meeting.ended is None and meeting.chunks:  # a crashed run never recorded its length or end
        meeting.duration_s = max(c.offset_s + c.duration_s for c in meeting.chunks)
        with contextlib.suppress(ValueError):
            start = datetime.datetime.fromisoformat(meeting.started)
            meeting.ended = (start + datetime.timedelta(seconds=meeting.duration_s)).isoformat()
        store.save_meta(meeting)
    todo = [c.index for c in meeting.chunks if c.status != "done"]
    if todo:
        out(f"transcribing {len(todo)} chunk(s) again…")
        pipe = pipeline_factory(meeting, model=model, data_policy=data_policy, keyterms=keyterms,
                                language=language, api_key=api_key)
        for index in todo:
            pipe.retry(index)
        pipe.join()
        if pipe.status().get("keyterms_refused"):
            out(f"{model} {KEYTERMS_REFUSED}")
    for c in meeting.chunks:
        if c.status != "done":
            ok = False
            out(f"chunk {c.index} ({_clock(c.offset_s)}) is missing from the transcript: {c.error or c.status}")
    segs = {c.index: [openrouter.Segment(d["start"], d["end"], d["speaker"], d["text"]) for d in c.segments]
            for c in meeting.chunks if c.status == "done"}
    sides = _sides(meeting)
    try:
        found, cost = voices.match(segs, lambda index: store.chunk_samples(meeting, index), sides=sides,
                                   model=model, data_policy=data_policy, api_key=api_key)
        mapping, merged = speakers.by_voice(segs, found), True
        meeting.cost_stt += cost
    except Exception as e:  # never lose the transcript over this
        out(f"could not match the speakers by voice ({e}); going by what they say, which is less reliable")
        mapping, merged, merge_usage = reconcile(segs, sides=sides, model=summary_model, data_policy=data_policy,
                                                 api_key=api_key)
        meeting.cost_summary += openrouter.usage_cost(merge_usage or {}) or 0.0
    if not merged:
        out("speaker merge failed; kept per-chunk labels")
    before, meeting.speakers = meeting.speakers, {f"c{c}:{s}": who for (c, s), who in mapping.items()}
    if meeting.you is not None:
        meeting.you = _keep_you(before, meeting.you, meeting.speakers)
    elif label_you and merged and (who := speakers.find_you(segs, mapping, sides)):
        meeting.you = [who]
        out(f'labelled {who} "You": the only voice on your microphone '
            f"(if that's wrong: `whisperer meetings you {meeting.id} none`)")
    transcript = _render(meeting)
    config._write_atomic(meeting.transcript_path(), transcript)
    if any(segs.values()):
        if cleanup_model:
            transcript = _clean(meeting, transcript, cleanup_model=cleanup_model,
                                cleanup_instructions=cleanup_instructions, cleanup_reasoning=cleanup_reasoning,
                                cleanup_routing=cleanup_routing, keyterms=keyterms, data_policy=data_policy,
                                api_key=api_key, clean=clean, out=out) or transcript
        ok = _summarize(meeting, transcript, summary_model=summary_model,
                        summary_instructions=summary_instructions, keyterms=keyterms, data_policy=data_policy,
                        api_key=api_key, summarize=summarize, out=out) and ok
    else:
        meeting.summary_status = "failed: no speech in the transcript"
        out("no speech was transcribed; skipped the summary")
        ok = False
    config._write_atomic(meeting.raw_transcript_path(), _raw_transcript(meeting))
    store.save_meta(meeting)
    return 0 if ok else 1


def _raw_transcript(meeting: Meeting) -> str:
    """transcript.raw.md rebuilt from meta, so retried chunks don't leave stale GAP lines."""
    lines = []
    for c in meeting.chunks:
        if c.status == "done":
            lines += [f"[c{c.index} sp{d['speaker']}] {d['text']}" for d in c.segments]
        else:
            lines.append(f"[c{c.index} GAP] {c.error or c.status}")
    return "".join(line + "\n" for line in lines)


class Runner:
    def __init__(self, *, capture_factory=capture.SCKCapture, play=sounds.play, pipeline_factory=Pipeline,
                 reconcile=speakers.reconcile, summarize=summary.summarize, clean=tcleanup.clean_transcript,
                 out=print, ask=None, emit=None) -> None:
        """`emit` gets events (dicts) instead of `out` getting text, and nothing is asked:
        started {id, microphone}, level {level}, status {elapsed_s, done, pending, failed, lost,
        excerpt, warning}, finishing, message {text}, finished {id, name, you_open}."""
        self._emit = emit
        self._capture_factory = capture_factory
        self._play = play
        self._pipeline_factory = pipeline_factory
        self._reconcile = reconcile
        self._summarize = summarize
        self._clean = clean
        self._out = out
        self._ask = ask
        self._inplace = False  # a status line is on screen without its newline
        self.meeting: Meeting | None = None
        self._held = None  # the meeting's own lock file

    def _say(self, message: str) -> None:
        if self._emit:
            self._emit({"event": "message", "text": message})
            return
        with contextlib.suppress(OSError):  # the terminal may be gone; the meeting matters more
            if self._inplace:
                sys.stdout.write("\n")
                self._inplace = False
            self._out(message)

    def _status(self, line: str) -> None:
        with contextlib.suppress(OSError):
            if sys.stdout.isatty():  # redraw in place instead of scrolling every 2 s
                sys.stdout.write(f"\r{line}\x1b[K")
                sys.stdout.flush()
                self._inplace = True
            else:
                self._out(line)

    def run(self, title: str | None, stop: threading.Event, device: str | None = None) -> int:
        from ..cli import _lock

        out = self._say
        if not capture.available():
            out("meetings need macOS 15 or newer")
            return 1
        for needed in ("screen_recording", "microphone"):
            if getattr(permissions, needed)() is False:
                perm = permissions.PERMISSIONS[needed]
                out(f"{permissions.summary([perm])}: System Settings → Privacy & Security → {perm.name}, "
                    "then run `whisperer meetings start` again (restart the terminal if it keeps failing)")
                permissions.request(needed)
                return 1
        cfg = _settings()
        key = credentials.get_api_key()
        if not key:
            out("no OpenRouter API key: run `whisperer key set`")
            return 1
        if problem := openrouter.meeting_model_problem(cfg["model"], cfg["data_policy"], key):
            out(problem)
            return 1
        if warning := openrouter.summary_model_warning(cfg["summary_model"], cfg["data_policy"], key):
            out(warning)
        lock = _lock("meeting.lock")
        if lock is None:
            out("another meeting is already running")
            return 1
        try:
            rc = self._record(title, stop, cfg, key, device or resolve("device")[0])
        finally:
            if self._held:
                self._held.close()
            lock.close()
        # Everything is written and unlocked; the name can wait for the user.
        if (meeting := self.meeting) is not None and meeting.ended:
            if self._emit:
                self._emit({"event": "finished", "id": meeting.id,
                            "name": query.display_name(meeting) or meeting.id,
                            "you_open": bool(cfg["label_you"] and meeting.you is None and _on_mic(meeting))})
                return rc
            name = self._name(meeting)
            if cfg["label_you"]:
                self._ask_you(store.load_meta(meeting.path))
            n = next((i for i, x in enumerate(store.list_meetings(), 1) if x.id == meeting.id), "?")
            out(f"saved as meeting {n}: {name} (saved to {meeting.path})")
        return rc

    def _record(self, title, stop, cfg, key, device) -> int:
        out = self._say
        if stop.is_set():  # Ctrl-C during the checks: no meeting folder yet
            out("stopped before recording started")
            return 1
        sounds_on = bool(resolve("sounds")[0])
        mic_uid, mic_name = _microphone(device, out)
        if mic_name and not self._emit:
            out(f"microphone: {mic_name}")
        meeting = self.meeting = store.create(datetime.datetime.now(), title=title, model=cfg["model"],
                                              summary_model=cfg["summary_model"])
        self._held = store.acquire(meeting)
        pipe = self._pipeline_factory(meeting, model=cfg["model"], data_policy=cfg["data_policy"],
                                      keyterms=cfg["keyterms"], language=cfg["language"], api_key=key)
        max_s = float(resolve("meeting_chunk_seconds")[0])
        chunker = Chunker(pipe.submit, min_s=_min_chunk_s(max_s), max_s=max_s)
        level = 0.0  # of the loudest buffer since the last level event

        def feed(channel, samples, pts_s) -> None:
            nonlocal level
            if self._emit and len(samples):
                level = max(level, float(np.sqrt(np.mean(np.square(samples)))))
            chunker.feed(channel, samples, pts_s)

        cap = self._capture_factory(feed, mic_uid=mic_uid)
        try:
            cap.start()
            self._play("start", sounds_on)
        except capture.CaptureError as e:
            pipe.join()
            store.delete(meeting)
            self.meeting = None
            self._play("error", sounds_on)
            out(f"could not start capturing: {e}")
            return 1
        if self._emit:
            self._emit({"event": "started", "id": meeting.id, "microphone": mic_name})
        t0 = time.monotonic()
        next_status, next_save = t0 + STATUS_EVERY_S, t0 + CHECKPOINT_EVERY_S
        interrupted = False
        try:
            while not stop.is_set():
                cap.pump(0.1 if self._emit else 0.2)
                if self._emit:
                    self._emit({"event": "level", "level": round(level, 4)})
                    level = 0.0
                if err := getattr(cap, "error", None):
                    out(f"capture stopped: {err}; finishing with what was recorded")
                    break
                now = time.monotonic()
                if now >= next_save:
                    if chunk := chunker.snapshot():
                        pipe.checkpoint(chunk)
                    next_save = now + CHECKPOINT_EVERY_S
                if now >= next_status:
                    st = pipe.status()
                    if chunker.last_error and not st.get("error"):
                        st["error"] = chunker.last_error
                    last = getattr(cap, "last_buffer", None)
                    trouble = dict(stall_s=now - (last if last is not None else t0),
                                   capture_errors=getattr(cap, "callback_errors", 0) or 0,
                                   capture_error=getattr(cap, "callback_error", None),
                                   skew_dropped=chunker.skew_dropped)
                    if self._emit:
                        self._emit({"event": "status", "elapsed_s": round(now - t0, 1),
                                    **{k: st.get(k) for k in ("done", "pending", "failed", "lost", "excerpt")},
                                    "warning": " · ".join(_problems(st, **trouble)) or None})
                    else:
                        self._status(_status_line(now - t0, st, **trouble))
                    next_status += STATUS_EVERY_S
        except KeyboardInterrupt:
            interrupted = True
        finally:
            if self._emit:
                self._emit({"event": "finishing"})
            # a second Ctrl-C or a failing step must not skip the rest: keep what was recorded
            for step in (cap.stop, chunker.flush, pipe.join):
                try:
                    step()
                except KeyboardInterrupt:
                    interrupted = True
                except Exception as e:
                    out(f"warning: {type(e).__name__}: {e}")
            meeting.duration_s = time.monotonic() - t0
            meeting.ended = datetime.datetime.now().isoformat()
            try:
                store.save_meta(meeting)
            except Exception as e:
                out(f"warning: could not save meta.json: {e}")
            self._play("stop", sounds_on)
        if self._inplace:
            out("")  # end the in-place status line
        if pipe.status().get("keyterms_refused"):
            out(f"{cfg['model']} {KEYTERMS_REFUSED}")
        if chunker.last_error:
            out(f"warning: a chunk could not be saved ({chunker.last_error})")
        if not meeting.chunks:
            store.delete(meeting)
            self.meeting = None
            out("nothing was recorded; removed the empty meeting")
            return 1
        if interrupted:
            raise KeyboardInterrupt
        return finalize(meeting, model=cfg["model"], **_finalize_settings(cfg), api_key=key,
                        pipeline_factory=self._pipeline_factory, reconcile=self._reconcile,
                        summarize=self._summarize, clean=self._clean, out=out)

    def _ask_you(self, meeting: Meeting) -> None:
        """Several people in the room, or nobody on a call: only the user can say which one they are."""
        choices = _on_mic(meeting)
        if meeting.you is not None or not choices or (self._ask is None and not sys.stdin.isatty()):
            return
        for who, quote in choices:
            self._say(f"  {who}: {quote}")
        try:
            answer = (self._ask or input)("Which speaker is you? Number, or Enter to skip: ")
        except (EOFError, OSError, KeyboardInterrupt):
            return
        if not answer.strip():
            return
        with contextlib.ExitStack() as stack:
            held = store.acquire(meeting)
            if held is None:
                self._say("not labelled: the meeting is being processed by another whisperer")
                return
            stack.callback(held.close)
            if not _set_you(meeting, answer.split(), self._say) or not meeting.you:
                return
            cfg = _settings()  # the summary was written without knowing who "You" is
            _summarize(meeting, meeting.transcript_path().read_text(encoding="utf-8"),
                       summary_model=cfg["summary_model"], summary_instructions=cfg["summary_instructions"],
                       keyterms=cfg["keyterms"], data_policy=cfg["data_policy"], api_key=credentials.get_api_key(),
                       summarize=self._summarize, out=self._say)
            store.save_meta(meeting)

    def _name(self, meeting: Meeting) -> str:
        """Ask for a name (default: the list's automatic name); save it as the title if typed."""
        default = query.display_name(meeting) or meeting.id
        ask = self._ask or _prompt_name
        try:
            answer = ask(default)
        except (EOFError, OSError, KeyboardInterrupt):
            answer = ""
        answer = (answer or "").strip()
        if answer:
            held = store.acquire(meeting)  # another process may have changed it while we waited
            try:
                if held is None:
                    raise RuntimeError("the meeting is being processed by another whisperer")
                meeting = store.load_meta(meeting.path)
                meeting.title = answer
                store.save_meta(meeting)
            except Exception as e:
                self._out(f"warning: could not save the name: {e}")
            finally:
                if held:
                    held.close()
        return answer or default


def _print_event(event: dict) -> None:
    with contextlib.suppress(OSError, ValueError):  # the reader may be gone; the meeting matters more
        sys.stdout.write(json.dumps(event) + "\n")
        sys.stdout.flush()


def cmd_meeting(args: argparse.Namespace) -> int:
    """Record a meeting. With `args.events` a front end is reading (meeting/session.py): JSON lines
    go to stdout, and "stop" on stdin, or stdin closing because the front end is gone, ends it."""
    stop = threading.Event()
    events = getattr(args, "events", False)
    runner = Runner(emit=_print_event) if events else Runner()
    say = runner._say if events else print

    def on_sigint(signum, frame):
        if stop.is_set():
            raise KeyboardInterrupt
        stop.set()
        say("finishing… (Ctrl-C again to quit now)")

    terminated = False

    def on_sigterm(signum, frame):  # logout, shutdown, `kill`: finish; asked twice, quit now
        nonlocal terminated
        if terminated:
            raise KeyboardInterrupt
        terminated = True
        stop.set()

    streams = sys.stdin, sys.stdout, sys.stderr
    devnull = None

    def on_sighup(*_):  # the terminal or front end is gone: finish without it
        nonlocal devnull
        stop.set()
        if devnull is None:  # any print to a closed terminal would raise
            devnull = open(os.devnull, "r+")
            sys.stdin = sys.stdout = sys.stderr = devnull

    def watch_stdin():
        # os.read, not sys.stdin: a thread blocked in a buffered read aborts the interpreter at exit
        while True:
            try:
                data = os.read(STDIN_FD, 64)
            except OSError:
                data = b""
            if not data:
                on_sighup()
                return
            if b"stop" in data:
                stop.set()

    previous = {s: signal.signal(s, h) for s, h in (
        (signal.SIGINT, on_sigint), (signal.SIGTERM, on_sigterm), (signal.SIGHUP, on_sighup))}
    if events:
        threading.Thread(target=watch_stdin, daemon=True, name="whisperer-meeting-stdin").start()
    try:
        return runner.run(args.title, stop, getattr(args, "device", None))
    except KeyboardInterrupt:
        m = runner.meeting
        if m is None:
            say("stopped")
        else:
            ids = [x.id for x in store.list_meetings()]
            n = ids.index(m.id) + 1 if m.id in ids else "N"
            say(f"stopped; audio kept in {m.path}, run `whisperer meetings finalize {n}`")
        return 130
    finally:
        for signum, handler in previous.items():
            signal.signal(signum, handler)
        if devnull is not None:
            sys.stdin, sys.stdout, sys.stderr = streams
            devnull.close()


def _prompt_name(default: str) -> str:
    if not sys.stdin.isatty():
        return ""
    return input(f"Name [{default}]: ")


HELP = {
    "start": "record microphone + system audio until Ctrl-C, then write the transcript and summary.",
    "list": "list meetings: number, date, length, cost, title (the default); --since 7d limits to recent ones.",
    "show": "print transcript turns for meeting N (or `latest`), optionally from --from TIME to --to TIME.",
    "search": "search across meetings' transcripts and summaries.",
    "summary": "print summary.md for meeting N.",
    "transcript": "print the (cleaned) transcript.md for meeting N.",
    "clean": "redo the LLM cleanup of meeting N's transcript from the stored chunks.",
    "summarize": "redo the summary of meeting N from its current transcript.md.",
    "finalize": "retry failed chunks, then redo transcript, cleanup and summary.",
    "you": "say which speaker in meeting N is you (`you N 2`, `you N none`), or show the choices.",
    "delete": "delete meeting N's folder, audio included; asks first unless --yes.",
    "help": "explain the actions; `meetings help ACTION` gives details.",
}

HELP_LONG = {
    "start": "Records your microphone and the system audio until Ctrl-C, transcribing with speaker labels "
             "in chunks as it goes. When you stop it merges speakers, writes transcript.md (LLM-cleaned) "
             "and summary.md. Costs one STT request per chunk plus the speaker-merge, cleanup and summary calls.",
    "list": "Lists recorded meetings with their number N, date, length, total cost and title or first summary line. "
            "Use N with the other actions. `--since WHEN` shows only meetings started since WHEN: a relative "
            "duration like 7d, 24h or 30m, or a date YYYY-MM-DD. Numbers stay the same as in the full list. "
            "No network, no cost.",
    "show": "Prints transcript turns for meeting N (or `latest`, the newest meeting) in the same format as "
            "transcript.md. `--from TIME` and `--to TIME` limit it to a range of the call, as offsets from its "
            "start (M:SS, H:MM:SS or seconds); `--speaker NAME` keeps only that speaker. Local only, no cost.",
    "search": "Searches every meeting's transcript and summary for the words given (all must match, fuzzy on "
              "prefixes and one-letter typos) and prints the best matches with their meeting number, date, title "
              "and snippets. `--since WHEN` limits to recent meetings, `--limit N` to N matches (default 10). "
              "Local only, no cost.",
    "summary": "Prints summary.md (summary and action items) for meeting N. Local only, no cost.",
    "transcript": "Prints transcript.md for meeting N: speaker-labelled and LLM-cleaned (transcript.raw.md keeps "
                  "the untouched per-chunk record; if cleanup failed this is the uncleaned text). Local only, no cost.",
    "clean": "Re-renders the transcript from the chunks stored in meta.json and the saved speaker names, runs "
             "the LLM cleanup again (meeting_cleanup_model, cleanup_instructions) and rewrites transcript.md. Use it "
             "when cleanup failed or after changing the model. Does not re-transcribe or redo the summary. "
             "Costs one chat request per ~6000 characters of transcript.",
    "summarize": "Writes summary.md again from the existing transcript.md. Use it after a failed summary or after "
                 "changing meeting_summary_model or its instructions. Costs one chat request over the transcript.",
    "finalize": "Re-transcribes chunks that failed or are missing, merges speakers, rewrites transcript.md "
                "(LLM cleanup) and the summary. Costs one STT request per unfinished chunk plus the cleanup "
                "and summary calls.",
    "you": "Shows speaker 2 as \"You\" in meeting N's transcript (`meetings you N 2`; several: `1 3`), or nobody "
           "(`none`). Without a speaker it lists them with a quote each. whisperer does this by itself when only "
           "one voice was on the microphone during a call; `meeting_label_you = false` turns that off. The summary "
           "keeps its old labels until `meetings summarize N`. Local only, no cost.",
    "delete": "Deletes the whole meeting folder: transcript, summary and the audio. It cannot be undone, so it "
              "asks first; `--yes` skips the question. No cost.",
    "help": "`whisperer meetings help` lists every action; `whisperer meetings help ACTION` explains one. "
            "Needs no API key.",
}


def _help(topic: str | None, out) -> int:
    if not topic:
        for name, text in HELP.items():
            out(f"{name:<11} {text}")
        out("\nDetails: `whisperer meetings help ACTION`")
        return 0
    if topic not in HELP_LONG:
        out(f"unknown action {topic!r}; choose from: {', '.join(HELP)}")
        return 1
    out(f"whisperer meetings {topic}{'' if topic in ('start', 'list', 'search', 'help') else ' N'}\n\n{HELP_LONG[topic]}")
    return 0


_SINCE = re.compile(r"^(\d+)([smhdw])$")


def _since_cutoff(value: str, now: datetime.datetime | None = None) -> datetime.datetime:
    """Start of the --since window: a relative duration (7d, 24h, 30m, 90s, 2w) or YYYY-MM-DD."""
    v = value.strip().lower()
    m = _SINCE.match(v)
    if m:
        n = int(m.group(1))
        unit = m.group(2)
        delta = {"s": datetime.timedelta(seconds=n), "m": datetime.timedelta(minutes=n),
                 "h": datetime.timedelta(hours=n), "d": datetime.timedelta(days=n),
                 "w": datetime.timedelta(weeks=n)}[unit]
        return (now or datetime.datetime.now()) - delta
    try:
        day = datetime.date.fromisoformat(v)
    except ValueError:
        raise ValueError(f"bad --since {value!r}: use 7d, 24h, 30m or YYYY-MM-DD") from None
    return datetime.datetime.combine(day, datetime.time.min)


def _list(out, since: str | None = None) -> int:
    meetings = store.list_meetings()
    if not meetings:
        out("no meetings yet; record one with `whisperer meetings start`")
        return 0
    cutoff = None
    if since:
        try:
            cutoff = _since_cutoff(since)
        except ValueError as e:
            out(str(e))
            return 1
    shown = 0
    for i, m in enumerate(meetings, 1):
        if cutoff is not None and not query.started_since(m, cutoff):
            continue
        when = m.started[:16].replace("T", " ")
        mins, secs = divmod(int(query.length_s(m)), 60)
        note = ""
        if found := query.attention(m):
            note, action = found
            note += f": `whisperer meetings {action} {i}`" if action else ""
        out(f"{i:>3}  {when}  {mins:02d}:{secs:02d}  ${m.cost_stt + m.cost_summary + m.cost_cleanup:.2f}  "
            f"{query.display_name(m)}{f'  ({note})' if note else ''}".rstrip())
        shown += 1
    if cutoff is not None and not shown:
        out(f"no meetings since {since}")
    return 0


def _offset_arg(value: str) -> float:
    """Offset into a call: M:SS, H:MM:SS or plain seconds."""
    v = value.strip()
    if v.isdigit():
        return float(v)
    parts = v.split(":")
    if 1 < len(parts) <= 3 and all(p.isdigit() for p in parts):
        total = 0
        for p in parts:
            total = total * 60 + int(p)
        return float(total)
    raise ValueError(f"bad time {value!r}: use M:SS, H:MM:SS or seconds")


def _show(meeting: Meeting, *, from_s: float | None, to_s: float | None,
          speaker: str | None, out) -> int:
    try:
        text = meeting.transcript_path().read_text(encoding="utf-8", errors="replace")
    except OSError:
        out(f"{meeting.id} has no transcript.md yet; try `whisperer meetings finalize {meeting.id}`")
        return 1
    turns = query.select(query._parse_transcript(text), start_s=from_s, end_s=to_s, speaker=speaker,
                         length=query.length_s(meeting))
    if not turns:
        out(f"no turns in {meeting.id} match")
        return 0
    for t in turns:
        if t["speaker"] is None:
            out(f"*[{t['text']}]*")
        else:
            out(f"**{t['speaker']}** ({speakers.stamp(t['offset_s'])}) {t['text']}")
    return 0


def _search(text: str, *, since: str | None, limit: int, out) -> int:
    cutoff = None
    if since:
        try:
            cutoff = _since_cutoff(since)
        except ValueError as e:
            out(str(e))
            return 1
    try:
        hits = query.search(text, limit=limit, since=cutoff)
    except query.QueryError as e:
        out(str(e))
        return 1
    if not hits:
        out(f"no matches for {text!r}")
        return 0
    listed = {m.id: (i, query.display_name(m)) for i, m in enumerate(store.list_meetings(), 1)}
    for h in hits:
        n, name = listed.get(h["id"], ("?", h["title"] or ""))
        out(f"{n:>3}  {h['started'][:16].replace('T', ' ')}  {name}".rstrip())
        for s in h["snippets"]:
            where = s["source"] + (f" {speakers.stamp(_offset_arg(s['offset']))}" if s["offset"] else "")
            out(f"       [{where}] {s['text']}")
    return 0


def cmd_meetings(args: argparse.Namespace, *, out=print, pipeline_factory=Pipeline,
                 reconcile=speakers.reconcile, summarize=summary.summarize,
                 clean=tcleanup.clean_transcript, ask=None) -> int:
    action = args.action
    if action == "help":
        return _help(getattr(args, "n", None), out)
    if action == "start":
        return cmd_meeting(args)
    if action == "list":
        return _list(out, getattr(args, "since", None))
    if action == "search":
        text = " ".join(getattr(args, "query", None) or [])
        return _search(text, since=getattr(args, "since", None), limit=getattr(args, "limit", 10), out=out)
    if not args.n:
        out(f"`whisperer meetings {action}` needs a meeting number (see `whisperer meetings`)")
        return 1
    try:
        meeting = store.resolve(args.n)
    except store.MeetingNotFound as e:
        out(str(e))
        return 1
    if action == "show":
        try:
            from_s = _offset_arg(args.from_) if getattr(args, "from_", None) else None
            to_s = _offset_arg(args.to_) if getattr(args, "to_", None) else None
        except ValueError as e:
            out(str(e))
            return 1
        return _show(meeting, from_s=from_s, to_s=to_s, speaker=getattr(args, "speaker", None), out=out)
    if action in ("summary", "transcript"):
        path = meeting.summary_path() if action == "summary" else meeting.transcript_path()
        try:
            out(path.read_text(encoding="utf-8").rstrip("\n"))
        except OSError:
            fix = "finalize" if action == "transcript" else "summarize"
            out(f"{meeting.id} has no {path.name} yet; try `whisperer meetings {fix} {args.n}`")
            return 1
        return 0
    if action == "you" and not getattr(args, "speaker", None):
        for who, quote in _voices(meeting):
            out(f"{who}{' (You)' if who in (meeting.you or []) else ''}: {quote}")
        return 0
    if store.busy(meeting):
        return _in_use(meeting, args.n, out)
    if action == "delete" and not getattr(args, "yes", False):
        if ask is None and not sys.stdin.isatty():
            out("deleting can't be undone; add --yes to delete without being asked")
            return 1
        if not _confirm_delete(meeting, ask or input):
            out("not deleted")
            return 1
    held = store.acquire(meeting)  # from here on nothing else may change it
    if held is None:
        return _in_use(meeting, args.n, out)
    try:
        return _change(action, store.load_meta(meeting.path), args.n, out=out, pipeline_factory=pipeline_factory,
                       reconcile=reconcile, summarize=summarize, clean=clean, who=getattr(args, "speaker", None))
    finally:
        held.close()


def _in_use(meeting: Meeting, n: str, out) -> int:
    out(f"meeting {n} is still {'being processed' if meeting.ended else 'recording'}")
    return 1


def _confirm_delete(meeting: Meeting, ask) -> bool:
    name = query.display_name(meeting)
    try:
        answer = ask(f"Delete the meeting of {meeting.started[:16].replace('T', ' ')}"
                     f"{f' ({name})' if name else ''}, audio included? [y/N] ")
    except (EOFError, KeyboardInterrupt):
        return False
    return answer.strip().lower() in ("y", "yes")


def _on_mic(meeting: Meeting) -> list[tuple[str, str]]:
    """The speakers who used the microphone, each with a quote."""
    who = {meeting.speakers.get(f"c{c}:{s}") for (c, s), side in _sides(meeting).items() if side == "mic"}
    return [(name, quote) for name, quote in _voices(meeting) if name in who]


def _voices(meeting: Meeting) -> list[tuple[str, str]]:
    """Each speaker's label and the longest thing they said, to recognise them by."""
    best: dict[str, str] = {}
    for c in meeting.chunks:
        for d in c.segments:
            who = meeting.speakers.get(f"c{c.index}:{d['speaker']}")
            if who and len(d["text"]) > len(best.get(who, "")):
                best[who] = d["text"]
    return [(who, f'"{t if len(t) <= 100 else t[:99] + "…"}"')
            for who, t in sorted(best.items(), key=lambda b: [int(x) for x in re.findall(r"\d+", b[0])])]


_HEADER = re.compile(r"^\*\*[^*\n]+\*\* \(\d[\d:]*\)", re.M)


def _set_you(meeting: Meeting, words: list[str], out) -> bool:
    """Make the named speakers "You" in meta and in transcript.md, whose cleaned text stays."""
    known = list(dict.fromkeys(meeting.speakers.values()))
    wanted = [w.casefold() for w in " ".join(words).replace(",", " ").split() if w.casefold() != "speaker"]
    you = [] if wanted == ["none"] else [w for w in known if w.casefold().removeprefix("speaker ") in wanted]
    if wanted != ["none"] and len(you) != len(set(wanted)):
        out(f"no such speaker; choose from {', '.join(sorted(known))}, or none")
        return False
    meeting.you = you
    headers = _HEADER.findall(_render(meeting))
    text = meeting.transcript_path().read_text(encoding="utf-8")
    if len(_HEADER.findall(text)) != len(headers):
        out("transcript.md has been edited, so its labels stay; `whisperer meetings clean N` writes it again")
    else:
        it = iter(headers)
        config._write_atomic(meeting.transcript_path(), _HEADER.sub(lambda _: next(it), text))
    store.save_meta(meeting)
    return True


def _change(action: str, meeting: Meeting, n: str, *, out, pipeline_factory, reconcile, summarize, clean,
            who: list[str] | None = None) -> int:
    """The actions that write to a meeting; the caller holds its lock."""
    if action == "you":
        if not meeting.speakers or not meeting.transcript_path().exists():
            out(f"{meeting.id} has no transcript yet; try `whisperer meetings finalize {n}`")
            return 1
        if not _set_you(meeting, who or [], out):
            return 1
        out(f"{', '.join(meeting.you) or 'nobody'} is now You; `whisperer meetings summarize {n}` updates the summary too")
        return 0
    if action == "delete":
        store.delete(meeting)
        out(f"deleted {meeting.path}")
        return 0
    key = credentials.get_api_key()
    if not key:
        out("no OpenRouter API key: run `whisperer key set`")
        return 1
    cfg = _settings()
    if action == "finalize":
        rc = finalize(meeting, model=meeting.model or cfg["model"], **_finalize_settings(cfg), api_key=key,
                      pipeline_factory=pipeline_factory, reconcile=reconcile, summarize=summarize,
                      clean=clean, out=out)
        out(f"saved to {meeting.path}")
        return rc
    if action == "clean":  # only the cleanup pass, over a fresh render of the chunks in meta
        if not any(c.status == "done" and c.segments for c in meeting.chunks):
            out(f"{meeting.id} has no transcribed speech to clean; run `whisperer meetings finalize {n}`")
            return 1
        done = _clean(meeting, _render(meeting), cleanup_model=cfg["cleanup_model"],
                      cleanup_instructions=cfg["cleanup_instructions"],
                      cleanup_reasoning=cfg["cleanup_reasoning"], cleanup_routing=cfg["cleanup_routing"],
                      keyterms=cfg["keyterms"], data_policy=cfg["data_policy"],
                      api_key=key, clean=clean, out=out) is not None
        store.save_meta(meeting)
        if done:
            out(f"saved to {meeting.transcript_path()}")
        return 0 if done else 1
    try:  # summarize: only the summary pass, over the transcript as it is
        transcript = meeting.transcript_path().read_text(encoding="utf-8")
    except OSError:
        out(f"{meeting.id} has no transcript.md yet; run `whisperer meetings finalize {n}` first")
        return 1
    done = _summarize(meeting, transcript, summary_model=cfg["summary_model"],
                      summary_instructions=cfg["summary_instructions"], keyterms=cfg["keyterms"],
                      data_policy=cfg["data_policy"], api_key=key, summarize=summarize, out=out)
    store.save_meta(meeting)
    if done:
        out(f"saved to {meeting.summary_path()}")
    return 0 if done else 1
