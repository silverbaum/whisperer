"""whisperer: push-to-talk transcription through OpenRouter STT models."""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import threading
from pathlib import Path

from . import __version__
from . import config
from .config import (
    OPTIONS,
    env_name,
    load_config,
    load_keyterms,
    parse_value,
    resolve,
    set_value,
)
from .cleanup import ROUTING
from .engine import MIN_SECONDS, Engine, Settings, save_clip
from .openrouter import TranscriptionError, transcribe_full
from .plain import PlainUI, log


def keyterms_from(args: argparse.Namespace) -> list[str]:
    terms = load_keyterms(args.keyterm, args.keyterms_file, resolve("keyterms")[0])
    if terms and not args.use_keyterms:
        log(f"{len(terms)} keyterms loaded but switched off (config `use_keyterms`)")
    elif terms:
        log(f"{len(terms)} keyterms loaded")
    return terms


def pick_device(args: argparse.Namespace) -> str | None:
    """Work out which input device spec to use for this session.

    Precedence: --device, WHISPERER_DEVICE, then config. With --choose-device,
    or on first launch from a terminal, ask interactively."""
    from .devices import choose_interactive, list_inputs

    saved, source = resolve("device")
    spec = args.device or saved
    # Ask once, before anything has been saved; an unset device after that means "system default".
    first_launch = (source == "default" and not config.CONFIG_FILE.exists() and not args.device
                    and sys.stdin.isatty() and len(list_inputs()) > 1)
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
    """Spec -> CoreAudio device ID, logging a fallback if the device is missing."""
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


def _lock(name: str):
    """Hold an exclusive lock on CACHE_DIR/name for as long as the returned file
    stays open, or return None if someone else already holds it."""
    import fcntl

    path = config.CACHE_DIR / name
    path.parent.mkdir(parents=True, exist_ok=True)
    f = open(path, "a+")
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        f.close()
        return None
    f.truncate(0)
    f.write(str(os.getpid()))
    f.flush()
    return f


def single_instance_lock():
    """The `run.lock` lock: two hotkey listeners would record and paste everything twice."""
    return _lock("run.lock")


def cmd_run(args: argparse.Namespace) -> int:
    from .credentials import get_api_key

    lock = single_instance_lock()
    if lock is None:
        log("whisperer is already running in another window; quit that one first")
        return 1

    settings = Settings.from_args(args, keyterms_from(args))
    settings.max_record_seconds = resolve("max_record_seconds")[0]
    if not args.plain and sys.stdin.isatty() and sys.stdout.isatty():
        from .tui import run_dashboard

        settings.device = args.device or resolve("device")[0]  # picked in the dashboard (d)
        settings.history_size = resolve("history_size")[0]
        # First run (no key, or no config yet) or `whisperer setup`: walk through setup.
        first_run = not get_api_key() or not config.CONFIG_FILE.exists()
        run_dashboard(settings, onboarding=first_run or getattr(args, "setup", False))
        return 0
    if not get_api_key():
        log("no OpenRouter API key: run `whisperer key set` (or just `whisperer` for guided setup)")
        return 1
    from . import permissions

    if missing := permissions.missing():  # one line, and only when something is missing
        log(f"{permissions.summary(missing)}: System Settings → Privacy & Security")
    settings.device = pick_device(args)

    from .engine import Dictation
    from .history import History

    ui = PlainUI()
    history = History(resolve("history_size")[0])

    def on_event(event) -> None:
        ui.handle(event)
        if isinstance(event, Dictation):
            history.add(event)

    engine = Engine(settings, on_event)
    ui.level = lambda: engine.level

    def on_key(ch: str) -> None:
        if ch.lower() == "s" or ch == "\x1b":
            if not engine.cancel():
                log("nothing to discard")
        elif ch.lower() == "c":
            settings.cleanup = not settings.cleanup  # applies from the next dictation
            log(f"cleanup {'on (' + settings.cleanup_model + ')' if settings.cleanup else 'off'} for this session")

    engine.start()
    restore_terminal = watch_keys(on_key)
    how = "hold" if settings.mode == "hold" else "press to start, press again to stop"
    log(f"input: {device_label(settings.device)}")
    log(f"ready — hotkey {settings.hotkey} ({how})\nModel: {settings.model}"
        + (f", cleanup {settings.cleanup_model} ({settings.cleanup_reasoning})" if settings.cleanup else "")
        + ".\nPress c to toggle cleanup, s to discard a recording or transcription, Ctrl+C to quit.")
    try:
        engine.wait()
    except KeyboardInterrupt:
        pass
    finally:
        restore_terminal()
        engine.shutdown()
        ui.close()
    return 0


