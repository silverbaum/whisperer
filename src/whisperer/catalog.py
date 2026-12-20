"""Model lists for the pickers: a curated shortlist with notes, plus every
model OpenRouter offers, fetched live and cached for a day.

Notes on curated models come from one person's Finnish/English bench
(10 Finnish/English dictation clips for STT, 26 short checks plus 5 long dictations graded
for meaning by Claude Sonnet 5.5 for cleanup, thinking "auto"), not from
any general benchmark.
"""

from __future__ import annotations

import json
import time
from dataclasses import dataclass
from typing import Literal

import httpx

from . import DEFAULT_MODEL
from .cleanup import DEFAULT_CLEANUP_MODEL
from .config import CACHE_DIR
from .openrouter import BASE_URL

Kind = Literal["stt", "cleanup"]
MAX_AGE = 24 * 3600

# (model id, note). Order is display order.
CURATED: dict[str, list[tuple[str, str]]] = {
    "stt": [
        ("microsoft/mai-transcribe-2.5", "accurate enough to skip cleanup (14% WER) · fast · masks profanity"),
        ("elevenlabs/scribe-v2", "most accurate (13% WER) · use when MAI doesn't answer · keeps profanity"),
        ("nvidia/parakeet-tdt-0.6b-v3", "cheap (25% WER) · English as good as Scribe, Finnish weak: "
                                        "use Luna cleanup · ignores key terms"),
        ("openai/whisper-large-v3-turbo", "dirt cheap (25% WER) · needs cleanup · may translate "
                                          "mixed-language speech · ignores key terms"),
    ],
    "cleanup": [
        ("openai/gpt-6-luna", "25/26 · meaning 4.6/5 · ~175 tok/s · the only one that also repairs "
                              "misheard Finnish · $0.09 per 1000"),
        ("deepseek/deepseek-v4.1-flash-1214", "open · 26/26 · meaning 4.2/5 · ~240 tok/s · $0.045 per 1000"),
        ("qwen/qwen4-35b-a3b", "open · 23/26 · meaning 4.6/5 · fastest (~1.2 s, ~270 tok/s) · "
                               "occasional missed correction · $0.045 per 1000"),
        ("meta/muse-ember-1.1", "20/20 · changes English least · ~0.9 s (1.1 s long) · $0.06 per 1000 · "
                                "zero data retention only via Google"),
    ],
}
DEFAULTS = {"stt": DEFAULT_MODEL, "cleanup": DEFAULT_CLEANUP_MODEL}


@dataclass(frozen=True)
class ModelInfo:
    id: str
    name: str = ""
    price: str = "?"  # human-readable price
    sort_price: float = float("inf")  # for ordering; per audio hour or per M output tokens
    note: str = ""
    curated: bool = False
    default: bool = False

    def matches(self, query: str) -> bool:
        hay = f"{self.id} {self.name}".lower()
        return all(word in hay for word in query.lower().split())


# ---------------------------------------------------------------- pricing


def _f(v) -> float:
    try:
        return float(v)
    except (TypeError, ValueError):
        return 0.0


def _missing(pricing: dict) -> bool:
    """No usable price at all (absent or unparsable), as opposed to a real 0."""
    vals = [pricing.get(k) for k in ("prompt", "completion")]
    return all(v is None or v == "" for v in vals) or any(
        v not in (None, "") and _try_float(v) is None for v in vals)


def _try_float(v) -> float | None:
    try:
        return float(v)
    except (TypeError, ValueError):
        return None


def stt_price(pricing: dict) -> tuple[str, float]:
    """OpenRouter mixes units for STT: most models give USD per second in
    `prompt`, some (Microsoft) give USD per hour, and a few are priced per
    token. Normalise to USD per hour of audio where possible."""
    if _missing(pricing):
        return "?", float("inf")
    p, c = _f(pricing.get("prompt")), _f(pricing.get("completion"))
    if p == 0 and c == 0:
        return "free", 0.0
    if c > 0:  # token-priced (LLM-based transcription)
        return f"${p * 1e6:.2f}/${c * 1e6:.2f} per M tokens", c * 1e6
    hourly = p if p >= 0.01 else p * 3600
    return f"${hourly:.2f}/h", hourly


