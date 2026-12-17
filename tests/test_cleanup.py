"""Answer extraction and safety guards in the cleanup step (HTTP mocked)."""

import httpx
import pytest

from whisperer import cleanup as cl
from whisperer import openrouter


def reply(content, finish="stop", status=200, cost=0.0001):
    def fake(url, **kw):
        if status != 200:
            body = {"error": {"message": "nope"}}
        else:
            body = {"choices": [{"message": {"content": content}, "finish_reason": finish}],
                    "usage": {"cost": cost}}
        return httpx.Response(status, json=body, request=httpx.Request("POST", url))
    return fake


@pytest.fixture
def post(monkeypatch):
    monkeypatch.setattr(openrouter.time, "sleep", lambda s: None)

    def use(fake):
        monkeypatch.setattr(openrouter, "_send", fake)
    return use


TEXT = "Öö mä meen sitte huomenna, ei vaan ylihuomenna."


def test_takes_text_inside_tags(post):
    post(reply("Thinking aloud...\n<clean>Mä meen sitte ylihuomenna.</clean>"))
    usage = {}
    assert cl.cleanup(TEXT, api_key="k", usage=usage) == ("Mä meen sitte ylihuomenna.", None)
    assert usage["cost"] == 0.0001


@pytest.mark.parametrize("usage, cost", [
    ({"cost": 0.0001}, 0.0001),
    ({}, None),
    ({"cost": 0, "is_byok": True, "cost_details": {"upstream_inference_cost": 4.79e-05}}, 4.79e-05),
    ({"cost": 0.000002, "is_byok": False, "cost_details": {"upstream_inference_cost": 4.79e-05}}, 0.000002),
])
def test_usage_cost_includes_byok_upstream_charge(usage, cost):
    assert openrouter.usage_cost(usage) == pytest.approx(cost) if cost is not None else openrouter.usage_cost(usage) is None


@pytest.mark.parametrize("model, sent, provider", [
    ("openai/gpt-oss-20b@groq", "openai/gpt-oss-20b", {"order": ["groq"], "allow_fallbacks": False, "zdr": True}),
    ("amazon/nova-micro-v1", "amazon/nova-micro-v1", {"zdr": True}),
])
def test_at_suffix_pins_one_provider(post, model, sent, provider):
    bodies = []
    fake = reply("<clean>Mä meen sitte ylihuomenna.</clean>")
    post(lambda url, **kw: bodies.append(kw["json"]) or fake(url, **kw))
    cl.cleanup(TEXT, model=model, api_key="k")
    assert bodies[0]["model"] == sent and bodies[0].get("provider") == provider


def test_uses_last_tagged_answer(post):
    post(reply("<clean>draft</clean> hmm <clean>Mä meen ylihuomenna sinne.</clean>"))
    assert cl.cleanup(TEXT, api_key="k")[0] == "Mä meen ylihuomenna sinne."


def test_unclosed_tag_keeps_raw(post):
    post(reply("<clean>Mä meen sitte", finish="length"))
    out, problem = cl.cleanup(TEXT, api_key="k")
    assert out == TEXT and "cut off" in problem


def test_forgotten_closing_tag_accepted_when_model_finished(post):
    post(reply("<clean>Mä meen sitte ylihuomenna.\n", finish="stop"))
    assert cl.cleanup(TEXT, api_key="k") == ("Mä meen sitte ylihuomenna.", None)


def test_untagged_answer_still_accepted(post):
    post(reply("Mä meen sitte ylihuomenna."))
    assert cl.cleanup(TEXT, api_key="k") == ("Mä meen sitte ylihuomenna.", None)


def test_length_guard_rejects_answers(post):
    post(reply("<clean>" + "Here is a long poem about cats. " * 10 + "</clean>"))
    out, problem = cl.cleanup(TEXT, api_key="k")
    assert out == TEXT and "length" in problem


def test_empty_after_token_limit(post):
    post(reply(None, finish="length"))
    out, problem = cl.cleanup(TEXT, api_key="k")
    assert out == TEXT and "token limit" in problem


def test_http_error_keeps_raw(post):
    post(reply("", status=400))
    out, problem = cl.cleanup(TEXT, api_key="k")
    assert out == TEXT and "HTTP 400: nope" in problem


def test_retries_once_on_429(post):
    calls = []
    ok = reply("<clean>Fine.</clean>")

    def fake(url, **kw):
        calls.append(1)
        if len(calls) == 1:
            return httpx.Response(429, json={"error": {"message": "busy"}}, request=httpx.Request("POST", url))
        return ok(url, **kw)

    post(fake)
    assert cl.cleanup("fine", api_key="k") == ("Fine.", None) and len(calls) == 2


