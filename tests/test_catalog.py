"""Model catalog: price normalisation, curated ordering, caching and offline fallbacks."""

import json
import time

import httpx
import pytest

from whisperer import catalog as cat

STT_RAW = [
    {"id": "microsoft/mai-transcribe-2.5", "name": "MAI 2.5", "pricing": {"prompt": "0.1", "completion": "0"}},
    {"id": "elevenlabs/scribe-v2", "name": "Scribe", "pricing": {"prompt": "0.0000611111", "completion": "0"}},
    {"id": "fish-audio/transcribe-2-pro:free", "name": "Fish", "pricing": {"prompt": "0", "completion": "0"}},
    {"id": "openai/gpt-4o-transcribe", "name": "4o", "pricing": {"prompt": "0.0000025", "completion": "0.00001"}},
    {"id": "qwen/qwen3-asr-0.6b", "name": "Qwen ASR", "pricing": {"prompt": "0.00000333", "completion": "0"}},
]
CHAT_RAW = [
    {"id": "openai/gpt-6-luna", "name": "Luna", "pricing": {"prompt": "0.0000001", "completion": "0.0000005"}},
    {"id": "acme/image-gen", "name": "Img", "architecture": {"input_modalities": ["text"],
                                                             "output_modalities": ["image"]},
     "pricing": {"prompt": "0", "completion": "0"}},
    {"id": "openai/gpt-6-luna:batch", "name": "Luna batch", "pricing": {"prompt": "0", "completion": "0"}},
    {"id": "acme/cheap", "name": "Cheap", "pricing": {"prompt": "0.00000001", "completion": "0.00000002"}},
]


@pytest.mark.parametrize("pricing, label, hourly", [
    ({"prompt": "0.1", "completion": "0"}, "$0.10/h", 0.1),            # already per hour
    ({"prompt": "0.0000611111", "completion": "0"}, "$0.22/h", 0.22),  # per second
    ({"prompt": "0", "completion": "0"}, "free", 0.0),
])
def test_stt_price_normalised_to_hourly(pricing, label, hourly):
    got_label, got = cat.stt_price(pricing)
    assert got_label == label and got == pytest.approx(hourly, abs=0.005)


def test_token_priced_stt_model():
    label, _ = cat.stt_price({"prompt": "0.0000025", "completion": "0.00001"})
    assert label == "$2.50/$10.00 per M tokens"


def test_chat_price():
    assert cat.chat_price({"prompt": "0.0000001", "completion": "0.0000005"})[0] == "$0.10 in / $0.50 out per M"


def test_parse_marks_curated_and_default():
    models = {m.id: m for m in cat._parse("stt", STT_RAW)}
    mai = models["microsoft/mai-transcribe-2.5"]
    assert mai.curated and mai.default and "WER" in mai.note
    assert not models["qwen/qwen3-asr-0.6b"].curated


def test_cleanup_list_drops_non_text_and_batch_models():
    ids = [m.id for m in cat._parse("cleanup", CHAT_RAW)]
    assert ids == ["openai/gpt-6-luna", "acme/cheap"]


def test_shortlist_first_orders_curated_then_current_then_cheapest():
    models = cat._parse("stt", STT_RAW)
    ordered = [m.id for m in cat.shortlist_first("stt", models, current="openai/gpt-4o-transcribe")]
    assert ordered[:2] == ["microsoft/mai-transcribe-2.5", "elevenlabs/scribe-v2"]  # curated order
    assert ordered[2] == "openai/gpt-4o-transcribe"  # current, though not curated
    assert ordered[3:] == ["fish-audio/transcribe-2-pro:free", "qwen/qwen3-asr-0.6b"]  # by price


def test_search_matches_all_words_in_id_or_name():
    models = cat._parse("stt", STT_RAW)
    assert [m.id for m in cat.search(models, "openai 4o")] == ["openai/gpt-4o-transcribe"]
    assert [m.id for m in cat.search(models, "ELEVENLABS")] == ["elevenlabs/scribe-v2"]
    assert [m.id for m in cat.search(models, "qwen asr")] == ["qwen/qwen3-asr-0.6b"]  # name or id
    assert len(cat.search(models, "  ")) == len(models)


@pytest.fixture
def cache_dir(tmp_path, monkeypatch):
    monkeypatch.setattr(cat, "CACHE_DIR", tmp_path)
    return tmp_path


def test_fetch_live_then_cached(cache_dir, monkeypatch):
    calls = []
    monkeypatch.setattr(cat, "_fetch_raw", lambda kind, timeout: calls.append(kind) or STT_RAW)
    models, source = cat.fetch_models("stt")
    assert source == "live" and len(models) == 5
    models, source = cat.fetch_models("stt")
    assert source == "cache" and calls == ["stt"]
    _, source = cat.fetch_models("stt", refresh=True)
    assert source == "live" and calls == ["stt", "stt"]


def test_expired_cache_is_refetched(cache_dir, monkeypatch):
    (cache_dir / "models-stt.json").write_text(json.dumps({"fetched": time.time() - 2 * cat.MAX_AGE,
                                                           "data": STT_RAW[:1]}))
    monkeypatch.setattr(cat, "_fetch_raw", lambda kind, timeout: STT_RAW)
    models, source = cat.fetch_models("stt")
    assert source == "live" and len(models) == 5


def _offline(kind, timeout):
    raise httpx.ConnectError("offline")


def test_offline_uses_stale_cache(cache_dir, monkeypatch):
    (cache_dir / "models-stt.json").write_text(json.dumps({"fetched": 0, "data": STT_RAW[:2]}))
    monkeypatch.setattr(cat, "_fetch_raw", _offline)
    models, source = cat.fetch_models("stt")
    assert source == "stale cache" and len(models) == 2


def test_offline_without_cache_falls_back_to_curated(cache_dir, monkeypatch):
    monkeypatch.setattr(cat, "_fetch_raw", _offline)
    models, source = cat.fetch_models("cleanup")
    assert source == "offline"
    assert [m.id for m in models] == [i for i, _ in cat.CURATED["cleanup"]]
    assert all(m.curated for m in models) and [m.id for m in models if m.default] == [cat.DEFAULTS["cleanup"]]


def test_missing_price_is_unknown_not_free():
    assert cat.stt_price({})[0] == "?"
    assert cat.chat_price({"prompt": None, "completion": None})[0] == "?"
    assert cat.chat_price({"prompt": "0", "completion": "0"})[0] == "free"
