"""Minimal client for OpenRouter's /audio/transcriptions endpoint."""

from __future__ import annotations

import base64
import json
import re
import sys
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


def _get(url: str, **kwargs) -> httpx.Response:
    return client().get(url, **kwargs)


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


@dataclass
class Segment:
    start: float
    end: float
    speaker: int
    text: str


@dataclass
class DiarizedResult:
    segments: list[Segment]
    usage: dict = field(default_factory=dict)
    dropped_keyterms: bool = False  # provider rejected keyterms; retried without


def _post_diarized(data: dict, audio: bytes, audio_format: str, key: str, timeout: float,
                   data_policy: str) -> dict:
    from .audio import API_FORMAT

    api_format = API_FORMAT.get(audio_format, "wav")  # opus/vorbis ride in Ogg
    mime = {"flac": "audio/flac", "ogg": "audio/ogg"}.get(api_format, "audio/wav")
    try:
        resp = post_with_retry(
            API_URL,
            data=data,
            files={"file": ("audio." + api_format, audio, mime)},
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
        err = body.get("error") if isinstance(body, dict) else None
        msg = err.get("message") if isinstance(err, dict) else None
        raise TranscriptionError(
            f"HTTP {resp.status_code}: {explain(str(msg or resp.text[:500]), data_policy)}", resp.status_code)
    if not isinstance(body, dict):
        raise TranscriptionError(f"unexpected response: {resp.text[:500]}")
    return body


_warned_no_speaker = False


def transcribe_diarized(
    audio: bytes,
    *,
    model: str,
    audio_format: str = "flac",
    language: str | None = None,
    keyterms: list[str] | None = None,
    data_policy: str = DEFAULT_DATA_POLICY,
    api_key: str | None = None,
    timeout: float = 180.0,
) -> DiarizedResult:
    """Transcribe with speaker diarization (multipart, verbose_json). Like
    transcribe_full, a 400 with keyterms retries once without them."""
    from .credentials import get_api_key

    key = api_key or get_api_key()
    if not key:
        raise TranscriptionError("no OpenRouter API key: run `whisperer key set`")

    model, provider = split_provider(model)
    data = {"model": model, "response_format": "verbose_json", "diarize": "true"}
    if language:
        data["language"] = language
    if prefs := provider_body(pin(provider) if provider else None, data_policy):
        data["provider"] = json.dumps(prefs)
    dropped = False
    try:  # one form field per key term: a JSON list counts as a single term, refused over 100 characters
        body = _post_diarized({**data, **({"keyterms": keyterms} if keyterms else {})},
                              audio, audio_format, key, timeout, data_policy)
    except TranscriptionError as e:
        if not keyterms or e.status != 400:
            raise
        body = _post_diarized(data, audio, audio_format, key, timeout, data_policy)
        dropped = True
    segments = []
    raw_segments = [s for s in body.get("segments") or [] if isinstance(s, dict)]
    global _warned_no_speaker
    if raw_segments and not any("speaker" in s for s in raw_segments) and not _warned_no_speaker:
        _warned_no_speaker = True  # once per run
        print(f"whisperer: {model} returned segments without speaker labels; it did not diarize, "
              "so everyone will show as one speaker", file=sys.stderr)
    for s in body.get("segments") or []:
        if not isinstance(s, dict):
            raise TranscriptionError(f"malformed segment in response: {str(s)[:200]}")
        text = clean(str(s.get("text") or ""))
        if not text:
            continue
        try:
            segments.append(Segment(float(s.get("start") or 0), float(s.get("end") or 0),
                                    int(s.get("speaker") or 0), text))
        except (TypeError, ValueError) as e:
            raise TranscriptionError(f"malformed segment in response ({e}): {str(s)[:200]}") from e
    return DiarizedResult(segments, body.get("usage") or {}, dropped)


def chat(
    messages: list[dict],
    *,
    model: str,
    data_policy: str = DEFAULT_DATA_POLICY,
    reasoning: str | None = None,
    preferences: dict | None = None,
    timeout: float = 120.0,
    api_key: str | None = None,
) -> tuple[str, dict]:
    """One chat completion; returns (reply text, usage). `model@provider` pins a provider and
    wins over `preferences` (cleanup.ROUTING). `reasoning` is an effort or "off"."""
    from .credentials import get_api_key

    key = api_key or get_api_key()
    if not key:
        raise TranscriptionError("no OpenRouter API key: run `whisperer key set`")

    model, provider = split_provider(model)
    payload: dict = {"model": model, "messages": messages}
    if prefs := provider_body(pin(provider) if provider else preferences, data_policy):
        payload["provider"] = prefs
    if reasoning:
        payload["reasoning"] = {"enabled": False} if reasoning == "off" else {"effort": reasoning, "exclude": True}
    try:
        while True:
            resp = post_with_retry(
                f"{BASE_URL}/chat/completions",
                json=payload,
                headers={"Authorization": f"Bearer {key}", "X-Title": "whisperer"},
                timeout=timeout,
            )
            if resp.status_code != 400 or "reasoning" not in payload or "reasoning" not in resp.text.lower():
                break
            del payload["reasoning"]  # the model rejects this setting (some can't turn it off)
    except httpx.HTTPError as e:
        raise TranscriptionError(f"request failed: {e}") from e
    try:
        body = resp.json()
    except ValueError:
        body = None
    if resp.status_code != 200:
        err = body.get("error") if isinstance(body, dict) else None
        msg = err.get("message") if isinstance(err, dict) else None
        raise TranscriptionError(
            f"HTTP {resp.status_code}: {explain(str(msg or resp.text[:500]), data_policy)}", resp.status_code)
    try:
        content = body["choices"][0]["message"]["content"]
    except (KeyError, IndexError, TypeError):
        content = None
    if not isinstance(content, str):
        raise TranscriptionError(f"unexpected response: {resp.text[:500]}")
    return content, (body.get("usage") or {})


def _zdr_rows(api_key: str | None) -> list | None:
    """The ZDR endpoint rows, or None when the list can't be fetched (never fatal)."""
    from .credentials import get_api_key

    key = api_key or get_api_key()
    try:
        resp = _get(f"{BASE_URL}/endpoints/zdr", headers={"Authorization": f"Bearer {key}"}, timeout=15.0)
        if resp.status_code != 200:
            return None
        return resp.json().get("data") or []
    except (httpx.HTTPError, ValueError, AttributeError):
        return None


def summary_model_warning(model: str, data_policy: str, api_key: str | None = None) -> str | None:
    """A warning (not a block) when `model` has no ZDR endpoint under `zdr`: the summary
    call would then fail only after the meeting. None if fine or unknown."""
    if data_policy != "zdr":
        return None
    rows = _zdr_rows(api_key)
    if rows is None:
        return None
    base, _ = split_provider(model)
    if any(isinstance(r, dict) and r.get("model_id") == base for r in rows):
        return None
    return (f"warning: {base} has no zero-data-retention endpoint (data_policy = zdr), so the summary "
            "will probably fail; pick another meeting_summary_model or relax data_policy "
            "(the transcript is kept either way, and `whisperer meetings summarize N` retries)")


def meeting_model_problem(model: str, data_policy: str, api_key: str | None = None) -> str | None:
    """Why `model` can't be used for meetings under `data_policy`, or None.
    Only `zdr` is checked up front (the ZDR endpoint list says which endpoints
    diarize); other policies fail lazily with the provider's 400. A metadata
    hiccup never blocks recording."""
    if data_policy != "zdr":
        return None
    rows = _zdr_rows(api_key)
    if rows is None:
        return None
    base, pinned = split_provider(model)
    mine = [r for r in rows if isinstance(r, dict) and r.get("model_id") == base]
    if pinned:  # the pin means no other provider will ever serve it
        want = pinned.lower()
        on_pin = [r for r in mine if want in (str(r.get("provider_name") or "").lower(),
                                              str(r.get("tag") or "").lower().split("/")[0])]
        if any(r.get("supports_diarization") for r in on_pin):
            return None
        if mine:
            return (f"{base}@{pinned} has no zero-data-retention endpoint that supports diarization "
                    "(data_policy = zdr)")
    if any(r.get("supports_diarization") for r in mine):
        return None
    if not mine:
        return f"{base} has no zero-data-retention endpoint (data_policy = zdr); pick another meeting_model or relax data_policy"
    return f"{base} has no zero-data-retention endpoint that supports diarization (data_policy = zdr)"