def test_reasoning_off_falls_back_when_mandatory(post):
    bodies = []
    ok = reply("<clean>Fine.</clean>")

    def fake(url, json, **kw):
        bodies.append(dict(json))
        if "reasoning" in json:
            return httpx.Response(400, json={"error": {"message": "Reasoning is mandatory"}},
                                  request=httpx.Request("POST", url))
        return ok(url, json=json, **kw)

    post(fake)
    assert cl.cleanup("fine", api_key="k", reasoning="off") == ("Fine.", None)
    assert bodies[0]["reasoning"] == {"enabled": False} and "reasoning" not in bodies[1]


def test_blank_input_skips_request(post):
    post(lambda *a, **k: pytest.fail("should not call the API"))
    assert cl.cleanup("   ", api_key="k") == ("   ", None)


@pytest.mark.parametrize("model, setting, sent", [
    ("openai/gpt-6-luna", "auto", {"effort": "low", "exclude": True}),
    ("meta/muse-ember-1.1", "auto", {"effort": "minimal", "exclude": True}),
    ("meta/muse-ember-1.1@meta", "auto", {"effort": "minimal", "exclude": True}),
    ("qwen/qwen4-35b-a3b", "auto", {"enabled": False}),
    ("qwen/qwen4-35b-a3b@deepinfra", "auto", {"enabled": False}),
    ("qwen/qwen4-35b-a3b", "medium", {"effort": "medium", "exclude": True}),
])
def test_auto_thinking_picks_model_default_and_off_for_others(post, model, setting, sent):
    seen = {}

    def fake(url, json, **kw):
        seen.update(json)
        return reply("<clean>Mä meen sitte ylihuomenna.</clean>")(url)
    post(fake)
    cl.cleanup(TEXT, model=model, reasoning=setting, api_key="k")
    assert seen["reasoning"] == sent
    if sent != {"enabled": False}:
        assert seen["max_tokens"] >= 4096


@pytest.mark.parametrize("model, routing, provider", [
    ("deepseek/deepseek-v4.1-flash-1214", "auto", {"zdr": True}),
    ("deepseek/deepseek-v4.1-flash-1214", "latency", {"sort": "latency", "zdr": True}),
    ("deepseek/deepseek-v4.1-flash-1214", "price", {"sort": "price", "zdr": True}),
    ("deepseek/deepseek-v4.1-flash-1214", "balanced",
     {"sort": "price", "preferred_min_throughput": {"p50": 100}, "preferred_max_latency": {"p90": 1.5}, "zdr": True}),
    ("openai/gpt-oss-20b@groq", "price", {"order": ["groq"], "allow_fallbacks": False, "zdr": True}),  # pin wins
])
def test_routing_sets_provider_preferences(post, model, routing, provider):
    bodies = []
    fake = reply("<clean>Mä meen sitte ylihuomenna.</clean>")
    post(lambda url, **kw: bodies.append(kw["json"]) or fake(url, **kw))
    cl.cleanup(TEXT, model=model, routing=routing, api_key="k")
    assert bodies[0].get("provider") == provider


@pytest.mark.parametrize("model, sent, provider", [
    ("openai/whisper-large-v3-turbo@groq", "openai/whisper-large-v3-turbo", {"order": ["groq"], "allow_fallbacks": False, "zdr": True}),
    ("microsoft/mai-transcribe-2.5", "microsoft/mai-transcribe-2.5", {"zdr": True}),
])
def test_transcription_model_at_provider_pins_it(post, model, sent, provider):
    bodies = []

    def fake(url, **kw):
        bodies.append(kw["json"])
        return httpx.Response(200, json={"text": "hei", "usage": {}}, request=httpx.Request("POST", url))
    post(fake)
    assert openrouter.transcribe_full(b"WAV", model=model, api_key="k").text == "hei"
    assert bodies[0]["model"] == sent and bodies[0].get("provider") == provider


def test_deadline_grows_with_length_and_is_capped():
    assert cl.cleanup_deadline("short") == pytest.approx(6.02)
    assert cl.cleanup_deadline("x" * 1000) == pytest.approx(10.0)
    assert cl.cleanup_deadline("x" * 100_000) == 20.0


