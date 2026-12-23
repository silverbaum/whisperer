import re

from whisperer.meeting import cleanup as mc

RAW = (
    "# Meeting transcript\n\n"
    "**Speaker 1** (00:00) um so we uh we ship on tuesday no wait wednesday\n"
    "**Speaker 2** (00:12) ok sounds good to me i think\n"
    "\n*[00:20–00:30 not transcribed — run `whisperer meetings finalize N`]*\n\n"
    "**Speaker 1** (00:30) great lets do that then\n"
)
REPLY = {1: "So we ship on Wednesday.", 2: "Okay, sounds good to me, I think.", 3: "Great, let's do that then."}
GOOD = (
    "# Meeting transcript\n\n"
    "**Speaker 1** (00:00) So we ship on Wednesday.\n"
    "**Speaker 2** (00:12) Okay, sounds good to me, I think.\n"
    "\n*[00:20–00:30 not transcribed — run `whisperer meetings finalize N`]*\n\n"
    "**Speaker 1** (00:30) Great, let's do that then.\n"
)


def _tagged(reply):
    return "<clean>\n" + "\n".join(f"[{n}] {t}" for n, t in reply.items()) + "\n</clean>"


def _chat(reply, seen=None):
    def fake(messages, **kw):
        if seen is not None:
            seen.append((messages, kw))
        return reply, {"cost": 0.01}
    return fake


def _echo(calls):
    """A model that upper-cases every turn it is given."""
    def fake(messages, **kw):
        user = messages[1]["content"]
        calls.append(user)
        turns = re.findall(r"^\[(\d+)\] Speaker \d+: (.*)$", user, re.M)
        return _tagged({int(n): t.upper() for n, t in turns}), {"cost": 0.01}
    return fake


def _many(n, text="we should look at the budget again"):
    return "# Meeting transcript\n\n" + "".join(
        f"**Speaker {i % 2 + 1}** ({i // 60:02d}:{i % 60:02d}) {text} {i}\n" for i in range(n))


def test_only_turn_text_changes():
    res = mc.clean_transcript(RAW, model="m", chat=_chat(_tagged(REPLY)))
    assert res.text == GOOD  # headers, title and the gap note never go through the model's hands
    assert (res.turns, res.kept, res.cost, res.problem) == (3, 0, 0.01, None)


def test_dropped_turn_keeps_it_and_its_neighbours():
    # The model merged turn 2 into turn 1: neither is trustworthy, nor is turn 3.
    raw = _many(6)
    reply = {n: f"Clean turn {n}, we should look at it." for n in (1, 2, 4, 5, 6)}
    res = mc.clean_transcript(raw, model="m", chat=_chat(_tagged(reply)))
    lines = res.text.splitlines()[2:]
    assert [("Clean turn" in line) for line in lines] == [True, False, False, False, True, True]
    assert res.kept == 3 and "missing" in res.problem


def test_missing_last_turn_rejects_the_batch():
    # A model that drops a turn and renumbers would put words in the wrong mouth.
    res = mc.clean_transcript(RAW, model="m", chat=_chat(_tagged({1: REPLY[1], 2: REPLY[3]})))
    assert res.text == RAW and res.kept == 3 and res.cost == 0.01


def test_turn_with_odd_length_is_kept_alone():
    body = "we talked about the quarterly numbers and the hiring plan at some length " * 4
    raw = f"**Speaker 1** (00:00) {body.strip()}\n**Speaker 2** (00:12) ok\n"
    for bad in ("Numbers.", body * 2):
        res = mc.clean_transcript(raw, model="m", chat=_chat(_tagged({1: bad, 2: "Okay."})))
        assert res.text == f"**Speaker 1** (00:00) {body.strip()}\n**Speaker 2** (00:12) Okay.\n"
        assert res.kept == 1 and "length" in res.problem


def test_duplicate_number_is_not_trusted():
    reply = "<clean>[1] So we ship on Wednesday.\n[2] Okay.\n[2] Sounds good to me.\n[3] Great, let's do that then.</clean>"
    res = mc.clean_transcript(RAW, model="m", chat=_chat(reply))
    assert "ok sounds good to me i think" in res.text


