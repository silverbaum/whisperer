"""config.toml round trips (conftest points CONFIG_FILE at a temp dir)."""

from whisperer import config
from whisperer.cleanup import DEFAULT_GUIDE


def test_multiline_guide_text_round_trips_and_unsets():
    config.set_value("cleanup_guide_text", DEFAULT_GUIDE + '\nwith "quotes" and ä')
    config.set_value("cleanup_guide", False)
    cfg = config.load_config()
    assert cfg["cleanup_guide_text"] == DEFAULT_GUIDE + '\nwith "quotes" and ä'
    assert cfg["cleanup_guide"] is False
    config.set_value("cleanup_guide_text", None)
    assert "cleanup_guide_text" not in config.load_config()
    assert config.resolve("cleanup_guide_text")[0] is None


def test_bad_config_values_fall_back_to_defaults(capsys):
    config.CONFIG_FILE.parent.mkdir(parents=True, exist_ok=True)
    config.CONFIG_FILE.write_text('cleanup_routing = "fastest"\nhistory_size = "200"\nmode = "hold"\n')
    config._warned.clear()
    assert config.resolve("cleanup_routing")[0] == "auto"
    assert config.resolve("history_size")[0] == 200
    assert config.resolve("mode")[0] == "hold"
    assert "ignoring cleanup_routing" in capsys.readouterr().err


def test_set_value_rejects_invalid_choices():
    import pytest
    with pytest.raises(ValueError):
        config.set_value("cleanup_routing", "fastest")
    with pytest.raises(ValueError):
        config.parse_value("insert", "teleport")


def test_hash_inside_a_term_is_not_a_comment(tmp_path):
    f = tmp_path / "k.txt"
    f.write_text("# languages\nC#\nF#  # functional\nKvasir #name\n")
    assert config.load_keyterms(None, f) == ["C#", "F#", "Kvasir"]


def test_max_record_seconds_round_trips_and_validates():
    import pytest

    assert config.resolve("max_record_seconds")[0] == 600
    config.set_value("max_record_seconds", 120)
    assert config.resolve("max_record_seconds") == (120, "config")
    config.set_value("max_record_seconds", 0)
    assert config.resolve("max_record_seconds") == (0, "config")
    with pytest.raises(ValueError):
        config.parse_value("max_record_seconds", "-5")


def test_load_config_non_strict_raises_value_error_on_bad_toml():
    import pytest

    config.CONFIG_FILE.parent.mkdir(parents=True, exist_ok=True)
    config.CONFIG_FILE.write_text("not = [valid toml\n")
    with pytest.raises(ValueError, match="not valid TOML"):
        config.load_config(strict=False)


def test_atomic_write_leaves_no_temp_files_and_is_private():
    import stat

    config.set_value("language", "fi")
    assert stat.S_IMODE(config.CONFIG_FILE.stat().st_mode) == 0o600
    assert list(config.CONFIG_FILE.parent.glob("*.tmp")) == []


def test_atomic_write_preserves_symlinks(tmp_path):
    from whisperer.tui.keyterms import write_file

    dotfiles = tmp_path / "dotfiles"
    dotfiles.mkdir()
    real_cfg = dotfiles / "config.toml"
    real_cfg.write_text('language = "en"\n')
    config.CONFIG_FILE.parent.mkdir(parents=True, exist_ok=True)
    config.CONFIG_FILE.symlink_to(real_cfg)

    config.set_value("language", "fi")
    assert config.CONFIG_FILE.is_symlink()
    assert config.CONFIG_FILE.resolve() == real_cfg.resolve()
    assert 'language = "fi"' in real_cfg.read_text()
    assert list(dotfiles.glob("*.tmp")) == []

    # Also preserves a dangling symlink (e.g. keyterms.txt not yet created in dotfiles).
    real_kt = dotfiles / "keyterms.txt"
    kt_link = tmp_path / "keyterms.txt"
    kt_link.symlink_to(real_kt)
    write_file(kt_link, "Kvasir\n")
    assert kt_link.is_symlink() and real_kt.read_text() == "Kvasir\n"
