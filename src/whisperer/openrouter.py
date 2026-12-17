"""Minimal client for OpenRouter's /audio/transcriptions endpoint."""

from __future__ import annotations

import base64
import re
import threading
import time
from dataclasses import dataclass, field

import httpx

BASE_URL = "https://openrouter.ai/api/v1"
API_URL = f"{BASE_URL}/audio/transcriptions"


def split_provider(model: str) -> tuple[str, str | None]:
    """'openai/gpt-oss-20b@groq' -> ('openai/gpt-oss-20b', 'groq').
    The suffix pins one OpenRouter provider (no fallback to others)."""
    model, _, provider = model.partition("@")
    return model, provider or None


def pin(provider: str) -> dict:
    return {"order": [provider], "allow_fallbacks": False}


# What we demand of providers. A model without a matching one fails; OpenRouter
# never falls back to a provider that doesn't meet the demand.
DEFAULT_DATA_POLICY = "zdr"
DATA_POLICIES: dict[str, dict] = {
    "zdr": {"zdr": True},
    "deny": {"data_collection": "deny"},
    "any": {},
}


def provider_body(preferences: dict | None, data_policy: str) -> dict | None:
    """The request's `provider` object, or None when there is nothing to ask for."""
    if data_policy not in DATA_POLICIES:  # never send data under a laxer policy than asked for
        raise ValueError(f"data_policy must be one of {', '.join(DATA_POLICIES)}, not {data_policy!r}")
    return {**(preferences or {}), **DATA_POLICIES[data_policy]} or None


def explain(message: str, data_policy: str) -> str:
    """Show the request policy alongside OpenRouter's own explanation."""
    if "data policy" not in message.lower():
        return message
    return (f'{message} (whisperer data_policy = "{data_policy}"; '
            'OpenRouter account settings and guardrails still apply)')


class TranscriptionError(RuntimeError):
    def __init__(self, message: str, status: int | None = None) -> None:
        super().__init__(message)
        self.status = status


@dataclass
class Result:
    text: str
    usage: dict = field(default_factory=dict)
    keyterms_dropped: bool = False  # provider rejected keyterms; retried without
    provider: str | None = None  # which OpenRouter provider served it, when reported

    @property
    def cost(self) -> float | None:
        return usage_cost(self.usage)


def usage_cost(usage: dict) -> float | None:
    """What a request really cost. With BYOK (your own provider key) OpenRouter
    reports cost 0 (or just its fee) and puts the provider's charge in
    cost_details.upstream_inference_cost."""
    c = usage.get("cost")
    if c is None:
        return None
    upstream = (usage.get("cost_details") or {}).get("upstream_inference_cost") if usage.get("is_byok") else None
    return float(c) + float(upstream or 0)


# Rate limits and brief provider outages: worth a quick retry.
RETRY_STATUSES = {429, 502, 503, 504}


_client: httpx.Client | None = None
_client_lock = threading.Lock()


def client() -> httpx.Client:
    """One shared HTTP client, so transcription and cleanup reuse the same
    keep-alive connection instead of a new TLS handshake per request."""
    global _client
    with _client_lock:
        if _client is None:
            _client = httpx.Client(limits=httpx.Limits(max_keepalive_connections=4, keepalive_expiry=300))
        return _client


def _send(url: str, **kwargs) -> httpx.Response:
    return client().post(url, **kwargs)


def post_with_retry(url: str, *, retries: int = 2, base_delay: float = 0.6,
                    deadline: float | None = None, **kwargs) -> httpx.Response:
    """POST that retries 429/502/503/504 with short exponential backoff
    (0.6 s, 1.2 s, …), honouring a small Retry-After header. Returns the last
    response either way, so callers handle errors as before. With `deadline`
    (a time.monotonic() value) all attempts together stay within it: each
    attempt's timeout shrinks to the time left, and no retry starts after it."""
    timeout = kwargs.pop("timeout", None)
    for attempt in range(retries + 1):
        if deadline is not None:
            left = deadline - time.monotonic()
            if left <= 0:
                raise httpx.TimeoutException("deadline passed")
            timeout = left if timeout is None else min(timeout, left)
        resp = _send(url, timeout=timeout, **kwargs)
        if resp.status_code not in RETRY_STATUSES or attempt == retries:
            return resp
        delay = base_delay * 2**attempt
        try:
            delay = max(delay, min(float(resp.headers.get("retry-after", 0)), 5.0))
        except ValueError:
            pass
        if deadline is not None and time.monotonic() + delay >= deadline:
            return resp
        time.sleep(delay)
    return resp


