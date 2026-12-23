class Resp:
    def __init__(self, code, body):
        self.status_code, self._b, self.text, self.headers = code, body, str(body), {}

    def json(self):
        return self._b


def test_transcribe_diarized_request_shape(monkeypatch):
    from whisperer import openrouter
    seen = {}

    def fake_send(url, **kw):
        seen.update(kw)
        return Resp(200, {"segments": [{"start": 0, "end": 1.2, "speaker": 1, "text": " hi "},
                                       {"start": 1.2, "end": 2, "speaker": 2, "text": "  "}],
                          "usage": {"cost": 0.001}})

    monkeypatch.setattr(openrouter, "_send", fake_send)
    res = openrouter.transcribe_diarized(b"fLaC", model="microsoft/mai-transcribe-2.5",
                                         keyterms=["Acme"], data_policy="zdr", api_key="k")
    assert seen["data"]["diarize"] == "true" and seen["data"]["response_format"] == "verbose_json"
    assert seen["data"]["keyterms"] == ["Acme"]
    assert "zdr" in seen["data"]["provider"]
    assert seen["files"]["file"] == ("audio.flac", b"fLaC", "audio/flac")
    assert len(res.segments) == 1  # empty text skipped
    assert res.segments[0].speaker == 1 and res.segments[0].text == "hi"
    assert res.usage == {"cost": 0.001} and res.dropped_keyterms is False


def test_transcribe_diarized_retries_without_keyterms_on_400(monkeypatch):
    from whisperer import openrouter
    calls = []

    def fake_send(url, **kw):
        calls.append(kw)
        if "keyterms" in kw["data"]:
            return Resp(400, {"error": {"message": "bad keyterms"}})
        return Resp(200, {"segments": [], "usage": {}})

    monkeypatch.setattr(openrouter, "_send", fake_send)
    res = openrouter.transcribe_diarized(b"fLaC", model="m", keyterms=["Acme"], api_key="k")
    assert len(calls) == 2 and res.dropped_keyterms is True


def test_transcribe_diarized_error(monkeypatch):
    import pytest
    from whisperer import openrouter
    monkeypatch.setattr(openrouter, "_send", lambda url, **kw: Resp(402, {"error": {"message": "no credit"}}))
    with pytest.raises(openrouter.TranscriptionError) as e:
        openrouter.transcribe_diarized(b"fLaC", model="m", api_key="k")
    assert e.value.status == 402 and "no credit" in str(e.value)


def test_meeting_model_problem_zdr(monkeypatch):
    from whisperer import openrouter

    def fake_get(url, **kw):
        return Resp(200, {"data": [{"model_id": "m", "supports_diarization": False}]})

    monkeypatch.setattr(openrouter, "_get", fake_get)
    assert openrouter.meeting_model_problem("m", "zdr", api_key="k")
    assert openrouter.meeting_model_problem("m", "deny", api_key="k") is None
    assert openrouter.meeting_model_problem("m", "any", api_key="k") is None


def test_meeting_model_problem_ok_and_network_error(monkeypatch):
    import httpx
    from whisperer import openrouter
    monkeypatch.setattr(openrouter, "_get", lambda url, **kw: Resp(
        200, {"data": [{"model_id": "m", "supports_diarization": True}]}))
    assert openrouter.meeting_model_problem("m", "zdr", api_key="k") is None

    def boom(url, **kw):
        raise httpx.ConnectError("down")

    monkeypatch.setattr(openrouter, "_get", boom)
    assert openrouter.meeting_model_problem("m", "zdr", api_key="k") is None


def test_summary_model_warning(monkeypatch):
    import httpx
    from whisperer import openrouter
    monkeypatch.setattr(openrouter, "_get", lambda url, **kw: Resp(
        200, {"data": [{"model_id": "a/b"}]}))
    assert openrouter.summary_model_warning("a/b@prov", "zdr", api_key="k") is None
    msg = openrouter.summary_model_warning("c/d", "zdr", api_key="k")
    assert msg and msg.startswith("warning:") and "c/d" in msg
    assert openrouter.summary_model_warning("c/d", "deny", api_key="k") is None
    assert openrouter.summary_model_warning("c/d", "any", api_key="k") is None

    def boom(url, **kw):
        raise httpx.ConnectError("down")

    monkeypatch.setattr(openrouter, "_get", boom)
    assert openrouter.summary_model_warning("c/d", "zdr", api_key="k") is None


def test_transcribe_diarized_warns_once_without_speaker_labels(monkeypatch, capsys):
    from whisperer import openrouter
    monkeypatch.setattr(openrouter, "_warned_no_speaker", False)
    monkeypatch.setattr(openrouter, "_send", lambda url, **kw: Resp(
        200, {"segments": [{"start": 0, "end": 1, "text": "hi"}], "usage": {}}))
    for _ in range(2):
        res = openrouter.transcribe_diarized(b"fLaC", model="m", api_key="k")
        assert res.segments[0].speaker == 0 and res.segments[0].text == "hi"
    err = capsys.readouterr().err
    assert err.count("did not diarize") == 1


