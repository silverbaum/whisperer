"""Paths, the config file and keyterm loading.

Settings live in ~/.config/whisperer/config.toml. Precedence for every option:
command-line flag > WHISPERER_* environment variable > config file > built-in default.
"""

from __future__ import annotations

import json
import os
import re
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

from . import BENCH_MODELS, DEFAULT_MODEL, DRAFT_MODEL
from .cleanup import DEFAULT_CLEANUP_MODEL, DEFAULT_CLEANUP_REASONING, DEFAULT_CLEANUP_ROUTING
from .openrouter import DATA_POLICIES, DEFAULT_DATA_POLICY


def _xdg(var: str, fallback: str) -> Path:
    return Path(os.environ.get(var) or Path.home() / fallback) / "whisperer"


CONFIG_DIR = _xdg("XDG_CONFIG_HOME", ".config")
DATA_DIR = _xdg("XDG_DATA_HOME", ".local/share")
CACHE_DIR = _xdg("XDG_CACHE_HOME", ".cache")
CONFIG_FILE = CONFIG_DIR / "config.toml"
KEYTERMS_FILE = CONFIG_DIR / "keyterms.txt"
SAMPLES_DIR = DATA_DIR / "samples"
_LEGACY_SETTINGS = CONFIG_DIR / "settings.json"


@dataclass(frozen=True)
class Option:
    type: type  # str, bool, int or list
    default: object
    help: str
    choices: tuple[str, ...] | None = None  # allowed values for enum-like strings
    bounds: tuple[int, int] | None = None  # inclusive (min, max) for ints


DEFAULT_MEETING_MODEL = "microsoft/mai-transcribe-2.5"
DEFAULT_MEETING_SUMMARY_MODEL = "anthropic/claude-sonnet-5.6"

OPTIONS: dict[str, Option] = {
    "model": Option(str, DEFAULT_MODEL, "OpenRouter STT model used for dictation"),
    "language": Option(str, None, 'ISO-639-1 code like "fi" or "en"; unset = auto-detect'),
    "device": Option(str, None, 'microphone name (substring ok) or "default" for the system input'),
    "hotkey": Option(str, "<ctrl>+<alt>+<space>", "global hotkey in pynput syntax"),
    "mode": Option(str, "toggle", '"toggle" (press to start/stop) or "hold" (record while held)', choices=('toggle', 'hold')),
    "insert": Option(str, "paste", '"paste" via clipboard (restored after) or "type" keystrokes', choices=('paste', 'type')),
    "audio_format": Option(str, "flac", 'format the recording is uploaded in: "flac" (lossless, ~half the size), "wav" (as recorded), "opus" or "vorbis" (lossy, ~1/8 the size)', choices=("wav", "flac", "opus", "vorbis")),
    "trim_silence": Option(bool, False, "cut silence before and after the speech and shorten long pauses before upload"),
    "trailing_space": Option(bool, False, "append a space after inserted text"),
    "sounds": Option(bool, True, "play start/stop/error sounds"),
    "save_dir": Option(str, None, "keep every dictated clip here, with <clip>.draft.txt"),
    "keyterms": Option(list, [], "vocabulary hints, merged with keyterms.txt"),
    "use_keyterms": Option(bool, True, "send key terms to the transcription model (if it accepts them) and to cleanup"),
    "prompt": Option(str, None, "free-text context hint for models that support it"),
    "draft_model": Option(str, DRAFT_MODEL, "model that pre-fills `whisperer record` references"),
    "cleanup": Option(bool, False, "tidy transcripts with an LLM before inserting (adds ~1-2s)"),
    "cleanup_model": Option(str, DEFAULT_CLEANUP_MODEL, "chat model used for cleanup; append @provider to pin one, e.g. openai/gpt-oss-20b@groq"),
    "cleanup_reasoning": Option(str, DEFAULT_CLEANUP_REASONING, '"auto" (low for Luna, minimal for Muse Ember, off for others), "off", or a thinking effort: "minimal", "low", "medium", "high"', choices=('auto', 'off', 'minimal', 'low', 'medium', 'high')),
    "cleanup_routing": Option(str, DEFAULT_CLEANUP_ROUTING, 'which provider serves the cleanup model: "auto" (OpenRouter decides), "latency" (quickest reply), "price" (cheapest) or "balanced" (cheapest of the quick ones); model@provider overrides it', choices=('auto', 'latency', 'price', 'balanced')),
    "cleanup_instructions": Option(str, None, 'extra cleanup rules, e.g. "use British spelling"'),
    "cleanup_guide": Option(bool, True, "add the guide (self-correction rule and examples) to the cleanup prompt"),
    "cleanup_guide_text": Option(str, None, "your own guide in place of the built-in one; unset = built-in"),
    "data_policy": Option(
        str, DEFAULT_DATA_POLICY,
        'provider routing for transcription and cleanup. "zdr" requests zero data retention routing. '
        'To exclude Safety Retention, select ZDR only in OpenRouter privacy settings. '
        '"deny" disallows data collection and permits temporary retention. '
        '"any" uses OpenRouter account settings and guardrails. A model with no matching provider fails.',
        choices=tuple(DATA_POLICIES),
    ),
    "history_size": Option(int, 200, "how many dictations to keep in history.jsonl; 0 = keep none"),
    "max_record_seconds": Option(int, 600, "auto-stop a recording after this many seconds (0 = no limit)"),
    "bench_models": Option(list, BENCH_MODELS, "models `whisperer bench` compares when no -m is given"),
    "meeting_model": Option(str, DEFAULT_MEETING_MODEL, "diarizing transcription model for `whisperer meetings start`; append @provider to pin one"),
    "meeting_summary_model": Option(str, DEFAULT_MEETING_SUMMARY_MODEL, "chat model that writes the meeting summary and action items; append @provider to pin one"),
    "meeting_summary_instructions": Option(str, None, 'extra rules for the meeting summary, e.g. "list decisions first"'),
    "meeting_cleanup": Option(bool, True, "tidy meeting transcripts with cleanup_model (separate from `cleanup`, which is for dictation)"),
    "meeting_cleanup_model": Option(str, None, "chat model that tidies meeting transcripts; unset = cleanup_model"),
    "meeting_label_you": Option(bool, True, 'label your own turns "You" when yours was clearly the only voice on the microphone during a call'),
    "meeting_chunk_seconds": Option(int, 600, "longest audio chunk a meeting is transcribed in, in seconds (60-900); chunks are cut at a pause after 3 minutes, or after half of this if that is shorter", bounds=(60, 900)),
}