def _post(payload: dict, key: str, timeout: float, data_policy: str) -> dict:
    try:
        resp = post_with_retry(
            API_URL,
            json=payload,
            headers={"Authorization": f"Bearer {key}", "X-Title": "whisperer"},
            timeout=timeout,
        )
    except httpx.HTTPError as e:
        raise TranscriptionError(f"request failed: {e}") from e
    try:
        body = resp.json()
    except ValueError:
        body = None
    if resp.status_code != 200:
        msg = body.get("error", {}).get("message") if isinstance(body, dict) else None
        detail = explain(str(msg or resp.text[:500]), data_policy)
        raise TranscriptionError(f"HTTP {resp.status_code}: {detail}", resp.status_code)
    if not isinstance(body, dict) or "text" not in body:
        raise TranscriptionError(f"unexpected response: {resp.text[:500]}")
    return body


def stt_timeout(seconds: float) -> float:
    """Request timeout scaled to clip length so a stuck STT endpoint fails in
    ~25-30 s on typical short dictations instead of waiting 2 full minutes."""
    if seconds <= 0:
        return 120.0
    return min(25.0 + seconds * 0.5, 120.0)


def transcribe_full(
    audio: bytes,
    *,
    model: str,
    audio_format: str = "wav",
    language: str | None = None,
    keyterms: list[str] | None = None,
    prompt: str | None = None,
    data_policy: str = DEFAULT_DATA_POLICY,
    api_key: str | None = None,
    timeout: float = 120.0,
) -> Result:
    """Send audio bytes to OpenRouter and return transcript + usage.

    If the provider rejects the keyterms/prompt hints (HTTP 400), retries once
    without them and flags it on the result."""
    from .credentials import get_api_key

    key = api_key or get_api_key()
    if not key:
        raise TranscriptionError("no OpenRouter API key: run `whisperer key set`")

    model, provider = split_provider(model)
    payload: dict = {
        "model": model,
        "input_audio": {"data": base64.b64encode(audio).decode("ascii"), "format": audio_format},
    }
    if language:
        payload["language"] = language
    if prefs := provider_body(pin(provider) if provider else None, data_policy):
        payload["provider"] = prefs
    hints = {}
    if keyterms:
        hints["keyterms"] = keyterms
    if prompt:
        hints["prompt"] = prompt

    try:
        body = _post({**payload, **hints}, key, timeout, data_policy)
        dropped = False
    except TranscriptionError as e:
        if not hints or e.status != 400:
            raise
        body = _post(payload, key, timeout, data_policy)
        dropped = True
    provider = body.get("provider")
    return Result(clean(body["text"]), body.get("usage") or {}, dropped,
                  provider if isinstance(provider, str) else None)


def transcribe(audio: bytes, **kwargs) -> str:
    return transcribe_full(audio, **kwargs).text


_SPECIAL_TOKEN = re.compile(r"<\|[^|>]*\|>")
# Sound-event annotations like "[pause]", "[typing sound]", "[rustling noise]".
EVENT_TAG = re.compile(r"(?<!\w)\[[a-z][a-z _-]{1,40}\]")


def clean(text: str) -> str:
    """Drop model control tokens (fish-audio's ``<|speaker:0|>``) and
    sound-event tags (``[pause]``) so only spoken words get pasted."""
    text = EVENT_TAG.sub(" ", _SPECIAL_TOKEN.sub(" ", text))
    text = re.sub(r"\s+", " ", text)
    return re.sub(r"\s+([.,!?;:])", r"\1", text).strip()
