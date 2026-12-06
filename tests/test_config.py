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
