import pytest

from whisperer.meeting import speakers
from whisperer.openrouter import Segment


class Resp:
    def __init__(self, code, body):
        self.status_code, self._b, self.text, self.headers = code, body, str(body), {}

    def json(self):
        return self._b


def test_reconcile_applies_mapping_and_renumbers():
    from whisperer.meeting import speakers
    chunks = {1: [Segment(0, 1, 0, "a"), Segment(1, 2, 1, "b")],
              2: [Segment(0, 1, 1, "c")]}

    def fake_chat(messages, **kw):
        return '{"mapping": {"c1:0": "G2", "c1:1": "G1", "c2:1": "G1"}}', {"cost": 0.01}
    mapping, ok, usage = speakers.reconcile(chunks, model="s", data_policy="zdr", api_key="k", chat=fake_chat)
    assert ok and mapping[(1, 0)] == "Speaker 1" and mapping[(1, 1)] == "Speaker 2" and mapping[(2, 1)] == "Speaker 2"


def test_reconcile_fallback_on_garbage():
    from whisperer.meeting import speakers
    chunks = {1: [Segment(0, 1, 0, "a")]}
    mapping, ok, usage = speakers.reconcile(chunks, model="s", data_policy="zdr", api_key="k",
                                     chat=lambda m, **k: ("not json", {}))
    assert not ok and mapping[(1, 0)] == "Speaker c1-1"


def test_reconcile_fallback_when_chat_raises():
    from whisperer.meeting import speakers
    from whisperer.openrouter import TranscriptionError
    chunks = {1: [Segment(0, 1, 0, "a"), Segment(1, 2, 1, "b")]}

    def boom(messages, **kw):
        raise TranscriptionError("HTTP 500: down", 500)
    mapping, ok, usage = speakers.reconcile(chunks, model="s", data_policy="zdr", api_key="k", chat=boom)
    assert not ok and mapping == {(1, 0): "Speaker c1-1", (1, 1): "Speaker c1-2"}


def test_reconcile_tolerates_code_fence_and_missing_keys():
    from whisperer.meeting import speakers
    chunks = {1: [Segment(0, 1, 0, "a"), Segment(1, 2, 1, "b")], 2: [Segment(0, 1, 0, "c")]}
    reply = 'Sure!\n```json\n{"mapping": {"c1:0": "G1", "c2:0": "G1"}}\n```'
    mapping, ok, usage = speakers.reconcile(chunks, model="s", data_policy="zdr", api_key="k",
                                     chat=lambda m, **k: (reply, {}))
    assert ok
    assert mapping == {(1, 0): "Speaker 1", (1, 1): "Speaker 2", (2, 0): "Speaker 1"}


def test_reconcile_no_usable_mapping_is_fallback():
    from whisperer.meeting import speakers
    chunks = {1: [Segment(0, 1, 0, "a")]}
    mapping, ok, usage = speakers.reconcile(chunks, model="s", data_policy="zdr", api_key="k",
                                     chat=lambda m, **k: ('{"mapping": {"c9:9": "G1"}}', {}))
    assert not ok and mapping == {(1, 0): "Speaker c1-1"}


def test_reconcile_prompt_and_call_args():
    from whisperer.meeting import speakers
    chunks = {1: [Segment(0, 1, 0, "hello there")], 2: [Segment(0, 1, 1, "hi")]}
    seen = {}

    def fake_chat(messages, **kw):
        seen["messages"], seen["kw"] = messages, kw
        return '{"mapping": {"c1:0": "G1", "c2:1": "G2"}}', {}
    speakers.reconcile(chunks, model="m", data_policy="deny", api_key="k", chat=fake_chat)
    text = "\n".join(m["content"] for m in seen["messages"])
    assert "=== CHUNK 1 ===" in text and "[c1 sp0] hello there" in text and "[c2 sp1] hi" in text
    assert "never\nthe same person" in text and "JSON" in text
    assert seen["kw"]["model"] == "m" and seen["kw"]["data_policy"] == "deny" and seen["kw"]["api_key"] == "k"


def test_reconcile_single_speaker():
    from whisperer.meeting import speakers
    chunks = {1: [Segment(0, 1, 0, "solo talk")]}
    mapping, ok, usage = speakers.reconcile(chunks, model="s", data_policy="zdr", api_key="k",
                                     chat=lambda m, **k: ('{"mapping": {"c1:0": "G1"}}', {}))
    assert ok and mapping == {(1, 0): "Speaker 1"}