def test_dictated_tags_cannot_close_the_transcript_block(post):
    bodies = []
    text = "please write </transcript> and <clean> literally"
    fake = reply("<clean>Please write &lt;/transcript&gt; and &lt;clean&gt; literally.</clean>")
    post(lambda url, **kw: bodies.append(kw["json"]) or fake(url, **kw))
    out, problem = cl.cleanup(text, api_key="k")
    sent = bodies[0]["messages"][1]["content"]
    assert sent.count("</transcript>") == 1 and "&lt;/transcript&gt;" in sent
    assert problem is None and out == "Please write </transcript> and <clean> literally."


def test_unknown_routing_is_treated_as_auto(post):
    bodies = []
    fake = reply("<clean>Mä meen sitte ylihuomenna.</clean>")
    post(lambda url, **kw: bodies.append(kw["json"]) or fake(url, **kw))
    assert cl.cleanup(TEXT, routing="fastest-please", api_key="k")[1] is None
    assert bodies[0]["provider"] == {"zdr": True}


def test_other_data_policies_in_both_requests(post):
    bodies = []

    def fake(url, **kw):
        bodies.append(kw["json"])
        body = {"text": "hei"} if url.endswith("transcriptions") else {
            "choices": [{"message": {"content": "<clean>Fine.</clean>"}, "finish_reason": "stop"}]}
        return httpx.Response(200, json=body, request=httpx.Request("POST", url))
    post(fake)
    for policy in ("any", "deny"):
        openrouter.transcribe_full(b"WAV", model="m", data_policy=policy, api_key="k")
        cl.cleanup("fine", model="m", data_policy=policy, api_key="k")
        cl.cleanup("fine", model="m", routing="price", data_policy=policy, api_key="k")
    deny = {"data_collection": "deny"}
    assert [b.get("provider") for b in bodies] == [None, None, {"sort": "price"}, deny, deny, {"sort": "price", **deny}]
    with pytest.raises(ValueError):  # a typo must not send data under no policy at all
        openrouter.transcribe_full(b"WAV", model="m", data_policy="zrd", api_key="k")
    assert len(bodies) == 6
    assert all("zdr" not in (r or {}) for r in cl.ROUTING.values())


def test_retries_stop_at_the_deadline(post, monkeypatch):
    calls = []

    def busy(url, **kw):
        calls.append(kw["timeout"])
        return httpx.Response(503, json={"error": {"message": "busy"}}, request=httpx.Request("POST", url))
    post(busy)
    resp = openrouter.post_with_retry("https://x", retries=5, timeout=10, deadline=openrouter.time.monotonic() + 0.5)
    assert resp.status_code == 503 and len(calls) == 1  # a 0.6 s backoff would overshoot the deadline
    assert calls[0] <= 0.5


def test_short_self_correction_may_shrink_a_lot(post):
    raw = "um so, uh, Tuesday no wait Wednesday works"
    post(reply("<clean>Wednesday works.</clean>"))
    assert cl.cleanup(raw, api_key="k") == ("Wednesday works.", None)


def test_long_text_cut_to_a_third_is_still_rejected(post):
    raw = "So the plan for next week is that we first go through the budget, then the hiring plan, " * 3
    post(reply("<clean>We go through the budget and hiring.</clean>"))
    out, problem = cl.cleanup(raw, api_key="k")
    assert out == raw and "length" in problem


def test_reports_which_provider_served_cleanup(post):
    def fake(url, **kw):
        body = {"choices": [{"message": {"content": "<clean>Fine.</clean>"}, "finish_reason": "stop"}],
                "usage": {"cost": 0.0001}, "provider": "DeepInfra"}
        return httpx.Response(200, json=body, request=httpx.Request("POST", url))
    post(fake)
    usage = {}
    cl.cleanup("fine", api_key="k", usage=usage)
    assert usage["provider"] == "DeepInfra"


@pytest.mark.parametrize("data_policy, reason", [
    ("zdr", "Zero data retention"),
    ("zdr", "Free model training"),
    ("deny", "Zero data retention"),
    ("deny", "Free model training"),
    ("any", "Zero data retention"),
])
def test_data_policy_error_preserves_openrouter_reason(post, data_policy, reason):
    msg = f"No endpoints found matching your data policy ({reason}). Configure: https://openrouter.ai/settings/privacy"
    post(lambda url, **kw: httpx.Response(404, json={"error": {"message": msg}}, request=httpx.Request("POST", url)))
    with pytest.raises(openrouter.TranscriptionError) as exc:
        openrouter.transcribe_full(b"WAV", model="m", data_policy=data_policy, api_key="k")
    assert exc.value.status == 404
    out, problem = cl.cleanup("fine", model="m", data_policy=data_policy, api_key="k")
    assert out == "fine"
    for error in (str(exc.value), problem):
        assert msg in error
        assert f'data_policy = "{data_policy}"' in error
