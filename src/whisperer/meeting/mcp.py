"""Read-only MCP server over the local meetings folder (newline-delimited JSON-RPC on stdio)."""
from __future__ import annotations

import json
import sys
from typing import IO

from .. import __version__
from . import query

PROTOCOLS = ("2025-06-18", "2025-03-26", "2024-11-05")
DEFAULT_PROTOCOL = "2025-06-18"

INSTRUCTIONS = (
    "Read-only access to meetings recorded locally by whisperer (transcripts, summaries, action items). "
    "List meetings newest first (limit/date_from); use search_transcripts to find content; when "
    "get_meeting_notes returns a null summary, fall back to get_transcript (if transcript_available). "
    "In transcripts and notes the speaker \"You\" is the user, who recorded the meeting. "
    "Ids are stable strings; a numeric string is an id, not a position in the list."
)

_DATE = "YYYY-MM-DD"
TOOLS: list[dict] = [
    {
        "name": "list_meetings",
        "description": "List recorded meetings, newest first, filtered by start day. Returns "
                       "{meetings, has_more}. To find meetings by content, use search_transcripts.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "date_from": {"type": "string", "description": f"First day to include ({_DATE})."},
                "date_to": {"type": "string", "description": f"Last day to include ({_DATE})."},
                "limit": {"type": "integer", "description": "Maximum meetings (0 = all).", "default": 20},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "search_transcripts",
        "description": "Ranked, fuzzy search across meeting titles, transcripts and summaries. Returns matching "
                       "meetings with snippets and mm:ss offsets.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Words to look for."},
                "limit": {"type": "integer", "description": "Maximum results.", "default": 10},
                "date_from": {"type": "string", "description": f"First day to include ({_DATE})."},
                "date_to": {"type": "string", "description": f"Last day to include ({_DATE})."},
            },
            "required": ["query"],
            "additionalProperties": False,
        },
    },
    {
        "name": "get_transcript",
        "description": "Transcript turns of one meeting with mm:ss offsets, optionally limited to a time "
                       "range in seconds or one speaker. Long output is truncated with next_start_s.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "Meeting id from list_meetings."},
                "start_s": {"type": "number", "description": "Start offset in seconds; the turn being spoken then is included."},
                "end_s": {"type": "number", "description": "End offset in seconds."},
                "speaker": {"type": "string", "description": 'Only this speaker, e.g. "Speaker 1", or "You" for the user.'},
            },
            "required": ["id"],
            "additionalProperties": False,
        },
    },
    {
        "name": "get_meeting_notes",
        "description": "The stored title, summary and action items of one meeting. summary is null when "
                       "there is no usable summary; transcript_available says whether get_transcript has "
                       "text to read instead.",
        "inputSchema": {
            "type": "object",
            "properties": {"id": {"type": "string", "description": "Meeting id from list_meetings."}},
            "required": ["id"],
            "additionalProperties": False,
        },
    },
]


class _BadParams(Exception):
    pass


def _is_num(v: object) -> bool:
    return isinstance(v, (int, float)) and not isinstance(v, bool)


def _check_args(name: str, args: object) -> dict:
    tool = next((t for t in TOOLS if t["name"] == name), None)
    if tool is None:
        raise _BadParams(f"unknown tool: {name}")
    if args is None:
        args = {}
    if not isinstance(args, dict):
        raise _BadParams("arguments must be an object")
    schema = tool["inputSchema"]
    props = schema["properties"]
    required = schema.get("required", [])
    # Clients send null for unset optional fields; treat it as absent.
    args = {k: v for k, v in args.items() if v is not None or k in required}
    for key in args:
        if key not in props:
            raise _BadParams(f"unknown argument: {key}")
    for key in required:
        if key not in args:
            raise _BadParams(f"missing argument: {key}")
    for key, value in args.items():
        kind = props[key]["type"]
        ok = (isinstance(value, str) if kind == "string"
              else isinstance(value, int) and not isinstance(value, bool) if kind == "integer"
              else _is_num(value))
        if not ok:
            article = "an" if kind[0] in "aeiou" else "a"
            raise _BadParams(f"argument {key} must be {article} {kind}")
    return dict(args)


def _call_tool(name: str, args: dict) -> object:
    if name == "list_meetings":
        limit = args.pop("limit", 20)
        rows = query.meetings(**args, limit=limit + 1 if limit > 0 else 0)
        has_more = limit > 0 and len(rows) > limit
        return {"meetings": rows[:limit] if limit > 0 else rows, "has_more": has_more}
    if name == "search_transcripts":
        return query.search(args.pop("query"), **args)
    if name == "get_transcript":
        return query.transcript(args.pop("id"), **args)
    return query.notes(args["id"])


def _error(id_: object, code: int, message: str) -> dict:
    return {"jsonrpc": "2.0", "id": id_, "error": {"code": code, "message": message}}


def _text_result(text: str, is_error: bool) -> dict:
    return {"content": [{"type": "text", "text": text}], "isError": is_error}


def _handle(msg: object) -> dict | None:
    if not isinstance(msg, dict) or not isinstance(msg.get("method"), str):
        return _error(msg.get("id") if isinstance(msg, dict) else None, -32600, "invalid request")
    method = msg["method"]
    params = msg.get("params")
    if not isinstance(params, dict):
        params = {}
    if "id" not in msg:
        return None  # notification
    id_ = msg["id"]
    if method == "initialize":
        asked = params.get("protocolVersion")
        return {"jsonrpc": "2.0", "id": id_, "result": {
            "protocolVersion": asked if asked in PROTOCOLS else DEFAULT_PROTOCOL,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "whisperer", "version": __version__},
            "instructions": INSTRUCTIONS,
        }}
    if method == "ping":
        return {"jsonrpc": "2.0", "id": id_, "result": {}}
    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": id_, "result": {"tools": TOOLS}}
    if method == "tools/call":
        name = params.get("name")
        if not isinstance(name, str):
            return _error(id_, -32602, "tool name must be a string")
        try:
            args = _check_args(name, params.get("arguments"))
        except _BadParams as e:
            return _error(id_, -32602, str(e))
        try:
            data = _call_tool(name, args)
        except query.QueryError as e:
            return {"jsonrpc": "2.0", "id": id_, "result": _text_result(str(e), True)}
        except Exception as e:  # never kill the server on a bad meeting folder
            return {"jsonrpc": "2.0", "id": id_,
                    "result": _text_result(f"{type(e).__name__}: {e}", True)}
        return {"jsonrpc": "2.0", "id": id_,
                "result": _text_result(json.dumps(data, ensure_ascii=False), False)}
    return _error(id_, -32601, f"method not found: {method}")


def serve(stdin: IO[str], stdout: IO[str], stderr: IO[str] | None = None) -> None:
    for line in stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except (ValueError, RecursionError):
            reply: dict | None = _error(None, -32700, "parse error")
        else:
            reply = _handle(msg)
        if reply is None:
            continue
        try:
            stdout.write(json.dumps(reply) + "\n")  # ASCII: a lone surrogate can't be encoded
            stdout.flush()
        except BrokenPipeError:
            return
