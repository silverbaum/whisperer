"""Safety net: no test may read or write the user's real config, history,
cache or API key, whatever the test itself forgets to stub."""

import sys

import pytest


@pytest.fixture(autouse=True)
def isolated_files(tmp_path, monkeypatch):
    from whisperer import catalog, config, credentials, history

    cfg = tmp_path / "config"
    monkeypatch.setattr(config, "CONFIG_DIR", cfg)
    monkeypatch.setattr(config, "CONFIG_FILE", cfg / "config.toml")
    monkeypatch.setattr(config, "KEYTERMS_FILE", cfg / "keyterms.txt")
    monkeypatch.setattr(config, "_LEGACY_SETTINGS", cfg / "settings.json")
    monkeypatch.setattr(history, "HISTORY_FILE", tmp_path / "data" / "history.jsonl")
    monkeypatch.setattr(catalog, "CACHE_DIR", tmp_path / "cache")
    monkeypatch.setattr(config, "CACHE_DIR", tmp_path / "cache")
    monkeypatch.setattr(config, "DATA_DIR", tmp_path / "data")
    monkeypatch.setattr(config, "SAMPLES_DIR", tmp_path / "data" / "samples")

    class NoKeychain:
        def get_password(self, *a):
            return None

        def set_password(self, *a):
            raise RuntimeError("tests must not write the real Keychain")

        def delete_password(self, *a):
            raise RuntimeError("tests must not touch the real Keychain")

    monkeypatch.setattr(credentials, "_keyring", lambda: NoKeychain())
    # Never query the real TCC state or open System Settings from a test.
    from whisperer import permissions
    monkeypatch.setattr(permissions, "CHECKS", {k: (lambda: True) for k in permissions.CHECKS})
    monkeypatch.setattr(permissions, "request", lambda key: None)
    monkeypatch.setattr(permissions, "open_settings", lambda key: None)
    monkeypatch.setattr(permissions, "accessibility", lambda prompt=False: True)
    monkeypatch.setattr(permissions, "host_app", lambda: "TestTerm")
    # Never read or overwrite the user's clipboard or send a real Cmd+V.
    from whisperer import typer
    monkeypatch.setattr(typer, "_press_paste", lambda: None)
    monkeypatch.setattr(typer, "_pending", None)
    if sys.platform == "darwin":
        from AppKit import NSPasteboard
        board = NSPasteboard.pasteboardWithUniqueName()
        monkeypatch.setattr(typer, "_board", lambda: board)
    else:
        monkeypatch.setattr(typer, "_set_clipboard_cli", lambda text: None)
    for var in list(__import__("os").environ):
        if var.startswith("WHISPERER_"):
            monkeypatch.delenv(var)
    return tmp_path