def cmd_transcribe(args: argparse.Namespace) -> int:
    path = Path(args.file)
    ui = PlainUI(show_session_cost=False, echo_text=False)
    engine = Engine(Settings.from_args(args, keyterms_from(args)), ui.handle)
    try:
        d = engine.process(path.read_bytes(), audio_format=path.suffix.lstrip(".").lower() or "wav",
                           insert=False)
    finally:
        ui.close()
    if d is None:
        return 1
    print(d.text, flush=True)
    return 0


def cmd_record(args: argparse.Namespace) -> int:
    """Record bench samples with reference transcripts."""
    from .recorder import Recorder

    keyterms = keyterms_from(args)
    keyterms = keyterms if args.use_keyterms else []
    device = pick_device(args)
    out: Path = args.dir
    rec = Recorder()
    print(f"Input: {device_label(device)}\nSaving to {out}\nDrafts by {args.draft_model}: correct them to "
          "exactly what you said.\nEnter starts, Enter stops, 'd' changes the microphone. Ctrl+C to quit.\n")
    try:
        while True:
            if input("▶ Enter to record, 'd' + Enter changes the microphone… ").strip().lower() == "d":
                from .devices import choose_interactive

                device = choose_interactive(device) or device
                print(f"Input: {device_label(device)} (this session only)\n")
                continue
            rec.device = resolve_device(device)
            rec.start()
            input("● recording — Enter to stop ")
            wav, seconds = rec.stop()
            if seconds < MIN_SECONDS:
                print("  too short, discarded\n")
                continue
            draft = ""
            try:
                draft = transcribe_full(wav, model=args.draft_model, language=args.language,
                                        keyterms=keyterms, prompt=args.prompt, data_policy=args.data_policy).text
            except TranscriptionError as e:
                print(f"  (draft transcription failed: {e})")
            print(f"  {seconds:.1f}s recorded\n  draft: {draft}")
            ref = input("  reference — Enter keeps the draft, or type the exact words you said; "
                        "'-' saves the audio only, 'x' deletes the clip: ").strip()
            if ref.lower() == "x":
                print("  deleted, nothing saved\n")
                continue
            clip = save_clip(out, wav)
            if ref == "-":
                print(f"  saved {clip.name}, no reference\n")
                continue
            clip.with_suffix(".txt").write_text((ref or draft) + "\n")
            print(f"  saved {clip.name} and {clip.with_suffix('.txt').name}\n")
    except (KeyboardInterrupt, EOFError):
        if rec.recording:
            rec.stop()
        print()
    return 0


