"""API key lookup and storage with a fake keyring (the real Keychain is never touched)."""

import httpx
import pytest

from whisperer import credentials as cr


class FakeKeyring:
    def __init__(self, fail=False):
        self.store, self.fail = {}, fail

    def get_password(self, service, account):
        if self.fail:
            raise RuntimeError("keychain locked")
        return self.store.get((service, account))

    def set_password(self, service, account, value):
        if self.fail:
            raise RuntimeError("keychain locked")
        self.store[(service, account)] = value

    def delete_password(self, service, account):
        if (service, account) not in self.store:
            raise KeyError("missing")
        del self.store[(service, account)]


@pytest.fixture
def ring(monkeypatch):
    fake = FakeKeyring()
    monkeypatch.setattr(cr, "_keyring", lambda: fake)
    monkeypatch.delenv(cr.ENV_VAR, raising=False)
    return fake


def test_no_key_anywhere(ring):
    assert cr.api_key() == (None, None)


def test_keychain_key_is_used(ring):
    cr.save_api_key("  sk-or-v1-abcdef1234567890  ")
    assert cr.api_key() == ("sk-or-v1-abcdef1234567890", "keychain")


def test_env_var_wins_over_keychain(ring, monkeypatch):
    cr.save_api_key("sk-or-keychain")
    monkeypatch.setenv(cr.ENV_VAR, "sk-or-env")
    assert cr.api_key() == ("sk-or-env", "env")


def test_delete(ring):
    cr.save_api_key("sk-or-x")
    assert cr.delete_api_key() is True
    assert cr.delete_api_key() is False
    assert cr.get_api_key() is None


def test_broken_keychain_reads_as_missing_and_save_raises(monkeypatch):
    monkeypatch.setattr(cr, "_keyring", lambda: FakeKeyring(fail=True))
    monkeypatch.delenv(cr.ENV_VAR, raising=False)
    assert cr.get_api_key() is None
    with pytest.raises(cr.CredentialError):
        cr.save_api_key("sk-or-x")


def test_empty_key_rejected(ring):
    with pytest.raises(cr.CredentialError):
        cr.save_api_key("   ")


def test_mask_never_shows_the_middle():
    assert cr.mask("sk-or-v1-0123456789abcdef") == "sk-or-v1-…cdef"
    assert cr.mask("short") == "…"


def _get(status, body):
    def fake(url, **kw):
        assert kw["headers"]["Authorization"] == "Bearer sk-test"
        return httpx.Response(status, json=body, request=httpx.Request("GET", url))
    return fake


def test_check_valid_key(monkeypatch):
    monkeypatch.setattr(cr.httpx, "get", _get(200, {"data": {"usage": 3.18, "limit_remaining": 9.77}}))
    c = cr.check_api_key("sk-test")
    assert c.ok and c.summary() == "valid, $3.18 used, $9.77 left of its limit"


def test_check_unlimited_key(monkeypatch):
    monkeypatch.setattr(cr.httpx, "get", _get(200, {"data": {"usage": 0, "limit_remaining": None}}))
    assert cr.check_api_key("sk-test").summary() == "valid, $0.00 used"


def test_check_invalid_key(monkeypatch):
    monkeypatch.setattr(cr.httpx, "get", _get(401, {"error": {"message": "User not found.", "code": 401}}))
    c = cr.check_api_key("sk-test")
    assert not c.ok and c.summary() == "invalid: HTTP 401: User not found."


def test_check_network_error(monkeypatch):
    def boom(url, **kw):
        raise httpx.ConnectError("offline")
    monkeypatch.setattr(cr.httpx, "get", boom)
    c = cr.check_api_key("sk-test")
    assert not c.ok and "could not reach" in c.error
