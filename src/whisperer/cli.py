"""whisperer: push-to-talk transcription through OpenRouter STT models."""

from __future__ import annotations

import argparse
import os
import queue
import subprocess
import sys
import threading
from datetime import datetime
from pathlib import Path

from .config import (CONFIG_FILE, KEYTERMS_FILE, OPTIONS, SAMPLES_DIR, env_name, load_config,
                     parse_value, resolve, set_value, load_keyterms)
from .openrouter import TranscriptionError, transcribe_full

MIN_SECONDS = 0.3

SOUNDS = {
    "start": "/System/Library/Sounds/Tink.aiff",
    "stop": "/System/Library/Sounds/Pop.aiff",
    "error": "/System/Library/Sounds/Basso.aiff",
}


def log(msg: str) -> None:
    # \r\033[K wipes a half-drawn recording animation so lines don't mix.
    clear = "\r\033[K" if sys.stderr.isatty() else ""
    print(f"{clear}whisperer: {msg}", file=sys.stderr, flush=True)


def fmt_cost(cost: float | None) -> str:
    return "n/a" if cost is None else f"${cost:.5f}"


def play(name: str, enabled: bool) -> None:
    path = SOUNDS.get(name)
    if enabled and sys.platform == "darwin" and path and os.path.exists(path):
        subprocess.Popen(["afplay", path], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def keyterms_from(args: argparse.Namespace) -> list[str]:
    terms = load_keyterms(args.keyterm, args.keyterms_file, resolve("keyterms")[0])
    if terms:
        log(f"{len(terms)} keyterms loaded")
    return terms


def maybe_cleanup(args: argparse.Namespace, text: str, keyterms: list[str]) -> tuple[str, float | None]:
    """Run the optional LLM cleanup; falls back to the raw text on any problem.
    Returns (text, cleanup cost in USD or None)."""
    if not args.cleanup or not text:
        return text, None
    from .cleanup import cleanup

    usage: dict = {}
    out, problem = cleanup(text, model=args.cleanup_model, keyterms=keyterms, usage=usage,
                           instructions=args.cleanup_instructions, reasoning=args.cleanup_reasoning)
    if problem:
        log(f"cleanup {problem}; using raw transcript")
    elif out != text:
        log(f"raw: {text}")
    cost = usage.get("cost")
    return out, float(cost) if cost is not None else None


def cost_line(stt: float | None, cleaned: float | None, cleanup_on: bool) -> str:
    known = [c for c in (stt, cleaned) if c is not None]
    total = f"${sum(known):.5f}" if known else "n/a"
    if not cleanup_on:
        return f"cost {total}"
    return f"cost {total} (transcription {fmt_cost(stt)} + cleanup {fmt_cost(cleaned)})"


def pick_device(args: argparse.Namespace) -> str | None:
    """Work out which input device spec to use for this session.

    Precedence: --device, WHISPERER_DEVICE, then config. With --choose-device,
    or on first launch from a terminal, ask interactively."""
    from .devices import choose_interactive, list_inputs

    saved, source = resolve("device")
    spec = args.device or saved
    first_launch = source == "default" and not args.device and sys.stdin.isatty() and len(list_inputs()) > 1
    if args.choose_device or first_launch:
        if first_launch:
            print("Which microphone should whisperer use? (change later with `whisperer devices select`)")
        choice = choose_interactive(spec)
        if first_launch:
            choice = choice or "default"
            set_value("device", choice)
            print(f"Saved: {choice}\n")
        elif choice:
            if input("Save as default? (y/N) ").strip().lower() == "y":
                set_value("device", choice)
        spec = choice or spec
    return spec


def resolve_device(spec: str | None) -> int | None:
    """Spec -> sounddevice index, logging a fallback if the device is missing."""
    from .devices import resolve

    dev = resolve(spec)
    if spec and spec.casefold() != "default" and dev is None:
        log(f"input '{spec}' not found, using system default")
    return dev.index if dev else None


def device_label(spec: str | None) -> str:
    from .devices import list_inputs, resolve

    dev = resolve(spec)
    if dev:
        return dev.name
    default = next((d.name for d in list_inputs() if d.is_default), "none")
    return f"system default ({default})"


def save_clip(directory: Path, wav: bytes) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / f"{datetime.now():%Y%m%d-%H%M%S}.wav"
    path.write_bytes(wav)
    return path


def watch_keys(on_key) -> "callable":
    """Read single keypresses from the terminal (only while it has focus) in a
    background thread. Returns a function that restores the terminal."""
    if not sys.stdin.isatty():
        return lambda: None
    import termios
    import tty

    fd = sys.stdin.fileno()
    saved = termios.tcgetattr(fd)
    tty.setcbreak(fd)  # no Enter needed, no echo; Ctrl+C still works

    def loop() -> None:
        while True:
            ch = sys.stdin.read(1)
            if not ch:
                return
            on_key(ch)

    threading.Thread(target=loop, daemon=True).start()
    return lambda: termios.tcsetattr(fd, termios.TCSADRAIN, saved)


def cmd_run(args: argparse.Namespace) -> int:
    from .hotkey import ComboListener
    from .indicator import Indicator
    from .recorder import Recorder
    from .typer import insert_text

    if not os.environ.get("OPENROUTER_API_KEY"):
        log("OPENROUTER_API_KEY is not set")
        return 1
    keyterms = keyterms_from(args)
    device = pick_device(args)

    recorder = Recorder()
    indicator = Indicator(lambda: recorder.level)
    session_cost = 0.0
    jobs: queue.Queue[bytes] = queue.Queue()
    lock = threading.Lock()

    def start() -> None:
        with lock:
            if recorder.recording:
                return
            try:
                # Resolve per recording so an unplugged/re-plugged mic is handled.
                recorder.device = resolve_device(device)
                recorder.start()
            except Exception as e:  # mic unavailable / permission denied
                log(f"could not start recording: {e}")
                play("error", args.sounds)
                return
        play("start", args.sounds)
        if indicator.enabled:
            indicator.start()
        else:
            log("recording…")

    def stop() -> None:
        with lock:
            if not recorder.recording:
                return
            wav, seconds = recorder.stop()
        indicator.stop()
        play("stop", args.sounds)
        if seconds < MIN_SECONDS:
            log(f"too short ({seconds:.2f}s), ignored")
            return
        log(f"captured {seconds:.1f}s, transcribing with {args.model}…")
        jobs.put(wav)

    def toggle() -> None:
        if recorder.recording:
            stop()
        else:
            start()

    def worker() -> None:
        nonlocal session_cost
        while True:
            wav = jobs.get()
            try:
                res = transcribe_full(wav, model=args.model, language=args.language,
                                      keyterms=keyterms, prompt=args.prompt)
            except TranscriptionError as e:
                log(f"transcription failed: {e}")
                play("error", args.sounds)
                continue
            if res.keyterms_dropped:
                log(f"{args.model} rejected keyterms/prompt; transcribed without them")
            if args.save_dir:
                clip = save_clip(args.save_dir, wav)
                clip.with_suffix(".draft.txt").write_text(res.text + "\n")
            if not res.text:
                log("empty transcript")
                continue
            text, cleanup_cost = maybe_cleanup(args, res.text, keyterms)
            log(f"→ {text}")
            session_cost += (res.cost or 0) + (cleanup_cost or 0)
            log(cost_line(res.cost, cleanup_cost, args.cleanup) + f", session ${session_cost:.4f}")
            try:
                insert_text(text + (" " if args.trailing_space else ""), method=args.insert)
            except Exception as e:
                log(f"could not insert text: {e}")
                play("error", args.sounds)

    threading.Thread(target=worker, daemon=True).start()

    if args.mode == "hold":
        listener = ComboListener(args.hotkey, on_activate=start, on_deactivate=stop)
        how = "hold"
    else:
        listener = ComboListener(args.hotkey, on_activate=toggle)
        how = "press to start, press again to stop"
    def on_key(ch: str) -> None:
        if ch.lower() == "c":
            args.cleanup = not args.cleanup  # read per dictation by the worker
            log(f"cleanup {'on (' + args.cleanup_model + ')' if args.cleanup else 'off'} for this session")

    listener.start()
    restore_terminal = watch_keys(on_key)
    log(f"input: {device_label(device)}")
    log(f"ready — hotkey {args.hotkey} ({how})\nModel: {args.model}"
        + (f", cleanup {args.cleanup_model} ({args.cleanup_reasoning})" if args.cleanup else "") + ".\nPress c to toggle cleanup, Ctrl+C to quit.")
    try:
        listener.join()
    except KeyboardInterrupt:
        pass
    finally:
        restore_terminal()
    return 0


def cmd_transcribe(args: argparse.Namespace) -> int:
    path = Path(args.file)
    try:
        res = transcribe_full(path.read_bytes(), model=args.model,
                              audio_format=path.suffix.lstrip(".").lower() or "wav",
                              language=args.language, keyterms=(keyterms := keyterms_from(args)), prompt=args.prompt)
    except TranscriptionError as e:
        log(str(e))
        return 1
    if res.keyterms_dropped:
        log(f"{args.model} rejected keyterms/prompt; transcribed without them")
    text, cleanup_cost = maybe_cleanup(args, res.text, keyterms)
    print(text, flush=True)
    log(cost_line(res.cost, cleanup_cost, args.cleanup))
    return 0


def cmd_record(args: argparse.Namespace) -> int:
    """Record bench samples with reference transcripts."""
    from .recorder import Recorder

    keyterms = keyterms_from(args)
    device = pick_device(args)
    out: Path = args.dir
    rec = Recorder()
    print(f"Input: {device_label(device)}\nSaving to {out}\nDrafts by {args.draft_model}: correct them to "
          "exactly what you said.\nEnter starts, Enter stops. Ctrl+C to quit.\n")
    try:
        while True:
            input("▶ Enter to record… ")
            rec.device = resolve_device(device)
            rec.start()
            input("● recording — Enter to stop ")
            wav, seconds = rec.stop()
            if seconds < MIN_SECONDS:
                print("  too short, discarded\n")
                continue
            clip = save_clip(out, wav)
            draft = ""
            try:
                draft = transcribe_full(wav, model=args.draft_model, language=args.language,
                                        keyterms=keyterms, prompt=args.prompt).text
            except TranscriptionError as e:
                print(f"  (draft transcription failed: {e})")
            print(f"  saved {clip.name} ({seconds:.1f}s)\n  draft: {draft}")
            ref = input("  reference — Enter keeps draft, or type the exact words you said, '-' skips: ").strip()
            if ref == "-":
                print("  no reference written\n")
                continue
            clip.with_suffix(".txt").write_text((ref or draft) + "\n")
            print(f"  wrote {clip.with_suffix('.txt').name}\n")
    except (KeyboardInterrupt, EOFError):
        if rec.recording:
            rec.stop()
        print()
    return 0


def cmd_bench(args: argparse.Namespace) -> int:
    from .bench import collect_files, report, run_bench

    files = collect_files(args.files or [SAMPLES_DIR])
    if not files:
        log(f"no audio files found (record some with `whisperer record`, saved to {SAMPLES_DIR})")
        return 1
    models = args.model or resolve("bench_models")[0]
    keyterms = keyterms_from(args)
    if args.keyterms_ab and not (keyterms or args.prompt):
        log("--keyterms-ab needs keyterms or --prompt")
        return 1
    log(f"{len(files)} clip(s) × {len(models)} model(s){' × with/without keyterms' if args.keyterms_ab else ''}…")
    runs = run_bench(files, models, language=args.language, keyterms=keyterms,
                     prompt=args.prompt, keyterms_ab=args.keyterms_ab, workers=args.workers)
    print(report(runs))
    return 0


def cmd_devices(args: argparse.Namespace) -> int:
    from .devices import choose_interactive, format_list, list_inputs
    from .devices import resolve as find_device

    saved = resolve("device")[0]
    if args.action == "list":
        print(format_list(list_inputs(refresh=True), saved))
        print(f"\nwhisperer default: {saved or 'system default'}  ({CONFIG_FILE})")
    elif args.action == "select":
        choice = choose_interactive(saved)
        if choice:
            set_value("device", choice)
            print(f"Saved: {choice}")
    elif args.action == "set":
        if not args.name:
            log("usage: whisperer devices set NAME")
            return 2
        dev = find_device(args.name)
        if dev is None and args.name.casefold() != "default":
            log(f"no input device matches '{args.name}'")
            return 1
        set_value("device", dev.name if dev else "default")
        print(f"Saved: {dev.name if dev else 'default'}")
    elif args.action == "clear":
        set_value("device", "default")
        print("Saved: default (follow system input)")
    return 0


def cmd_config(args: argparse.Namespace) -> int:
    from .config import ensure_config_file

    if args.action == "path":
        print(CONFIG_FILE)
        return 0
    if args.action == "edit":
        path = ensure_config_file()
        editor = os.environ.get("VISUAL") or os.environ.get("EDITOR")
        return subprocess.call([editor, str(path)] if editor else ["open", "-t", str(path)])
    if args.action in ("set", "unset"):
        if args.key not in OPTIONS:
            log(f"unknown key '{args.key}'. Keys: {', '.join(OPTIONS)}")
            return 2
        if args.action == "set":
            if args.value is None:
                log("usage: whisperer config set KEY VALUE")
                return 2
            try:
                value = parse_value(args.key, " ".join(args.value))
            except ValueError as e:
                log(str(e))
                return 2
            set_value(args.key, value)
            print(f"{args.key} = {value!r}")
        else:
            set_value(args.key, None)
            print(f"{args.key} unset (now {resolve(args.key)[0]!r})")
        if os.environ.get(env_name(args.key)):
            log(f"note: {env_name(args.key)} is set and overrides the config file")
        return 0
    # show
    cfg = load_config()
    print(f"# {CONFIG_FILE}{'' if CONFIG_FILE.exists() else ' (not created yet)'}")
    for key in OPTIONS:
        value, source = resolve(key, cfg)
        print(f"{key:<21} = {value!r:<40} ({source})")
    return 0


def cmd_models(args: argparse.Namespace) -> int:
    if args.all:
        from .openrouter import list_transcription_models
        for m in list_transcription_models():
            print(m["id"])
        return 0
    models, source = resolve("bench_models")
    print(f"default: {resolve('model')[0]}\nbench set ({source}):")
    for m in models:
        print(f"  {m}")
    return 0


def build_parser() -> argparse.ArgumentParser:
    cfg = load_config()

    def d(key: str):
        """Default for a flag: env var > config file > built-in."""
        return resolve(key, cfg)[0]

    def h(key: str) -> str:
        return f"{OPTIONS[key].help} (config `{key}`, env {env_name(key)})"

    hints = argparse.ArgumentParser(add_help=False)
    hints.add_argument("-l", "--language", default=d("language"), help=h("language"))
    hints.add_argument("--keyterm", action="append", default=[],
                       help="extra vocabulary hint, repeatable or comma-separated; merged with config `keyterms`")
    hints.add_argument("--keyterms-file", type=Path, default=None,
                       help=f"one keyterm per line (default {KEYTERMS_FILE}, used if it exists)")
    hints.add_argument("--prompt", default=d("prompt"), help=h("prompt"))

    single = argparse.ArgumentParser(add_help=False, parents=[hints])
    single.add_argument("-m", "--model", default=d("model"), help=h("model"))
    single.add_argument("--cleanup", action=argparse.BooleanOptionalAction, default=d("cleanup"), help=h("cleanup"))
    single.add_argument("--cleanup-model", default=d("cleanup_model"), help=h("cleanup_model"))
    single.add_argument("--cleanup-reasoning", default=d("cleanup_reasoning"), help=h("cleanup_reasoning"))
    single.add_argument("--cleanup-instructions", default=d("cleanup_instructions"), help=h("cleanup_instructions"))

    mic = argparse.ArgumentParser(add_help=False)
    mic.add_argument("-d", "--device", default=None, help=h("device") + "; overrides it for this session")
    mic.add_argument("--choose-device", action="store_true", help="pick the input device interactively at launch")

    p = argparse.ArgumentParser(prog="whisperer", description=__doc__,
                                epilog=f"Settings: {CONFIG_FILE} (see `whisperer config`)")
    sub = p.add_subparsers(dest="command", required=True)

    run = sub.add_parser("run", parents=[single, mic], help="start the global hotkey daemon (default)")
    run.add_argument("-k", "--hotkey", default=d("hotkey"), help=h("hotkey"))
    run.add_argument("--mode", choices=["toggle", "hold"], default=d("mode"), help=h("mode"))
    run.add_argument("--insert", choices=["paste", "type"], default=d("insert"), help=h("insert"))
    run.add_argument("--trailing-space", action=argparse.BooleanOptionalAction, default=d("trailing_space"),
                     help=h("trailing_space"))
    run.add_argument("--sounds", action=argparse.BooleanOptionalAction, default=d("sounds"), help=h("sounds"))
    run.add_argument("--save-dir", type=Path, default=Path(d("save_dir")).expanduser() if d("save_dir") else None,
                     help=h("save_dir"))
    run.set_defaults(func=cmd_run)

    tr = sub.add_parser("transcribe", parents=[single], help="transcribe an audio file and print it")
    tr.add_argument("file")
    tr.set_defaults(func=cmd_transcribe)

    rc = sub.add_parser("record", parents=[hints, mic], help="record bench clips with reference transcripts")
    rc.add_argument("--draft-model", default=d("draft_model"),
                    help=h("draft_model") + "; kept apart from `model` so the bench doesn't favour it")
    rc.add_argument("--dir", type=Path, default=SAMPLES_DIR, help=f"output directory (default {SAMPLES_DIR})")
    rc.set_defaults(func=cmd_record)

    bn = sub.add_parser("bench", parents=[hints], help="compare models on recorded clips")
    bn.add_argument("files", nargs="*", type=Path, help=f"audio files or directories (default {SAMPLES_DIR})")
    bn.add_argument("-m", "--model", action="append", help="model to include, repeatable (default: config `bench_models`)")
    bn.add_argument("--keyterms-ab", action="store_true", help="run each model with and without keyterms/prompt")
    bn.add_argument("--workers", type=int, default=2,
                    help="parallel requests (default 2; more can hit 402 credit reservations)")
    bn.set_defaults(func=cmd_bench)

    dv = sub.add_parser("devices", help="list or choose the microphone")
    dv.add_argument("action", nargs="?", default="list", choices=["list", "select", "set", "clear"],
                    help="list (default) | select: pick interactively | set NAME | clear: follow system default")
    dv.add_argument("name", nargs="?", help="device name or index for `set`")
    dv.set_defaults(func=cmd_devices)

    cf = sub.add_parser("config", help="show or change settings in config.toml")
    cf.add_argument("action", nargs="?", default="show", choices=["show", "set", "unset", "edit", "path"],
                    help="show (default) | set KEY VALUE | unset KEY | edit: open in $EDITOR | path")
    cf.add_argument("key", nargs="?", help=f"one of: {', '.join(OPTIONS)}")
    cf.add_argument("value", nargs="*", help="new value; lists are comma-separated, booleans true/false")
    cf.set_defaults(func=cmd_config)

    ms = sub.add_parser("models", help="list the default and bench models")
    ms.add_argument("--all", action="store_true", help="list every OpenRouter transcription model")
    ms.set_defaults(func=cmd_models)
    return p


COMMANDS = {"run", "transcribe", "record", "bench", "devices", "config", "models"}


def main(argv: list[str] | None = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    if not argv or (argv[0] not in COMMANDS and argv[0] not in ("-h", "--help")):
        argv = ["run", *argv]
    args = build_parser().parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