def cmd_bench(args: argparse.Namespace) -> int:
    from .bench import collect_files, report, run_bench

    files = collect_files(args.files or [config.SAMPLES_DIR])
    if not files:
        log(f"no audio files found (record some with `whisperer record`, saved to {config.SAMPLES_DIR})")
        return 1
    models = args.model or resolve("bench_models")[0]
    keyterms = keyterms_from(args)
    keyterms = keyterms if args.use_keyterms else []
    if args.keyterms_ab and not (keyterms or args.prompt):
        log("--keyterms-ab needs keyterms or --prompt")
        return 1
    log(f"{len(files)} clip(s) × {len(models)} model(s){' × with/without keyterms' if args.keyterms_ab else ''}…")
    trims = {"off": [False], "on": [True], "both": [False, True]}[args.trim]
    variants = [(f, t) for f in (args.audio_format or ["wav"]) for t in trims]
    runs = run_bench(files, models, language=args.language, keyterms=keyterms,
                     prompt=args.prompt, keyterms_ab=args.keyterms_ab, data_policy=args.data_policy, workers=args.workers,
                     audio_variants=variants)
    print(report(runs))
    return 0


def cmd_devices(args: argparse.Namespace) -> int:
    from .devices import choose_interactive, format_list, list_inputs
    from .devices import resolve as find_device

    saved = resolve("device")[0]
    if args.action == "list":
        print(format_list(list_inputs(refresh=True), saved))
        print(f"\nwhisperer default: {saved or 'system default'}  ({config.CONFIG_FILE})")
    elif args.action == "select":
        choice = choose_interactive(saved)
        if choice:
            set_value("device", choice)
            print(f"Saved: {choice}")
    elif args.action == "set":
        if not args.name:
            log("usage: whisperer devices set NAME")
            return 2
        if args.name.isdigit():  # the number shown by `whisperer devices`, 1-based
            from .devices import list_inputs
            devices = list_inputs(refresh=True)
            n = int(args.name)
            dev = devices[n - 1] if 1 <= n <= len(devices) else None
        else:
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
        print(config.CONFIG_FILE)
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
    print(f"# {config.CONFIG_FILE}{'' if config.CONFIG_FILE.exists() else ' (not created yet)'}")
    for key in OPTIONS:
        value, source = resolve(key, cfg)
        print(f"{key:<21} = {value!r:<40} ({source})")
    return 0


def cmd_models(args: argparse.Namespace) -> int:
    from .catalog import fetch_models, search, shortlist_first

    kind = "cleanup" if args.cleanup else "stt"
    key = "cleanup_model" if args.cleanup else "model"
    current, _ = resolve(key)
    models, source = fetch_models(kind, refresh=args.refresh)
    models = shortlist_first(kind, models, current)
    if args.search:
        models = search(models, args.search)
    elif not args.all:
        models = [m for m in models if m.curated or m.id == current]
    what = "cleanup (chat)" if args.cleanup else "transcription"
    print(f"{what} models ({source}{'' if args.all or args.search else ', shortlist; --all for every model'}):")
    width = max((len(m.id) for m in models), default=0)
    for m in models:
        mark = "*" if m.id == current else " "
        tags = ", ".join(t for t in ("default" if m.default else "", m.note) if t)
        print(f" {mark} {m.id:<{width}}  {m.price:<12}  {tags}".rstrip())
    print(f"\n* = in use. Change with: whisperer config set {key} MODEL")
    if not args.cleanup:
        bench, bsource = resolve("bench_models")
        print(f"bench set ({bsource}): {', '.join(bench)}")
    return 0


def cmd_meetings(args: argparse.Namespace) -> int:
    from .meeting.cli import cmd_meetings as run

    return run(args)


def cmd_mcp(args: argparse.Namespace) -> int:
    if args.mcp_action == "install":
        from .meeting import mcp_install

        return mcp_install.install(args.mcp_targets)
    from .meeting.mcp import serve

    serve(sys.stdin, sys.stdout)
    return 0


