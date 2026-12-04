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