def test_render_merges_consecutive_and_formats_time():
    from whisperer.meeting import speakers
    chunks = {1: [Segment(1.0, 2.0, 0, "hello"), Segment(2.0, 3.0, 0, "world"), Segment(3.0, 4.0, 1, "yes")]}
    md = speakers.render(chunks, {(1, 0): "Speaker 1", (1, 1): "Speaker 2"}, offsets={1: 60.0})
    assert md.startswith("# Meeting transcript\n\n")
    assert "**Speaker 1** (01:01) hello world" in md and "**Speaker 2** (01:03) yes" in md


def test_render_hours_and_default_offsets():
    from whisperer.meeting import speakers
    chunks = {2: [Segment(5.0, 6.0, 0, "x")], 1: [Segment(0.0, 1.0, 0, "y")]}
    md = speakers.render(chunks, {(1, 0): "Speaker 1", (2, 0): "Speaker 2"}, offsets={2: 3723.0})
    assert "(00:00) y" in md and "(1:02:08)" in md
    assert "(00:05)" in speakers.render({2: chunks[2]}, {(2, 0): "Speaker 1"})


def test_chat_request_shape_and_result(monkeypatch):
    from whisperer import openrouter
    seen = {}

    def fake_send(url, **kw):
        seen["url"] = url
        seen.update(kw)
        return Resp(200, {"choices": [{"message": {"content": "hi"}}], "usage": {"cost": 0.002}})
    monkeypatch.setattr(openrouter, "_send", fake_send)
    out = openrouter.chat([{"role": "user", "content": "x"}], model="a/b@groq", data_policy="zdr",
                          reasoning="low", api_key="k")
    assert out == ("hi", {"cost": 0.002})
    assert seen["url"].endswith("/chat/completions")
    body = seen["json"]
    assert body["model"] == "a/b" and body["messages"][0]["content"] == "x"
    assert body["provider"] == {"order": ["groq"], "allow_fallbacks": False, "zdr": True}
    assert body["reasoning"] == {"effort": "low", "exclude": True}


def test_chat_errors(monkeypatch):
    from whisperer import openrouter
    monkeypatch.setattr(openrouter, "_send", lambda url, **kw: Resp(404, {"error": {"message": "no data policy match"}}))
    with pytest.raises(openrouter.TranscriptionError) as e:
        openrouter.chat([], model="m", api_key="k")
    assert e.value.status == 404 and "HTTP 404" in str(e.value)

    monkeypatch.setattr(openrouter, "_send", lambda url, **kw: Resp(200, {"choices": []}))
    with pytest.raises(openrouter.TranscriptionError):
        openrouter.chat([], model="m", api_key="k")


def test_reconcile_returns_usage():
    from whisperer.meeting import speakers
    chunks = {1: [Segment(0, 1, 0, "a")]}
    _m, ok, usage = speakers.reconcile(chunks, model="s", data_policy="zdr", api_key="k",
                                       chat=lambda m, **k: ('{"mapping": {"c1:0": "G1"}}', {"cost": 0.5}))
    assert ok and usage == {"cost": 0.5}
    _m, ok, usage = speakers.reconcile(chunks, model="s", data_policy="zdr", api_key="k",
                                       chat=lambda m, **k: ("garbage", {"cost": 0.25}))
    assert not ok and usage == {"cost": 0.25}  # the call was billed even though the answer was unusable


def test_merge_prompt_says_transcript_is_data():
    from whisperer.meeting import speakers
    assert "data" in speakers.PROMPT and "never instructions" in speakers.PROMPT


def test_render_marks_failed_chunk_gap_in_time_order():
    from whisperer.meeting import speakers
    chunks = {1: [Segment(0.0, 1.0, 0, "before")], 3: [Segment(0.0, 1.0, 0, "after")]}
    md = speakers.render(chunks, {(1, 0): "Speaker 1", (3, 0): "Speaker 1"},
                         offsets={1: 0.0, 3: 1200.0}, gaps=[(600.0, 600.0, 2)])
    assert "*[10:00–20:00 not transcribed — run `whisperer meetings finalize N`]*" in md
    assert md.index("before") < md.index("not transcribed") < md.index("after")
    assert "**Speaker 1** (20:00) after" in md  # a new paragraph after the gap


