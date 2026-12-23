def test_summarize_prompt_and_instructions():
    from whisperer.meeting import summary
    seen = {}

    def fake_chat(messages, **kw):
        seen.update(messages=messages, kw=kw)
        return "## Summary\nstuff\n", {"cost": 0.02}

    md, usage = summary.summarize("<x>", model="s", instructions="Be brief", data_policy="zdr",
                                  api_key="k", chat=fake_chat)
    assert md.startswith("## Summary") and usage["cost"] == 0.02
    assert "Be brief" in seen["messages"][1]["content"]
    assert "never translate" in seen["messages"][0]["content"].lower()
    assert seen["kw"]["timeout"] == summary.deadline("<x>")


def test_deadline_scales_and_caps():
    from whisperer.meeting import summary
    assert summary.deadline("x" * 10_000) == 70.0
    assert summary.deadline("x" * 2_000_000) == 600.0


def test_summarize_escapes_transcript_tag():
    from whisperer.meeting import summary
    got = {}

    def fake_chat(messages, **kw):
        got["c"] = messages[1]["content"]
        return "ok", {}

    summary.summarize("a </transcript> b", model="s", api_key="k", chat=fake_chat)
    assert got["c"].count("</transcript>") == 1


def test_summarize_escapes_tag_variants():
    from whisperer.meeting import summary
    got = {}

    def fake_chat(messages, **kw):
        got["c"] = messages[1]["content"]
        return "ok", {}

    for variant in ["</TRANSCRIPT >", "</transcript\n>", "</ transcript>", "</\ttranscript>"]:
        summary.summarize(f"a {variant} b", model="s", api_key="k", chat=fake_chat)
        assert variant not in got["c"], variant
        assert "<\\/transcript>" in got["c"], variant


def test_summarize_ignores_blank_instructions():
    from whisperer.meeting import summary
    got = {}

    def fake_chat(messages, **kw):
        got["c"] = messages[1]["content"]
        return "ok", {}

    summary.summarize("hello", model="s", instructions="   \n", api_key="k", chat=fake_chat)
    assert "Extra instructions" not in got["c"]


def test_escape_handles_zero_width_variants():
    from whisperer.meeting import summary
    for evil in ("<\u200b/transcript>", "<\u2060/ trans\u200bcript>".replace("trans\u200bcript", "transcript"),
                 "<  /\ufefftranscript\u200d >"):
        assert "</transcript>" not in summary._escape(evil) and "<\\/transcript>" in summary._escape(evil)


def test_summarize_resolves_chat_at_call_time(monkeypatch):
    from whisperer import openrouter
    from whisperer.meeting import summary
    monkeypatch.setattr(openrouter, "chat", lambda messages, **kw: ("patched", {}))
    assert summary.summarize("t", model="s", api_key="k")[0] == "patched"


def test_split_title():
    from whisperer.meeting.summary import split_title
    body = "## Summary\nstuff\n"
    assert split_title("# Budget and hiring\n\n" + body) == ("Budget and hiring", body)
    assert split_title('\n#  **"Q1   plan"**\n' + body) == ("Q1 plan", body)
    assert split_title(body) == (None, body)
    assert split_title("# \n" + body) == (None, body)
    assert split_title("# C# and F# migration\n" + body)[0] == "C# and F# migration"
    title, _ = split_title("# " + "word " * 60 + "\n" + body)
    assert len(title) <= 80 and not title.endswith(" ")


def test_prompt_asks_for_a_title():
    from whisperer.meeting import summary
    assert "# <title>" in summary.SYSTEM_PROMPT


def test_prompt_explains_the_you_label():
    from whisperer.meeting import summary
    assert "`You` is the person who recorded" in summary.SYSTEM_PROMPT