def chat_price(pricing: dict) -> tuple[str, float]:
    if _missing(pricing):
        return "?", float("inf")
    p, c = _f(pricing.get("prompt")), _f(pricing.get("completion"))
    if p == 0 and c == 0:
        return "free", 0.0
    return f"${p * 1e6:.2f} in / ${c * 1e6:.2f} out per M", c * 1e6


# ---------------------------------------------------------------- fetching


def _url(kind: Kind) -> tuple[str, dict]:
    if kind == "stt":
        return f"{BASE_URL}/models", {"output_modalities": "transcription"}
    return f"{BASE_URL}/models", {}


def _usable_for_cleanup(m: dict) -> bool:
    arch = m.get("architecture") or {}
    return ("text" in (arch.get("input_modalities") or ["text"])
            and "text" in (arch.get("output_modalities") or ["text"])
            and not m["id"].endswith(":batch"))


def _parse(kind: Kind, raw: list[dict]) -> list[ModelInfo]:
    notes = dict(CURATED[kind])
    price_fn = stt_price if kind == "stt" else chat_price
    out = []
    for m in raw:
        if kind == "cleanup" and not _usable_for_cleanup(m):
            continue
        label, sort = price_fn(m.get("pricing") or {})
        out.append(ModelInfo(id=m["id"], name=m.get("name", ""), price=label, sort_price=sort,
                             note=notes.get(m["id"], ""), curated=m["id"] in notes,
                             default=m["id"] == DEFAULTS[kind]))
    return out


def _cache_file(kind: Kind):
    return CACHE_DIR / f"models-{kind}.json"


def _fetch_raw(kind: Kind, timeout: float) -> list[dict]:
    url, params = _url(kind)
    resp = httpx.get(url, params=params, timeout=timeout)
    resp.raise_for_status()
    return resp.json()["data"]


def fetch_models(kind: Kind, *, refresh: bool = False, timeout: float = 10.0) -> tuple[list[ModelInfo], str]:
    """All models of a kind, plus where they came from: "live", "cache",
    "stale cache" (OpenRouter unreachable) or "offline" (curated only)."""
    cache = _cache_file(kind)
    cached = None
    try:
        cached = json.loads(cache.read_text())
    except (OSError, ValueError):
        pass
    if cached and not refresh and time.time() - cached.get("fetched", 0) < MAX_AGE:
        return _parse(kind, cached["data"]), "cache"
    try:
        raw = _fetch_raw(kind, timeout)
    except (httpx.HTTPError, KeyError, ValueError):
        if cached:
            return _parse(kind, cached["data"]), "stale cache"
        return [ModelInfo(id=i, note=n, curated=True, default=i == DEFAULTS[kind])
                for i, n in CURATED[kind]], "offline"
    try:
        cache.parent.mkdir(parents=True, exist_ok=True)
        cache.write_text(json.dumps({"fetched": time.time(), "data": raw}))
    except OSError:
        pass
    return _parse(kind, raw), "live"


# ---------------------------------------------------------------- ordering


def shortlist_first(kind: Kind, models: list[ModelInfo], current: str | None = None) -> list[ModelInfo]:
    """Curated models in their listed order, then the current model if it
    isn't curated, then everything else from cheapest to most expensive."""
    by_id = {m.id: m for m in models}
    order = [i for i, _ in CURATED[kind] if i in by_id]
    if current and current in by_id and current not in order:
        order.append(current)
    rest = sorted((m for m in models if m.id not in order), key=lambda m: (m.sort_price, m.id))
    return [by_id[i] for i in order] + rest


def search(models: list[ModelInfo], query: str) -> list[ModelInfo]:
    return [m for m in models if m.matches(query)] if query.strip() else list(models)


def find(models: list[ModelInfo], model_id: str) -> ModelInfo | None:
    return next((m for m in models if m.id == model_id), None)