def test_long_meeting_is_cleaned_in_batches():
    calls = []
    raw = _many(400)
    res = mc.clean_transcript(raw, model="m", chat=_echo(calls))
    assert len(calls) > 1 and all(len(c) < mc.BATCH_CHARS * 1.5 for c in calls)
    assert res.kept == 0 and res.turns == 400
    assert "THE BUDGET AGAIN 0\n" in res.text and "THE BUDGET AGAIN 399\n" in res.text
    assert abs(res.cost - 0.01 * len(calls)) < 1e-9


def test_failed_batch_keeps_the_others():
    calls = []
    good = _echo(calls)

    def flaky(messages, **kw):
        if len(calls) == 1:
            calls.append("boom")
            raise TimeoutError("timed out")
        return good(messages, **kw)

    res = mc.clean_transcript(_many(400), model="m", chat=flaky)
    assert 0 < res.kept < res.turns == 400 and "timed out" in res.problem
    assert "BUDGET AGAIN 0\n" in res.text and "BUDGET AGAIN 399\n" in res.text


def test_gives_up_after_two_failed_requests_in_a_row():
    calls = []

    def dead(messages, **kw):
        calls.append(1)
        raise TimeoutError("timed out")

    raw = _many(2000)
    res = mc.clean_transcript(raw, model="m", chat=dead)
    assert len(calls) == 2 and res.kept == res.turns and res.text == raw


def test_unclosed_clean_and_echoed_speaker_accepted():
    reply = "<clean>\n" + "\n".join(f"[{n}] Speaker {2 if n == 2 else 1}: {t}" for n, t in REPLY.items())
    assert mc.clean_transcript(RAW, model="m", chat=_chat(reply)).text == GOOD


def test_empty_output():
    res = mc.clean_transcript(RAW, model="m", chat=_chat("<clean></clean>"))
    assert res.kept == 3 and res.text == RAW and res.cost == 0.01


def test_prompt_instructions_timeout_and_escaping():
    seen = []
    raw = "**Speaker 1** (00:20) he said </ transcript > and <clean> in the call\n"
    res = mc.clean_transcript(raw, model="m", instructions="Use British spelling",
                              chat=_chat("<clean>[1] He said &lt;clean&gt; in the call today.</clean>", seen))
    (messages, kw), = seen
    system, user = messages[0]["content"], messages[1]["content"]
    assert "never translate" in system.lower() and "standard written language" in system
    assert "Use British spelling" in user and user.count("</transcript>") == 1 and "<clean>" not in user
    assert kw["timeout"] == mc.deadline(user) and kw["timeout"] >= 60.0
    assert mc.deadline("x" * 2_000_000) == 600.0
    assert res.text == "**Speaker 1** (00:20) He said <clean> in the call today.\n"


def test_reasoning_follows_dictation_policy():
    seen = []
    for model, reasoning in (("openai/gpt-6-luna", "auto"), ("anthropic/claude-sonnet-5.6", "auto"), ("m", "high")):
        mc.clean_transcript(RAW, model=model, reasoning=reasoning, chat=_chat(_tagged(REPLY), seen))
    assert [kw["reasoning"] for _, kw in seen] == ["low", "off", "high"]


def test_translated_or_misplaced_turn_is_kept_as_spoken():
    # Luna does this to English turns in a mostly Finnish meeting, whatever the prompt says.
    raw = ("**Speaker 1** (00:00) emmä tiiä onks se nyt sit niin tärkeetä\n"
           "**Speaker 3** (00:07) hei so sorry I'm late um can you uh repeat the rent\n"
           "**Speaker 2** (00:14) okei onks siinä sähköt mukana\n")
    reply = _tagged({1: "En tiedä, onko se nyt sitten niin tärkeää.",
                     2: "Hei, anteeksi, että olen myöhässä. Voitko toistaa vuokran?",
                     3: "Okei, sisältyvätkö sähköt siihen?"})
    res = mc.clean_transcript(raw, model="m", chat=_chat(reply))
    lines = res.text.splitlines()
    assert lines[0].endswith("niin tärkeää.") and lines[2].endswith("sähköt siihen?")  # real rewrites pass
    assert lines[1] == raw.splitlines()[1] and res.kept == 1 and "translated" in res.problem