def cmd_history(args: argparse.Namespace) -> int:
    from datetime import date

    from .history import History

    size, _ = resolve("history_size")
    h = History(size or 1_000_000)  # read whatever is there, even if saving is now off
    if args.clear:
        if sys.stdin.isatty() and input(f"Delete all saved transcripts in {h.path}? (y/N) ").strip().lower() != "y":
            print("Kept.")
            return 0
        h.clear()
        print("History cleared.")
        return 0
    if args.path:
        print(h.path)
        return 0
    if args.stats:
        from .history import stats
        print(stats(h.load()))
        return 0
    entries = h.load()[-args.n:] if args.n else h.load()
    if not entries:
        print("No saved transcripts." + ("" if size else " Saving is off (history_size = 0)."))
        return 0
    for e in entries:
        stamp = e.when.strftime("%H:%M" if e.when.date() == date.today() else "%b %d %H:%M")
        cost = "     n/a" if e.cost is None else f"${e.cost:.5f}"
        took = "     " if e.total_s is None else f"{e.total_s:4.1f}s"
        print(f"{stamp:>12}  {cost}  {took}  {e.raw if args.raw else e.text}")
    print(f"\n{len(entries)} shown · keeping the last {size} (config history_size) · "
          f"today ${h.cost_on(date.today()):.4f}")
    return 0


def cmd_key(args: argparse.Namespace) -> int:
    from getpass import getpass

    from .credentials import (ENV_VAR, KEYS_URL, CredentialError, api_key, check_api_key,
                              delete_api_key, keychain_key, mask, save_api_key)

    if args.action == "set":
        print(f"Paste your OpenRouter API key (create one at {KEYS_URL}).")
        key = getpass("Key (hidden): ").strip()
        if not key:
            log("no key entered")
            return 1
        check = check_api_key(key)
        if not check.ok:
            log(f"key not saved: {check.summary()}")
            return 1
        try:
            save_api_key(key)
        except CredentialError as e:
            log(str(e))
            return 1
        print(f"Saved {mask(key)} to the macOS Keychain ({check.summary()}).")
        if api_key()[1] == "env":
            print(f"Note: {ENV_VAR} is set in your environment and takes priority over the Keychain.")
        return 0
    if args.action == "delete":
        print("Removed the key from the Keychain." if delete_api_key() else "No key in the Keychain.")
        return 0
    key, source = api_key()  # status
    if not key:
        print(f"No API key. Run `whisperer key set`, or export {ENV_VAR}.")
        return 1
    where = f"environment variable {ENV_VAR}" if source == "env" else "macOS Keychain"
    print(f"Using {mask(key)} from the {where}.")
    if source == "env" and keychain_key():
        print("(A Keychain key also exists; the environment variable wins.)")
    check = check_api_key(key)
    print(f"OpenRouter says: {check.summary()}")
    return 0 if check.ok else 1


def cmd_keyterms(args: argparse.Namespace) -> int:
    from . import config
    from .tui.keyterms import TEMPLATE, write_file

    path = config.KEYTERMS_FILE
    if args.action == "path":
        print(path)
        return 0
    if args.action == "edit":
        if not path.exists():
            write_file(path, TEMPLATE)
        editor = os.environ.get("VISUAL") or os.environ.get("EDITOR") or "vi"
        import shlex
        return subprocess.run([*shlex.split(editor), str(path)]).returncode
    terms = load_keyterms(None, None, resolve("keyterms")[0])
    print(f"{len(terms)} key term{'s' * (len(terms) != 1)} (from {path} and config `keyterms`):")
    for t in terms:
        print(f"  {t}")
    if not terms:
        print("  none yet: `whisperer keyterms edit`, or press k in the dashboard")
    return 0


