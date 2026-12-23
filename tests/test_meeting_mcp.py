import datetime
import io
import json
import sys

from whisperer.meeting import mcp, store


def _run(*messages):
    inp = io.StringIO("".join((m if isinstance(m, str) else json.dumps(m)) + "\n" for m in messages))
    out = io.StringIO()
    mcp.serve(inp, out, io.StringIO())
    return [json.loads(line) for line in out.getvalue().splitlines()]


def _meeting():
    m = store.create(datetime.datetime(2026, 12, 22, 9, 0), title="Sync", model="m", summary_model="s")
    m.ended = "2026-12-22T09:10:00"
    m.summary_status = "ok"
    store.save_meta(m)
    m.summary_path().write_text("## Summary\nParking discussed.\n\n## Action items\n- Book it\n")
    m.transcript_path().write_text("**Speaker 1** (00:07) Parkkipaikka.\n")
    return m


def _call(i, name, args):
    return {"jsonrpc": "2.0", "id": i, "method": "tools/call", "params": {"name": name, "arguments": args}}


def test_initialize_ping_list_and_notification():
    replies = _run(
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "ping"},
        {"jsonrpc": "2.0", "id": 3, "method": "tools/list"},
    )
    assert len(replies) == 3  # notification got no reply
    init = replies[0]["result"]
    assert init["protocolVersion"] == "2025-03-26"
    assert init["serverInfo"]["name"] == "whisperer" and init["serverInfo"]["version"]
    assert init["capabilities"] == {"tools": {}}
    assert replies[1]["result"] == {}
    names = [t["name"] for t in replies[2]["result"]["tools"]]
    assert names == ["list_meetings", "search_transcripts", "get_transcript", "get_meeting_notes"]


def test_initialize_unknown_protocol_gets_default():
    r = _run({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "1999-01-01"}})
    assert r[0]["result"]["protocolVersion"] == "2025-06-18"


def test_tools_call_round_trip_and_errors():
    m = _meeting()
    replies = _run(
        _call(1, "list_meetings", {}),
        _call(2, "get_meeting_notes", {"id": m.id}),
        _call(3, "get_transcript", {"id": m.id, "speaker": "Speaker 1"}),
        _call(4, "search_transcripts", {"query": "parkkipaikka"}),
        _call(5, "get_meeting_notes", {"id": "missing"}),
        _call(6, "get_transcript", {"id": m.id, "start_s": "soon"}),
        _call(7, "nope", {}),
    )
    listed = json.loads(replies[0]["result"]["content"][0]["text"])["meetings"]
    assert listed[0]["id"] == m.id and replies[0]["result"]["isError"] is False
    notes = json.loads(replies[1]["result"]["content"][0]["text"])
    assert notes["action_items"] == ["Book it"]
    turns = json.loads(replies[2]["result"]["content"][0]["text"])["turns"]
    assert turns[0]["offset"] == "00:07"
    assert json.loads(replies[3]["result"]["content"][0]["text"])[0]["id"] == m.id
    assert replies[4]["result"]["isError"] is True and "no meeting" in replies[4]["result"]["content"][0]["text"]
    assert replies[5]["error"]["code"] == -32602
    assert replies[6]["error"]["code"] == -32602


def test_wrong_typed_arguments_are_invalid_params():
    m = _meeting()
    bad = [
        ("get_transcript", {"id": m.id, "start_s": True}),
        ("get_transcript", {"id": m.id, "end_s": "9"}),
        ("get_transcript", {"id": 3}),
        ("get_transcript", {}),
        ("get_meeting_notes", {"id": None}),
        ("search_transcripts", {"query": 5}),
        ("search_transcripts", {"query": "x", "limit": True}),
        ("search_transcripts", {"query": "x", "limit": 1.5}),
        ("list_meetings", {"limit": "1"}),
        ("list_meetings", {"bogus": "x"}),
    ]
    replies = _run(*[_call(i, n, a) for i, (n, a) in enumerate(bad)])
    assert [r["error"]["code"] for r in replies] == [-32602] * len(bad)


def test_numbers_accepted_for_offsets():
    m = _meeting()
    r = _run(_call(1, "get_transcript", {"id": m.id, "start_s": 0, "end_s": 60.5}))
    assert r[0]["result"]["isError"] is False


def test_malformed_and_unknown_method():
    replies = _run("not json", {"jsonrpc": "2.0", "id": 1, "method": "bogus"})
    assert replies[0]["error"]["code"] == -32700 and replies[0]["id"] is None
    assert replies[1]["error"]["code"] == -32601


def test_non_object_request_and_blank_lines():
    replies = _run("", "[1]", {"jsonrpc": "2.0", "id": 1, "method": "ping"})
    assert replies[0]["error"]["code"] == -32600
    assert replies[1]["result"] == {}


def test_mcp_imports_no_capture():
    import subprocess
    code = ("import sys, whisperer.meeting.mcp; "
            "bad = [m for m in ('whisperer.meeting.capture', 'whisperer.meeting.cli') if m in sys.modules]; "
            "assert not bad, bad")
    subprocess.run([sys.executable, "-c", code], check=True)


def test_cli_registers_mcp():
    from whisperer import cli
    assert "mcp" in cli.COMMANDS


def test_null_optional_arguments_are_absent():
    m = _meeting()
    replies = _run(
        _call(1, "search_transcripts", {"query": "parkkipaikka", "limit": None, "date_from": None}),
        _call(2, "get_transcript", {"id": m.id, "start_s": None, "end_s": None, "speaker": None}),
        _call(3, "list_meetings", {"date_from": None, "date_to": None, "limit": None}),
        _call(4, "search_transcripts", {"query": "x", "limit": "3"}),
    )
    assert [r["result"]["isError"] for r in replies[:3]] == [False] * 3
    assert json.loads(replies[0]["result"]["content"][0]["text"])[0]["id"] == m.id
    assert replies[3]["error"]["message"] == "argument limit must be an integer"


def test_deeply_nested_input_survives():
    replies = _run("[" * 100000 + "]" * 100000, {"jsonrpc": "2.0", "id": 1, "method": "ping"})
    assert replies[0]["error"]["code"] == -32700
    assert replies[1]["result"] == {}


def test_list_meetings_limit_and_has_more():
    a = _meeting()
    b = store.create(datetime.datetime(2026, 12, 22, 10, 0), title="Later", model="m", summary_model="s")
    replies = _run(_call(1, "list_meetings", {"limit": 1}), _call(2, "list_meetings", {}),
                   _call(3, "list_meetings", {"words": "x"}))
    one = json.loads(replies[0]["result"]["content"][0]["text"])
    assert [r["id"] for r in one["meetings"]] == [b.id] and one["has_more"] is True
    both = json.loads(replies[1]["result"]["content"][0]["text"])
    assert [r["id"] for r in both["meetings"]] == [b.id, a.id] and both["has_more"] is False
    assert replies[2]["error"]["code"] == -32602


def test_clients_are_told_who_you_is():
    assert '"You"' in mcp.INSTRUCTIONS


def test_odd_unicode_does_not_end_the_server():
    class Pipe(io.TextIOWrapper):
        pass

    raw = io.BytesIO()
    out = Pipe(raw, encoding="utf-8")
    mcp.serve(io.StringIO('{"jsonrpc":"2.0","id":1,"method":"\\ud800"}\n{"jsonrpc":"2.0","id":2,"method":"ping"}\n'), out)
    assert [json.loads(line)["id"] for line in raw.getvalue().splitlines()] == [1, 2]