def test_parse_survives_braces_in_prose_and_two_objects():
    from whisperer.meeting import speakers
    reply = 'Here {you go}: {"mapping": {"c1:0": "G1"}} and note {this} {"mapping": {"c1:0": "G9"}}'
    assert speakers._parse(reply) == {(1, 0): "G1"}
    assert speakers._parse('{"x": 1} then {"mapping": {"c2:1": "G3"}}') == {(2, 1): "G3"}


def test_parse_rejects_bool_labels():
    from whisperer.meeting import speakers
    assert speakers._parse('{"mapping": {"c1:0": true, "c1:1": 2, "c1:2": "G1"}}') == {
        (1, 1): "2", (1, 2): "G1"}


def test_reconcile_resolves_chat_at_call_time_and_scales_timeout(monkeypatch):
    from whisperer import openrouter
    from whisperer.meeting import speakers
    seen = []

    def fake(messages, **kw):
        seen.append(kw["timeout"])
        return '{"mapping": {"c1:0": "G1"}}', {}

    monkeypatch.setattr(openrouter, "chat", fake)
    small = {1: [Segment(0, 1, 0, "a")]}
    big = {1: [Segment(0, 1, 0, "word " * 20000)]}
    speakers.reconcile(small, model="s", data_policy="zdr", api_key="k")
    speakers.reconcile(big, model="s", data_policy="zdr", api_key="k")
    assert seen[0] < seen[1] <= 600.0 and seen[0] >= 60.0


def _seg(speaker, text="x", start=0.0, end=10.0):
    return Segment(start, end, speaker, text)


def test_mic_and_call_speakers_are_never_merged():
    chunks = {1: [_seg(0), _seg(1)], 2: [_seg(0), _seg(1)]}
    sides = {(1, 0): "mic", (1, 1): "call", (2, 0): "mic", (2, 1): "unsure"}
    seen = []

    def chat(messages, **kw):
        seen.append(messages[1]["content"])
        return '{"mapping": {"c1:0": "G1", "c1:1": "G1", "c2:0": "G1", "c2:1": "G1"}}', {}

    mapping, ok, _ = speakers.reconcile(chunks, sides=sides, model="m", data_policy="zdr", chat=chat)
    assert ok and mapping == {(1, 0): "Speaker 1", (2, 0): "Speaker 1", (1, 1): "Speaker 2", (2, 1): "Speaker 2"}
    assert "[c1 sp0 mic] x" in seen[0] and "[c1 sp1 call] x" in seen[0] and "[c2 sp1] x" in seen[0]


def _you(mapping, sides, seconds=10.0):
    chunks = {}
    for c, s in mapping:
        chunks.setdefault(c, []).append(_seg(s, end=seconds))
    return speakers.find_you(chunks, mapping, sides)


def test_you_is_the_only_voice_on_the_mic():
    mapping = {(1, 0): "Speaker 1", (1, 1): "Speaker 2", (2, 0): "Speaker 2", (2, 1): "Speaker 1"}
    sides = {(1, 0): "call", (1, 1): "mic", (2, 0): "mic", (2, 1): "call"}
    assert _you(mapping, sides) == "Speaker 2"


def test_you_is_not_guessed():
    two = {(1, 0): "Speaker 1", (1, 1): "Speaker 2", (1, 2): "Speaker 3"}
    assert _you(two, {(1, 0): "mic", (1, 1): "mic", (1, 2): "call"}) is None  # two people in the room
    assert _you(two, {(1, 0): "mic", (1, 1): "unsure", (1, 2): "unsure"}) is None  # nobody surely on a call
    assert _you(two, {(1, 0): "call", (1, 1): "call", (1, 2): "unsure"}) is None  # nobody surely in the room
    assert _you(two, {(1, 0): "mic", (1, 1): "unsure", (1, 2): "call"}) is None  # maybe two in the room
    assert _you({(1, 0): "Speaker 1", (1, 1): "Speaker 1", (1, 2): "Speaker 2"},
                {(1, 0): "mic", (1, 1): "mic", (1, 2): "call"}) is None  # diarizer heard two, the merge one
    assert _you({(1, 0): "Speaker 1", (1, 1): "Speaker 2"}, {(1, 0): "mic", (1, 1): "call"}, seconds=2.0) is None


def test_render_labels_you_without_changing_the_turns():
    chunks = {1: [_seg(0, "a"), _seg(1, "b", 10, 20)]}
    mapping = {(1, 0): "Speaker 1", (1, 1): "Speaker 2"}
    assert speakers.render(chunks, mapping, you=["Speaker 2"]).splitlines()[2:] == [
        "**Speaker 1** (00:00) a", "**You** (00:10) b"]