def cmd_update(args: argparse.Namespace) -> int:
    from .update import UpdateError, check, install

    print(f"whisperer {__version__}")
    try:
        found = check()
    except UpdateError as e:
        log(str(e))
        return 1
    if not found.latest:
        print(f"No releases at {found.url} yet.")
        return 0
    if not found.available:
        print(f"Up to date (latest release {found.latest}).")
        return 0
    if args.check:
        print(f"{found.latest} is available: run `whisperer update` to install it.")
        return 0
    print(f"Installing {found.latest}…")
    try:
        version = install(found)
    except UpdateError as e:
        log(str(e))
        return 1
    print(f"Updated to {version}. A whisperer that is already running keeps {__version__} "
          "until you start it again.")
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
                       help=f"one keyterm per line (default {config.KEYTERMS_FILE}, used if it exists)")
    hints.add_argument("--prompt", default=d("prompt"), help=h("prompt"))
    hints.add_argument("--use-keyterms", action=argparse.BooleanOptionalAction, default=d("use_keyterms"),
                       help=h("use_keyterms"))
    hints.add_argument("--data-policy", choices=OPTIONS["data_policy"].choices, default=d("data_policy"),
                       help=h("data_policy"))

    single = argparse.ArgumentParser(add_help=False, parents=[hints])
    single.add_argument("-m", "--model", default=d("model"), help=h("model"))
    single.add_argument("--cleanup", action=argparse.BooleanOptionalAction, default=d("cleanup"), help=h("cleanup"))
    single.add_argument("--cleanup-model", default=d("cleanup_model"), help=h("cleanup_model"))
    single.add_argument("--cleanup-reasoning", default=d("cleanup_reasoning"), help=h("cleanup_reasoning"))
    single.add_argument("--cleanup-routing", default=d("cleanup_routing"), choices=list(ROUTING),
                        help=h("cleanup_routing"))
    single.add_argument("--cleanup-instructions", default=d("cleanup_instructions"), help=h("cleanup_instructions"))
    single.add_argument("--cleanup-guide", action=argparse.BooleanOptionalAction, default=d("cleanup_guide"),
                        help=h("cleanup_guide"))
    single.add_argument("--audio-format", choices=["wav", "flac", "opus", "vorbis"], default=d("audio_format"),
                        help=h("audio_format"))
    single.add_argument("--trim-silence", action=argparse.BooleanOptionalAction, default=d("trim_silence"),
                        help=h("trim_silence"))
    single.set_defaults(cleanup_guide_text=d("cleanup_guide_text"))

    mic = argparse.ArgumentParser(add_help=False)
    mic.add_argument("-d", "--device", default=None, help=h("device") + "; overrides it for this session")
    mic.add_argument("--choose-device", action="store_true", help="pick the input device interactively at launch")

    p = argparse.ArgumentParser(prog="whisperer", description=__doc__,
                                epilog=f"Settings: {config.CONFIG_FILE} (see `whisperer config`)")
    p.add_argument("-V", "--version", action="version", version=f"whisperer {__version__}")
    sub = p.add_subparsers(dest="command", required=True)

    run = sub.add_parser("run", parents=[single, mic],
                         help="start dictating: full-screen dashboard, or a plain log with --plain (default)")
    run.add_argument("--plain", action="store_true",
                     help="scrolling log instead of the dashboard (also used when not in a terminal)")
    run.add_argument("-k", "--hotkey", default=d("hotkey"), help=h("hotkey"))
    run.add_argument("--mode", choices=["toggle", "hold"], default=d("mode"), help=h("mode"))
    run.add_argument("--insert", choices=["paste", "type"], default=d("insert"), help=h("insert"))
    run.add_argument("--trailing-space", action=argparse.BooleanOptionalAction, default=d("trailing_space"),
                     help=h("trailing_space"))
    run.add_argument("--sounds", action=argparse.BooleanOptionalAction, default=d("sounds"), help=h("sounds"))
    run.add_argument("--save-dir", type=Path, default=Path(d("save_dir")).expanduser() if d("save_dir") else None,
                     help=h("save_dir"))
    run.set_defaults(func=cmd_run)

    st = sub.add_parser("setup", parents=[single, mic], help="guided setup: API key, microphone, permissions")
    st.set_defaults(func=cmd_run, setup=True, plain=False, hotkey=d("hotkey"), mode=d("mode"),
                    insert=d("insert"), trailing_space=d("trailing_space"), sounds=d("sounds"),
                    save_dir=Path(d("save_dir")).expanduser() if d("save_dir") else None)

    tr = sub.add_parser("transcribe", parents=[single], help="transcribe an audio file and print it")
    tr.add_argument("file")
    tr.set_defaults(func=cmd_transcribe)

    rc = sub.add_parser("record", parents=[hints, mic], help="record bench clips with reference transcripts")
    rc.add_argument("--draft-model", default=d("draft_model"),
                    help=h("draft_model") + "; kept apart from `model` so the bench doesn't favour it")
    rc.add_argument("--dir", type=Path, default=config.SAMPLES_DIR, help=f"output directory (default {config.SAMPLES_DIR})")
    rc.set_defaults(func=cmd_record)

    bn = sub.add_parser("bench", parents=[hints], help="compare models on recorded clips")
    bn.add_argument("files", nargs="*", type=Path, help=f"audio files or directories (default {config.SAMPLES_DIR})")
    bn.add_argument("-m", "--model", action="append", help="model to include, repeatable (default: config `bench_models`)")
    bn.add_argument("--keyterms-ab", action="store_true", help="run each model with and without keyterms/prompt")
    bn.add_argument("--audio-format", action="append", choices=["wav", "flac", "opus", "vorbis"],
                    help="upload WAV clips in this format, repeatable to compare (default: as recorded)")
    bn.add_argument("--trim", choices=["off", "on", "both"], default="off",
                    help="trim silence from WAV clips before upload; both = compare (default off)")
    bn.add_argument("--workers", type=int, default=1,
                    help="parallel requests (default 1: parallel runs skew latency and can hit 402 credit reservations)")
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

    ms = sub.add_parser("models", help="list transcription or cleanup models with prices")
    ms.add_argument("--cleanup", action="store_true", help="list chat models for cleanup instead")
    ms.add_argument("--all", action="store_true", help="every model OpenRouter offers, cheapest first")
    ms.add_argument("-s", "--search", help="filter by words in the id or name")
    ms.add_argument("--refresh", action="store_true", help="ignore the 24 h cache")
    ms.set_defaults(func=cmd_models)

    hs = sub.add_parser("history", help="show or clear saved transcripts")
    hs.add_argument("-n", type=int, default=20, help="how many recent entries (0 = all, default 20)")
    hs.add_argument("--raw", action="store_true", help="show the transcript before cleanup")
    hs.add_argument("--clear", action="store_true", help="delete all saved transcripts")
    hs.add_argument("--path", action="store_true", help="print where history is stored")
    hs.add_argument("--stats", action="store_true",
                    help="median and p95 time per stage, model and provider, and the cleanup fallback rate")
    hs.set_defaults(func=cmd_history)

    mcp = sub.add_parser("mcp", help="run the read-only meetings MCP server on stdio, or `mcp install` it in Claude",
                         description="Without an action, serve the read-only meetings MCP server on stdio. "
                                     "`whisperer mcp install [claude] [desktop]` registers it with Claude Code "
                                     "(user scope; the default) and/or Claude Desktop.")
    mcp.add_argument("mcp_action", nargs="?", choices=("install",), help="install: register the server with Claude")
    mcp.add_argument("mcp_targets", nargs="*", choices=("claude", "desktop"), metavar="TARGET",
                     help="claude (Claude Code, default) and/or desktop (Claude Desktop)")
    mcp.set_defaults(func=cmd_mcp)

    mts = sub.add_parser("meetings", help="record, list, read, re-run or delete meetings",
                         description="Without an action, list recorded meetings.")
    mts.set_defaults(func=cmd_meetings, n=None, title=None)
    mts_sub = mts.add_subparsers(dest="action", metavar="ACTION", title="actions")
    mts.set_defaults(action="list")  # after the subparsers: argparse would otherwise reset dest to None
    mst = mts_sub.add_parser("start", help="record microphone + system audio, then write transcript and summary "
                                           "(Ctrl-C stops)")
    mst.add_argument("--title", help="a title for this meeting")
    mst.add_argument("-d", "--device", default=None, help="microphone for this meeting (default: the one set for whisperer)")
    mst.add_argument("--events", action="store_true",
                     help="for front ends: print JSON events, stop on \"stop\" or end of file on stdin")
    msl = mts_sub.add_parser("list", help="list meetings: number, date, length, cost, title (default)")
    msl.add_argument("--since", metavar="WHEN",
                     help="only meetings started since WHEN: 7d, 24h, 30m or YYYY-MM-DD")
    msh = mts_sub.add_parser("show", help="print transcript turns for a meeting, optionally from a point in the call")
    msh.add_argument("n", nargs="?", help="meeting number from the list, its id, or `latest`")
    msh.add_argument("--from", dest="from_", metavar="TIME", help="start offset into the call: M:SS or H:MM:SS")
    msh.add_argument("--to", dest="to_", metavar="TIME", help="end offset into the call: M:SS or H:MM:SS")
    msh.add_argument("--speaker", metavar="NAME", help="only turns by this speaker (case-insensitive)")
    mse = mts_sub.add_parser("search", help="search across meetings' transcripts and summaries")
    mse.add_argument("query", nargs="+", help="words to search for (all must match)")
    mse.add_argument("--since", metavar="WHEN", help="only meetings started since WHEN: 7d, 24h, 30m or YYYY-MM-DD")
    mse.add_argument("--limit", type=int, default=10, metavar="N", help="most matches to show (default 10)")
    for name, text in (("summary", "print the summary"),
                       ("transcript", "print the transcript"),
                       ("clean", "redo the LLM cleanup of the transcript"),
                       ("summarize", "redo the summary from the existing transcript"),
                       ("finalize", "retry failed chunks, then redo transcript, cleanup and summary"),
                       ("delete", "delete the meeting folder, audio included")):
        act = mts_sub.add_parser(name, help=f"{text}: N is the meeting number from the list")
        act.add_argument("n", nargs="?", help="meeting number from the list (or its id)")
        if name == "delete":
            act.add_argument("-y", "--yes", action="store_true", help="delete without asking")
    myo = mts_sub.add_parser("you", help="say which speaker is you, or `none`; without SPEAKER, show the choices")
    myo.add_argument("n", nargs="?", help="meeting number from the list (or its id)")
    myo.add_argument("speaker", nargs="*", metavar="SPEAKER", help='e.g. 2 or "Speaker 2" (several: 1 3), or none')
    mhp = mts_sub.add_parser("help", help="explain what each action does: `meetings help finalize`")
    mhp.add_argument("n", nargs="?", metavar="ACTION", help="the action to explain (default: all)")

    ky = sub.add_parser("key", help="set, check or remove the OpenRouter API key (macOS Keychain)")
    ky.add_argument("action", nargs="?", choices=["status", "set", "delete"], default="status")
    ky.set_defaults(func=cmd_key)

    kt = sub.add_parser("keyterms", help="list or edit key terms (names the model should spell exactly)")
    kt.add_argument("action", nargs="?", choices=["list", "edit", "path"], default="list",
                    help="list (default) | edit: open keyterms.txt in $EDITOR | path")
    kt.set_defaults(func=cmd_keyterms)

    up = sub.add_parser("update", help="install the newest release from GitHub (uv tool installs)")
    up.add_argument("--check", action="store_true", help="only say whether a newer release exists")
    up.set_defaults(func=cmd_update)
    return p


COMMANDS = {"run", "transcribe", "record", "bench", "devices", "config", "models", "key", "history", "setup", "update", "keyterms", "meetings", "mcp"}


def main(argv: list[str] | None = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    if not argv or (argv[0] not in COMMANDS and argv[0] not in ("-h", "--help", "-V", "--version")):
        argv = ["run", *argv]
    args = build_parser().parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
