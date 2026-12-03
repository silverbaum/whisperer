"""The OpenRouter API key: environment variable first, then the macOS Keychain.

The key is never written to config.toml or any other file. `keyring` talks to
the Keychain directly, so the key doesn't show up in process listings either.
"""

from __future__ import annotations

import os
from dataclasses import dataclass

import httpx

ENV_VAR = "OPENROUTER_API_KEY"
SERVICE = "whisperer"
ACCOUNT = "openrouter-api-key"
KEYS_URL = "https://openrouter.ai/keys"


class CredentialError(RuntimeError):
    pass


def _keyring():
    import keyring
    return keyring


def keychain_key() -> str | None:
    try:
        return _keyring().get_password(SERVICE, ACCOUNT) or None
    except Exception:  # no backend, locked keychain, user denied access…
        return None


def api_key() -> tuple[str | None, str | None]:
    """(key, source) where source is "env", "keychain" or None."""
    if key := os.environ.get(ENV_VAR, "").strip():
        return key, "env"
    if key := keychain_key():
        return key, "keychain"
    return None, None


def get_api_key() -> str | None:
    return api_key()[0]


def save_api_key(key: str) -> None:
    key = key.strip()
    if not key:
        raise CredentialError("empty key")
    try:
        _keyring().set_password(SERVICE, ACCOUNT, key)
    except Exception as e:
        raise CredentialError(f"could not save to the Keychain: {e}") from e


def delete_api_key() -> bool:
    """Remove the Keychain entry. Returns False if there was none."""
    try:
        _keyring().delete_password(SERVICE, ACCOUNT)
        return True
    except Exception:
        return False


def mask(key: str) -> str:
    return f"{key[:9]}…{key[-4:]}" if len(key) > 16 else "…"


@dataclass(frozen=True)
class KeyCheck:
    ok: bool
    error: str | None = None
    label: str | None = None
    usage: float | None = None  # USD spent with this key
    limit_remaining: float | None = None  # USD left under the key's limit, None = no limit

    def summary(self) -> str:
        if not self.ok:
            return f"invalid: {self.error}"
        parts = ["valid"]
        if self.usage is not None:
            parts.append(f"${self.usage:.2f} used")
        if self.limit_remaining is not None:
            parts.append(f"${self.limit_remaining:.2f} left of its limit")
        return ", ".join(parts)


def check_api_key(key: str, timeout: float = 10.0) -> KeyCheck:
    """Ask OpenRouter whether the key works (GET /api/v1/key, free)."""
    from .openrouter import BASE_URL

    try:
        resp = httpx.get(f"{BASE_URL}/key", headers={"Authorization": f"Bearer {key}"}, timeout=timeout)
    except httpx.HTTPError as e:
        return KeyCheck(False, f"could not reach OpenRouter: {e}")
    if resp.status_code != 200:
        try:
            msg = resp.json()["error"]["message"]
        except (ValueError, KeyError, TypeError):
            msg = resp.text[:200]
        return KeyCheck(False, f"HTTP {resp.status_code}: {msg}")
    data = resp.json().get("data") or {}
    return KeyCheck(True, label=data.get("label"), usage=data.get("usage"),
                    limit_remaining=data.get("limit_remaining"))
