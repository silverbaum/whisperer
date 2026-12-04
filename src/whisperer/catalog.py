"""Model lists for the pickers: a curated shortlist with notes, plus every
model OpenRouter offers, fetched live and cached for a day.

Notes on curated models come from one person's Finnish/English bench
(7 dictation clips for STT, 7 sentences × 3 rounds for cleanup), not from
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
        ("microsoft/mai-transcribe-2", "fast, cheap · 23% WER in our bench · masks profanity"),
        ("elevenlabs/scribe-v2", "most accurate in our bench (18% WER) · keeps profanity"),
        ("microsoft/azure-llm-speech", "accurate (19% WER) · masks profanity"),
        ("assemblyai/universal-3-6-pro", "fastest (~0.4 s) · 23% WER"),
        ("microsoft/mai-transcribe-2.5", "newer MAI · 21% WER, same price · some 5–8 s replies (Dec 2026)"),
    ],
    "cleanup": [
        ("mistralai/ministral-3b-2512", "21/21 with the guide · fastest, ~0.4 s · $0.016 per 1000"),
        ("openai/gpt-6-luna", "21/21 in our test · ~0.9 s · $0.05 per 1000"),
        ("anthropic/claude-haiku-5.5", "18/21 · ~0.7 s · misses some corrections · $0.065 per 1000"),
        ("deepseek/deepseek-v4.1-flash-1017", "19/21 · sometimes skips spoken corrections"),
        ("z-ai/glm-5.3-flash", "20/21 · occasional slow reply"),
        ("amazon/nova-micro-v1", "10/21 · ~0.5 s · can translate or follow dictated requests"),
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


def stt_price(pricing: dict) -> tuple[str, float]:
    """OpenRouter mixes units for STT: most models give USD per second in
    `prompt`, some (Microsoft) give USD per hour, and a few are priced per
    token. Normalise to USD per hour of audio where possible."""
    p, c = _f(pricing.get("prompt")), _f(pricing.get("completion"))
    if p == 0 and c == 0:
        return "free", 0.0
    if c > 0:  # token-priced (LLM-based transcription)
        return f"${p * 1e6:.2f}/${c * 1e6:.2f} per M tokens", c * 1e6
    hourly = p if p >= 0.01 else p * 3600
    return f"${hourly:.2f}/h", hourly


def chat_price(pricing: dict) -> tuple[str, float]:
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