def test_pinned_provider_must_diarize(monkeypatch):
    from whisperer import openrouter
    rows = [{"model_id": "m", "provider_name": "Alpha", "tag": "alpha", "supports_diarization": False},
            {"model_id": "m", "provider_name": "Beta", "tag": "beta/us", "supports_diarization": True}]
    monkeypatch.setattr(openrouter, "_get", lambda url, **kw: Resp(200, {"data": rows}))
    assert "supports diarization" in openrouter.meeting_model_problem("m@ALPHA", "zdr", api_key="k")
    assert openrouter.meeting_model_problem("m@beta", "zdr", api_key="k") is None
    assert openrouter.meeting_model_problem("m@Beta", "zdr", api_key="k") is None
    assert openrouter.meeting_model_problem("m@gamma", "zdr", api_key="k")
    assert openrouter.meeting_model_problem("m", "zdr", api_key="k") is None


def test_malformed_segment_raises_transcription_error(monkeypatch):
    import pytest
    from whisperer import openrouter
    for seg in ({"start": "abc", "end": 1, "speaker": 0, "text": "hi"},
                {"start": 0, "end": 1, "speaker": "spk_a", "text": "hi"}, "not a dict"):
        monkeypatch.setattr(openrouter, "_send", lambda url, seg=seg, **kw: Resp(200, {"segments": [seg]}))
        with pytest.raises(openrouter.TranscriptionError, match="malformed segment"):
            openrouter.transcribe_diarized(b"fLaC", model="m", api_key="k")


def test_mime_follows_audio_format(monkeypatch):
    from whisperer import openrouter
    seen = {}
    monkeypatch.setattr(openrouter, "_send", lambda url, **kw: seen.update(kw) or Resp(200, {"segments": []}))
    for fmt, expect in (("flac", ("audio.flac", "audio/flac")), ("wav", ("audio.wav", "audio/wav")),
                        ("opus", ("audio.ogg", "audio/ogg")), ("vorbis", ("audio.ogg", "audio/ogg"))):
        openrouter.transcribe_diarized(b"x", model="m", audio_format=fmt, api_key="k")
        name, _, mime = seen["files"]["file"]
        assert (name, mime) == expect


def test_diarized_request_carries_the_language(monkeypatch):
    from whisperer import openrouter
    seen = {}
    monkeypatch.setattr(openrouter, "_send", lambda url, **kw: seen.update(kw) or Resp(200, {"segments": []}))
    openrouter.transcribe_diarized(b"x", model="m", language="fi", api_key="k")
    assert seen["data"]["language"] == "fi"
    openrouter.transcribe_diarized(b"x", model="m", api_key="k")
    assert "language" not in seen["data"]


def _chat_replies(monkeypatch, *replies):
    from whisperer import openrouter
    sent, left = [], list(replies)

    def send(url, **kw):
        sent.append(__import__("copy").deepcopy(kw["json"]))
        return left.pop(0)

    monkeypatch.setattr(openrouter, "_send", send)
    return sent


OK = {"choices": [{"message": {"content": "hi"}}]}


def test_chat_routing_yields_to_a_pinned_provider(monkeypatch):
    from whisperer import openrouter
    sent = _chat_replies(monkeypatch, Resp(200, OK), Resp(200, OK))
    openrouter.chat([], model="m", preferences={"sort": "price"}, data_policy="deny", api_key="k")
    openrouter.chat([], model="m@groq", preferences={"sort": "price"}, data_policy="any", api_key="k")
    assert sent[0]["provider"] == {"sort": "price", "data_collection": "deny"}
    assert sent[1]["provider"] == {"order": ["groq"], "allow_fallbacks": False}


def test_chat_thinking_off_falls_back_when_the_model_must_think(monkeypatch):
    from whisperer import openrouter
    sent = _chat_replies(monkeypatch, Resp(400, {"error": {"message": "Reasoning is mandatory"}}), Resp(200, OK))
    assert openrouter.chat([], model="m", reasoning="off", api_key="k")[0] == "hi"
    assert sent[0]["reasoning"] == {"enabled": False} and "reasoning" not in sent[1]


def test_key_terms_are_separate_form_fields(monkeypatch):
    # As one JSON string the API takes them for a single term and refuses over 100 characters.
    import httpx
    from whisperer import openrouter
    bodies = []

    def handler(request):
        bodies.append(request.read())
        return httpx.Response(200, json={"segments": []})

    monkeypatch.setattr(openrouter, "_send", httpx.Client(transport=httpx.MockTransport(handler)).post)
    openrouter.transcribe_diarized(b"x", model="m", keyterms=["Acme", "Örebro"], api_key="k")
    assert bodies[0].count(b'name="keyterms"') == 2 and "Örebro".encode() in bodies[0]