def env_name(key: str) -> str:
    return "WHISPERER_" + key.upper()


# ---------------------------------------------------------------- reading


def load_config(*, strict: bool = True) -> dict:
    _migrate_legacy()
    try:
        return tomllib.loads(CONFIG_FILE.read_text())
    except FileNotFoundError:
        return {}
    except tomllib.TOMLDecodeError as e:
        if strict:
            raise SystemExit(f"whisperer: {CONFIG_FILE} is not valid TOML: {e}")
        raise ValueError(f"{CONFIG_FILE} is not valid TOML: {e}") from e


def parse_value(key: str, raw: str):
    t = OPTIONS[key].type
    if t is bool:
        v = raw.strip().lower()
        if v in ("1", "true", "yes", "on"):
            return True
        if v in ("0", "false", "no", "off"):
            return False
        raise ValueError(f"{key} must be true or false")
    if t is int:
        try:
            n = int(raw.strip())
        except ValueError:
            raise ValueError(f"{key} must be a whole number") from None
        if n < 0:
            raise ValueError(f"{key} can't be negative")
        if (b := OPTIONS[key].bounds) and not b[0] <= n <= b[1]:
            raise ValueError(f"{key} must be between {b[0]} and {b[1]}")
        return n
    if t is list:
        return [p.strip() for p in raw.split(",") if p.strip()]
    choices = OPTIONS[key].choices
    if choices and raw not in choices:
        raise ValueError(f"{key} must be one of: {', '.join(choices)}")
    return raw


def problem(key: str, value) -> str | None:
    """Why `value` isn't usable for `key`, or None if it is."""
    opt = OPTIONS[key]
    if value is None:
        return None
    if opt.type is int and (isinstance(value, bool) or not isinstance(value, int) or value < 0):
        return "must be a whole number"
    if opt.bounds and opt.type is int and not opt.bounds[0] <= value <= opt.bounds[1]:
        return f"must be between {opt.bounds[0]} and {opt.bounds[1]}"
    if opt.type is not int and not isinstance(value, opt.type):
        return f"must be a {'list' if opt.type is list else opt.type.__name__}"
    if opt.choices and value not in opt.choices:
        return f"must be one of: {', '.join(opt.choices)}"
    return None


_warned: set[str] = set()


def resolve(key: str, config: dict | None = None) -> tuple[object, str]:
    """Effective value for `key` from env > config file > default, plus its source."""
    raw = os.environ.get(env_name(key))
    if raw:
        return parse_value(key, raw), f"env {env_name(key)}"
    cfg = load_config() if config is None else config
    if key in cfg:
        why = problem(key, cfg[key])
        if why is None:
            return cfg[key], "config"
        if key not in _warned:  # a bad value falls back to the default instead of crashing later
            _warned.add(key)
            print(f"whisperer: ignoring {key} = {cfg[key]!r} in {CONFIG_FILE}: {why}", file=sys.stderr)
        return OPTIONS[key].default, f"default ({key} in config ignored: {why})"
    return OPTIONS[key].default, "default"


# ---------------------------------------------------------------- writing


def _toml(value) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, list):
        return "[" + ", ".join(json.dumps(str(v), ensure_ascii=False) for v in value) + "]"
    return json.dumps(str(value), ensure_ascii=False)


def template() -> str:
    lines = [
        "# whisperer configuration.",
        "# Precedence: command-line flag > WHISPERER_* env var > this file > built-in default.",
        "# Uncomment a line to change it. `whisperer config` shows the effective values.",
        "",
    ]
    for key, opt in OPTIONS.items():
        lines.append(f"# {opt.help}  (env {env_name(key)})")
        lines.append(f"# {key} = {_toml(opt.default if opt.default is not None else '')}")
        lines.append("")
    return "\n".join(lines)


def _write_atomic(path: Path, text: str) -> None:
    """Write via a sibling temp file + os.replace so a crash never leaves a truncated file.
    Resolves symlinks first so symlinked dotfiles (config.toml, keyterms.txt) stay symlinks."""
    import threading

    target = path.resolve()
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.with_name(f".{target.name}.{os.getpid()}.{threading.get_ident()}.tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(text)
        tmp.replace(target)
    except Exception:
        tmp.unlink(missing_ok=True)
        raise


def ensure_config_file() -> Path:
    if not CONFIG_FILE.exists():
        _write_atomic(CONFIG_FILE, template())
    return CONFIG_FILE


def set_value(key: str, value) -> None:
    """Set (or with value=None, comment out) a key, keeping the rest of the
    file and its comments intact."""
    if key not in OPTIONS:
        raise KeyError(key)
    why = problem(key, value)
    if why:
        raise ValueError(f"{key} {why}")
    text = ensure_config_file().read_text()
    active = re.compile(rf"^{key}\s*=.*$", re.M)
    commented = re.compile(rf"^#\s*{key}\s*=.*$", re.M)
    if value is None:
        text = active.sub(lambda m: "# " + m.group(0), text)
    else:
        line = f"{key} = {_toml(value)}"
        if active.search(text):
            text = active.sub(lambda m: line, text, count=1)
        elif commented.search(text):
            text = commented.sub(lambda m: line, text, count=1)
        else:
            text = text.rstrip("\n") + f"\n{line}\n"
    tomllib.loads(text)  # never write a broken file
    _write_atomic(CONFIG_FILE, text)


def _migrate_legacy() -> None:
    """Fold the old settings.json (device only) into config.toml."""
    if not _LEGACY_SETTINGS.exists():
        return
    try:
        old = json.loads(_LEGACY_SETTINGS.read_text())
    except ValueError:
        old = {}
    _LEGACY_SETTINGS.unlink()
    for k, v in old.items():
        if k in OPTIONS:
            set_value(k, v)


# ---------------------------------------------------------------- keyterms


_COMMENT = re.compile(r"(?:^|\s)#")


def load_keyterms(cli_terms: list[str] | None, file: Path | None, config_terms: list[str] | None = None) -> list[str]:
    """Merge keyterms from the CLI / env (comma-separated), the config file's
    `keyterms` list, and a file with one term per line. `#` at the start of a
    line or after a space starts a comment, so C# and F# survive."""
    terms: list[str] = []
    for t in cli_terms or []:
        terms += [p.strip() for p in t.split(",")]
    terms += list(config_terms or [])
    path = file or KEYTERMS_FILE
    if path.exists():
        for line in path.read_text().splitlines():
            line = _COMMENT.split(line, 1)[0].strip()
            if line:
                terms.append(line)
    seen: set[str] = set()
    return [t for t in terms if t and not (t in seen or seen.add(t))]
