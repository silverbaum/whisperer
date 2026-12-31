//! `whisperer mcp`: a read-only MCP server (newline-delimited JSON-RPC on stdio) over `query`.
//!
//! Must never use `capture` or `meeting::cli`, and writes only JSON-RPC to its output.

use std::io::{self, BufRead, Write};
use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use super::query::{self, Hit, MeetingRow, Notes, QueryError, SearchOptions, TranscriptPage};
use crate::VERSION;
use crate::config::Paths;

const PROTOCOLS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL: &str = "2025-06-18";

const INSTRUCTIONS: &str = "\
Read-only access to meetings recorded locally by whisperer (transcripts, summaries, action items). \
List meetings newest first (limit/date_from); use search_transcripts to find content; when \
get_meeting_notes returns a null summary, fall back to get_transcript (if transcript_available). \
In transcripts and notes the speaker \"You\" is the user, who recorded the meeting. \
Ids are stable strings; a numeric string is an id, not a position in the list.";

static TOOLS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    vec![
        json!({
            "name": "list_meetings",
            "description": "List recorded meetings, newest first, filtered by start day. Returns \
                            {meetings, has_more}. To find meetings by content, use search_transcripts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "date_from": {"type": "string", "description": "First day to include (YYYY-MM-DD)."},
                    "date_to": {"type": "string", "description": "Last day to include (YYYY-MM-DD)."},
                    "limit": {"type": "integer", "description": "Maximum meetings (0 = all).", "default": 20},
                },
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "search_transcripts",
            "description": "Ranked, fuzzy search across meeting titles, transcripts and summaries. Returns matching \
                            meetings with snippets and mm:ss offsets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Words to look for."},
                    "limit": {"type": "integer", "description": "Maximum results.", "default": 10},
                    "date_from": {"type": "string", "description": "First day to include (YYYY-MM-DD)."},
                    "date_to": {"type": "string", "description": "Last day to include (YYYY-MM-DD)."},
                },
                "required": ["query"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "get_transcript",
            "description": "Transcript turns of one meeting with mm:ss offsets, optionally limited to a time \
                            range in seconds or one speaker. Long output is truncated with next_start_s.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Meeting id from list_meetings."},
                    "start_s": {"type": "number", "description": "Start offset in seconds; the turn being spoken then is included."},
                    "end_s": {"type": "number", "description": "End offset in seconds."},
                    "speaker": {"type": "string", "description": "Only this speaker, e.g. \"Speaker 1\", or \"You\" for the user."},
                },
                "required": ["id"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "get_meeting_notes",
            "description": "The stored title, summary and action items of one meeting. summary is null when \
                            there is no usable summary; transcript_available says whether get_transcript has \
                            text to read instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Meeting id from list_meetings."},
                },
                "required": ["id"],
                "additionalProperties": false,
            },
        }),
    ]
});

trait QueryBackend {
    fn meetings(
        &self,
        date_from: Option<&str>,
        date_to: Option<&str>,
        limit: i64,
    ) -> Result<Vec<MeetingRow>, QueryError>;
    fn search(&self, q: &str, opts: &SearchOptions) -> Result<Vec<Hit>, QueryError>;
    fn transcript(
        &self,
        id: &str,
        start_s: Option<f64>,
        end_s: Option<f64>,
        speaker: Option<&str>,
    ) -> Result<TranscriptPage, QueryError>;
    fn notes(&self, id: &str) -> Result<Notes, QueryError>;
}

struct StoreBackend<'a>(&'a Paths);

impl QueryBackend for StoreBackend<'_> {
    fn meetings(
        &self,
        date_from: Option<&str>,
        date_to: Option<&str>,
        limit: i64,
    ) -> Result<Vec<MeetingRow>, QueryError> {
        query::meetings(self.0, date_from, date_to, limit)
    }
    fn search(&self, q: &str, opts: &SearchOptions) -> Result<Vec<Hit>, QueryError> {
        query::search(self.0, q, opts)
    }
    fn transcript(
        &self,
        id: &str,
        start_s: Option<f64>,
        end_s: Option<f64>,
        speaker: Option<&str>,
    ) -> Result<TranscriptPage, QueryError> {
        query::transcript(self.0, id, start_s, end_s, speaker)
    }
    fn notes(&self, id: &str) -> Result<Notes, QueryError> {
        query::notes(self.0, id)
    }
}

/// JSON integers only (not floats like 5.0 and not booleans), matching Python's `isinstance(v, int)`.
fn as_json_int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_u64().map(|_| i64::MAX))
}

/// JSON numbers (integers or floats, never booleans).
fn as_json_num(v: &Value) -> Option<f64> {
    v.as_f64()
}

fn check_args(name: &str, raw_args: Option<&Value>) -> Result<Map<String, Value>, String> {
    let Some(tool) = TOOLS.iter().find(|t| t["name"].as_str() == Some(name)) else {
        return Err(format!("unknown tool: {name}"));
    };
    let raw_map = match raw_args {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err("arguments must be an object".into()),
    };
    let schema = &tool["inputSchema"];
    let props = schema["properties"].as_object().expect("tool schema has properties object");
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    // Clients send null for unset optional fields; treat it as absent.
    let mut args = Map::new();
    for (k, v) in raw_map {
        if !v.is_null() || required.contains(&k.as_str()) {
            args.insert(k, v);
        }
    }
    for key in args.keys() {
        if !props.contains_key(key) {
            return Err(format!("unknown argument: {key}"));
        }
    }
    for key in &required {
        if !args.contains_key(*key) {
            return Err(format!("missing argument: {key}"));
        }
    }
    for (key, value) in &args {
        let kind = props[key]["type"].as_str().expect("property has type");
        let ok = match kind {
            "string" => value.is_string(),
            "integer" => as_json_int(value).is_some(),
            _ => as_json_num(value).is_some(),
        };
        if !ok {
            let article = if kind.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
            return Err(format!("argument {key} must be {article} {kind}"));
        }
    }
    Ok(args)
}

fn call_tool(backend: &dyn QueryBackend, name: &str, args: &Map<String, Value>) -> Result<Value, QueryError> {
    let opt_str = |k: &str| args.get(k).and_then(Value::as_str);
    let opt_num = |k: &str| args.get(k).and_then(as_json_num);
    let opt_int = |k: &str| args.get(k).and_then(as_json_int);

    match name {
        "list_meetings" => {
            let limit = opt_int("limit").unwrap_or(20);
            let ask = if limit > 0 { limit.saturating_add(1) } else { 0 };
            let mut rows = backend.meetings(opt_str("date_from"), opt_str("date_to"), ask)?;
            let has_more = usize::try_from(limit).is_ok_and(|l| l > 0 && rows.len() > l);
            if let Ok(l) = usize::try_from(limit)
                && l > 0
            {
                rows.truncate(l);
            }
            Ok(json!({"meetings": rows, "has_more": has_more}))
        }
        "search_transcripts" => {
            let q = opt_str("query").unwrap_or_default();
            let opts = SearchOptions {
                limit: opt_int("limit").unwrap_or(10),
                date_from: opt_str("date_from"),
                date_to: opt_str("date_to"),
                since: None,
            };
            let hits = backend.search(q, &opts)?;
            Ok(serde_json::to_value(hits).expect("Hit serialization is infallible"))
        }
        "get_transcript" => {
            let id = opt_str("id").unwrap_or_default();
            let page = backend.transcript(id, opt_num("start_s"), opt_num("end_s"), opt_str("speaker"))?;
            Ok(serde_json::to_value(page).expect("TranscriptPage serialization is infallible"))
        }
        _ => {
            let id = opt_str("id").unwrap_or_default();
            let notes = backend.notes(id)?;
            Ok(serde_json::to_value(notes).expect("Notes serialization is infallible"))
        }
    }
}

fn error_reply(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn text_result(text: &str, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

fn handle(msg: &Value, backend: &dyn QueryBackend) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(error_reply(&Value::Null, -32600, "invalid request"));
    };
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        let id = obj.get("id").unwrap_or(&Value::Null);
        return Some(error_reply(id, -32600, "invalid request"));
    };
    let empty = Map::new();
    let params = obj.get("params").and_then(Value::as_object).unwrap_or(&empty);
    let id = obj.get("id")?; // notification: no reply

    match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked.filter(|v| PROTOCOLS.contains(v)).unwrap_or(DEFAULT_PROTOCOL);
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "whisperer", "version": VERSION},
                    "instructions": INSTRUCTIONS,
                },
            }))
        }
        "ping" => Some(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        "tools/list" => Some(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": *TOOLS}})),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(error_reply(id, -32602, "tool name must be a string"));
            };
            let args = match check_args(name, params.get("arguments")) {
                Ok(a) => a,
                Err(e) => return Some(error_reply(id, -32602, &e)),
            };
            let result = match call_tool(backend, name, &args) {
                Ok(data) => {
                    let encoded = serde_json::to_string(&data).expect("Value serialization is infallible");
                    text_result(&encoded, false)
                }
                Err(e) => text_result(&e.0, true),
            };
            Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
        }
        _ => Some(error_reply(id, -32601, &format!("method not found: {method}"))),
    }
}

fn serve_with(backend: &dyn QueryBackend, mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if input.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        let reply = match std::str::from_utf8(&buf) {
            Ok(line) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(msg) => handle(&msg, backend),
                    Err(_) => Some(error_reply(&Value::Null, -32700, "parse error")),
                }
            }
            Err(_) => Some(error_reply(&Value::Null, -32700, "parse error")),
        };
        let Some(reply) = reply else { continue };
        let encoded = serde_json::to_string(&reply).expect("Value serialization is infallible");
        if let Err(e) = writeln!(output, "{encoded}").and_then(|()| output.flush()) {
            if e.kind() == io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(e);
        }
    }
    Ok(())
}

/// Answer requests until end of file.
pub fn serve(paths: &Paths, input: impl BufRead, output: impl Write) -> io::Result<()> {
    serve_with(&StoreBackend(paths), input, output)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::config::Config;
    use crate::meeting::query::{MeetingState, Snippet, Turn};
    use crate::meeting::store;

    struct FakeBackend {
        rows: Vec<MeetingRow>,
        transcript: String,
    }

    impl FakeBackend {
        fn one() -> Self {
            Self {
                rows: vec![MeetingRow {
                    id: "20261222-090000".into(),
                    title: Some("Sync".into()),
                    started: "2026-12-22T09:00:00".into(),
                    ended: Some("2026-12-22T09:10:00".into()),
                    state: MeetingState::Done,
                    duration_s: 600.0,
                    summary_status: Some("ok".into()),
                    updated: Some("2026-12-22T09:11:00+00:00".into()),
                }],
                transcript: "**Speaker 1** (00:07) Parkkipaikka.\n".into(),
            }
        }
    }

    impl QueryBackend for FakeBackend {
        fn meetings(
            &self,
            _date_from: Option<&str>,
            _date_to: Option<&str>,
            limit: i64,
        ) -> Result<Vec<MeetingRow>, QueryError> {
            let mut out = self.rows.clone();
            if limit > 0 {
                out.truncate(limit as usize);
            }
            Ok(out)
        }
        fn search(&self, q: &str, opts: &SearchOptions) -> Result<Vec<Hit>, QueryError> {
            if q.trim().is_empty() {
                return Err(QueryError("empty query".into()));
            }
            let mut hits = vec![Hit {
                id: self.rows[0].id.clone(),
                title: self.rows[0].title.clone(),
                started: self.rows[0].started.clone(),
                score: 2.0,
                snippets: vec![Snippet {
                    source: "transcript".into(),
                    offset: Some("00:07".into()),
                    text: "Parkkipaikka.".into(),
                }],
            }];
            hits.truncate(opts.limit.max(0) as usize);
            Ok(hits)
        }
        fn transcript(
            &self,
            id: &str,
            start_s: Option<f64>,
            end_s: Option<f64>,
            speaker: Option<&str>,
        ) -> Result<TranscriptPage, QueryError> {
            let row = self
                .rows
                .iter()
                .find(|r| r.id == id)
                .ok_or_else(|| QueryError(format!("no meeting with id '{id}'")))?;
            let turns =
                query::select(query::parse_transcript(&self.transcript), start_s, end_s, speaker, row.duration_s);
            let total_turns = turns.len();
            Ok(TranscriptPage {
                id: row.id.clone(),
                title: row.title.clone(),
                started: row.started.clone(),
                turns,
                truncated: false,
                next_start_s: None,
                total_turns,
            })
        }
        fn notes(&self, id: &str) -> Result<Notes, QueryError> {
            let row = self
                .rows
                .iter()
                .find(|r| r.id == id)
                .ok_or_else(|| QueryError(format!("no meeting with id '{id}'")))?;
            Ok(Notes {
                id: row.id.clone(),
                title: row.title.clone(),
                started: row.started.clone(),
                state: row.state,
                summary_status: row.summary_status.clone(),
                updated: row.updated.clone(),
                summary: Some("Parking discussed.".into()),
                action_items: vec!["Book it".into()],
                transcript_available: true,
            })
        }
    }

    fn run_lines(backend: &dyn QueryBackend, lines: &[&str]) -> Vec<Value> {
        let input = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
        let mut out = Vec::new();
        serve_with(backend, Cursor::new(input), &mut out).unwrap();
        String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn call(id: i64, name: &str, args: Value) -> String {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}})
            .to_string()
    }

    #[test]
    fn initialize_ping_list_notification_and_protocol_fallback() {
        let b = FakeBackend::one();
        let m1 =
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})
                .to_string();
        let m2 = json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string();
        let m3 = json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}).to_string();
        let m4 = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}).to_string();
        let m5 =
            json!({"jsonrpc": "2.0", "id": 4, "method": "initialize", "params": {"protocolVersion": "1999-01-01"}})
                .to_string();
        let replies = run_lines(&b, &[&m1, &m2, &m3, &m4, &m5]);
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "whisperer");
        assert_eq!(replies[0]["result"]["serverInfo"]["version"], VERSION);
        assert_eq!(replies[0]["result"]["capabilities"], json!({"tools": {}}));
        assert!(replies[0]["result"]["instructions"].as_str().unwrap().contains("\"You\""));
        assert_eq!(replies[1]["result"], json!({}));
        let names: Vec<&str> =
            replies[2]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["list_meetings", "search_transcripts", "get_transcript", "get_meeting_notes"]);
        assert_eq!(replies[3]["result"]["protocolVersion"], "2025-06-18");

        // Exact JSON parity (keys, order, descriptions, schemas) against Python mcp.py.
        let init_json = serde_json::to_string(&replies[3]).unwrap();
        let want_init = format!(
            r#"{{"jsonrpc":"2.0","id":4,"result":{{"protocolVersion":"2025-06-18","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"whisperer","version":"{VERSION}"}},"instructions":"Read-only access to meetings recorded locally by whisperer (transcripts, summaries, action items). List meetings newest first (limit/date_from); use search_transcripts to find content; when get_meeting_notes returns a null summary, fall back to get_transcript (if transcript_available). In transcripts and notes the speaker \"You\" is the user, who recorded the meeting. Ids are stable strings; a numeric string is an id, not a position in the list."}}}}"#
        );
        assert_eq!(init_json, want_init);

        let list_json = serde_json::to_string(&replies[2]).unwrap();
        let want_list = concat!(
            r#"{"jsonrpc":"2.0","id":3,"result":{"tools":["#,
            r#"{"name":"list_meetings","description":"List recorded meetings, newest first, filtered by start day. Returns {meetings, has_more}. To find meetings by content, use search_transcripts.","inputSchema":{"type":"object","properties":{"date_from":{"type":"string","description":"First day to include (YYYY-MM-DD)."},"date_to":{"type":"string","description":"Last day to include (YYYY-MM-DD)."},"limit":{"type":"integer","description":"Maximum meetings (0 = all).","default":20}},"additionalProperties":false}},"#,
            r#"{"name":"search_transcripts","description":"Ranked, fuzzy search across meeting titles, transcripts and summaries. Returns matching meetings with snippets and mm:ss offsets.","inputSchema":{"type":"object","properties":{"query":{"type":"string","description":"Words to look for."},"limit":{"type":"integer","description":"Maximum results.","default":10},"date_from":{"type":"string","description":"First day to include (YYYY-MM-DD)."},"date_to":{"type":"string","description":"Last day to include (YYYY-MM-DD)."}},"required":["query"],"additionalProperties":false}},"#,
            r#"{"name":"get_transcript","description":"Transcript turns of one meeting with mm:ss offsets, optionally limited to a time range in seconds or one speaker. Long output is truncated with next_start_s.","inputSchema":{"type":"object","properties":{"id":{"type":"string","description":"Meeting id from list_meetings."},"start_s":{"type":"number","description":"Start offset in seconds; the turn being spoken then is included."},"end_s":{"type":"number","description":"End offset in seconds."},"speaker":{"type":"string","description":"Only this speaker, e.g. \"Speaker 1\", or \"You\" for the user."}},"required":["id"],"additionalProperties":false}},"#,
            r#"{"name":"get_meeting_notes","description":"The stored title, summary and action items of one meeting. summary is null when there is no usable summary; transcript_available says whether get_transcript has text to read instead.","inputSchema":{"type":"object","properties":{"id":{"type":"string","description":"Meeting id from list_meetings."}},"required":["id"],"additionalProperties":false}}"#,
            r#"]}}"#
        );
        assert_eq!(list_json, want_list);
    }

    #[test]
    fn tools_call_round_trip_null_optionals_and_errors() {
        let b = FakeBackend::one();
        let id = b.rows[0].id.as_str();
        let replies = run_lines(
            &b,
            &[
                &call(1, "list_meetings", json!({})),
                &call(2, "get_meeting_notes", json!({"id": id})),
                &call(3, "get_transcript", json!({"id": id, "speaker": "Speaker 1"})),
                &call(4, "search_transcripts", json!({"query": "parkkipaikka"})),
                &call(5, "get_meeting_notes", json!({"id": "missing"})),
                &call(6, "get_transcript", json!({"id": id, "start_s": 0, "end_s": 60.5})),
                &call(7, "search_transcripts", json!({"query": "parkkipaikka", "limit": null, "date_from": null})),
                &call(8, "get_transcript", json!({"id": id, "start_s": null, "end_s": null, "speaker": null})),
                &call(9, "list_meetings", json!({"date_from": null, "date_to": null, "limit": null})),
                &call(10, "nope", json!({})),
            ],
        );
        let listed: Value = serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(listed["meetings"][0]["id"], id);
        assert_eq!(listed["has_more"], false);
        assert_eq!(replies[0]["result"]["isError"], false);

        let notes: Value = serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(notes["action_items"], json!(["Book it"]));

        let tr: Value = serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(tr["turns"][0]["offset"], "00:07");

        let hits: Value = serde_json::from_str(replies[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hits[0]["id"], id);

        assert_eq!(replies[4]["result"]["isError"], true);
        assert!(replies[4]["result"]["content"][0]["text"].as_str().unwrap().contains("no meeting"));
        assert_eq!(replies[5]["result"]["isError"], false);
        assert_eq!(replies[6]["result"]["isError"], false);
        assert_eq!(replies[7]["result"]["isError"], false);
        assert_eq!(replies[8]["result"]["isError"], false);
        assert_eq!(replies[9]["error"]["code"], -32602);
    }

    #[test]
    fn wrong_typed_arguments_are_invalid_params() {
        let b = FakeBackend::one();
        let id = b.rows[0].id.as_str();
        let bad = vec![
            ("get_transcript", json!({"id": id, "start_s": true})),
            ("get_transcript", json!({"id": id, "end_s": "9"})),
            ("get_transcript", json!({"id": 3})),
            ("get_transcript", json!({})),
            ("get_meeting_notes", json!({"id": null})),
            ("search_transcripts", json!({"query": 5})),
            ("search_transcripts", json!({"query": "x", "limit": true})),
            ("search_transcripts", json!({"query": "x", "limit": 1.5})),
            ("search_transcripts", json!({"query": "x", "limit": 5.0})),
            ("list_meetings", json!({"limit": "1"})),
            ("list_meetings", json!({"limit": 5.0})),
            ("list_meetings", json!({"bogus": "x"})),
            ("list_meetings", json!({"words": "x"})),
        ];
        let lines: Vec<String> = bad.into_iter().enumerate().map(|(i, (n, a))| call(i as i64, n, a)).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let replies = run_lines(&b, &refs);
        for r in &replies {
            assert_eq!(r["error"]["code"], -32602, "{r}");
        }
        assert_eq!(replies[4]["error"]["message"], "argument id must be a string");
        assert_eq!(replies[9]["error"]["message"], "argument limit must be an integer");

        // Non-string tool name, non-object arguments, and missing arguments key.
        let extra = run_lines(
            &b,
            &[
                &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": 123}}).to_string(),
                &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_meetings", "arguments": [1]}}).to_string(),
                &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_meetings"}}).to_string(),
                &call(4, "list_meetings", json!({"bogus": null})),
            ],
        );
        assert_eq!(extra[0]["error"]["code"], -32602);
        assert_eq!(extra[0]["error"]["message"], "tool name must be a string");
        assert_eq!(extra[1]["error"]["code"], -32602);
        assert_eq!(extra[1]["error"]["message"], "arguments must be an object");
        assert_eq!(extra[2]["result"]["isError"], false);
        assert_eq!(extra[3]["result"]["isError"], false);
    }

    #[test]
    fn list_meetings_limit_and_has_more() {
        let mut b = FakeBackend::one();
        let mut later = b.rows[0].clone();
        later.id = "20261222-100000".into();
        later.title = Some("Later".into());
        b.rows.insert(0, later);
        let replies = run_lines(
            &b,
            &[
                &call(1, "list_meetings", json!({"limit": 1})),
                &call(2, "list_meetings", json!({})),
                &call(3, "list_meetings", json!({"limit": 0})),
            ],
        );
        let one: Value = serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(one["meetings"].as_array().unwrap().len(), 1);
        assert_eq!(one["meetings"][0]["id"], "20261222-100000");
        assert_eq!(one["has_more"], true);
        let both: Value = serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(both["meetings"].as_array().unwrap().len(), 2);
        assert_eq!(both["has_more"], false);
        let all: Value = serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(all["meetings"].as_array().unwrap().len(), 2);
        assert_eq!(all["has_more"], false);
    }

    #[test]
    fn malformed_non_object_deep_nesting_surrogate_and_broken_pipe() {
        let b = FakeBackend::one();
        let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
        let ping = json!({"jsonrpc": "2.0", "id": 9, "method": "ping"}).to_string();
        let bogus = json!({"jsonrpc": "2.0", "id": 1, "method": "bogus"}).to_string();
        let null_id = json!({"jsonrpc": "2.0", "id": null, "method": "ping"}).to_string();
        let replies = run_lines(
            &b,
            &["", "not json", "[1]", &bogus, &deep, r#"{"jsonrpc":"2.0","id":1,"method":"\ud800"}"#, &null_id, &ping],
        );
        assert_eq!(replies[0]["error"]["code"], -32700);
        assert!(replies[0]["id"].is_null());
        assert_eq!(replies[1]["error"]["code"], -32600);
        assert_eq!(replies[2]["error"]["code"], -32601);
        assert_eq!(replies[3]["error"]["code"], -32700);
        assert_eq!(replies[4]["error"]["code"], -32700);
        assert_eq!(replies[5]["id"], Value::Null);
        assert_eq!(replies[5]["result"], json!({}));
        assert_eq!(replies[6]["id"], 9);
        assert_eq!(replies[6]["result"], json!({}));

        // BrokenPipe on output ends cleanly with Ok(()).
        struct BrokenPipeWriter;
        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(serve_with(&b, Cursor::new(format!("{ping}\n")), BrokenPipeWriter).is_ok());

        // Turn type check sanity: key order matches Python.
        let turn_json = serde_json::to_string(&Turn {
            offset: "00:07".into(),
            offset_s: 7,
            speaker: Some("Speaker 1".into()),
            text: "Hi".into(),
        })
        .unwrap();
        assert_eq!(turn_json, r#"{"offset":"00:07","offset_s":7,"speaker":"Speaker 1","text":"Hi"}"#);
    }

    #[test]
    fn end_to_end_serve_over_store() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(tmp.path());
        let dt = chrono::NaiveDate::from_ymd_opt(2026, 12, 22).unwrap().and_hms_opt(9, 0, 0).unwrap();
        let mut m = store::create(&cfg.paths, dt, Some("Sync"), "m", "s").unwrap();
        m.ended = Some("2026-12-22T09:10:00".into());
        m.summary_status = Some("ok".into());
        store::save_meta(&m).unwrap();
        std::fs::write(m.summary_path(), "## Summary\nParking discussed.\n\n## Action items\n- Book it\n").unwrap();
        std::fs::write(m.transcript_path(), "**Speaker 1** (00:07) Parkkipaikka.\n").unwrap();

        let reqs = [
            call(1, "list_meetings", json!({})),
            call(2, "get_meeting_notes", json!({"id": m.id})),
            call(3, "get_transcript", json!({"id": m.id, "speaker": "Speaker 1"})),
            call(4, "search_transcripts", json!({"query": "parkkipaikka"})),
            call(5, "list_meetings", json!({"date_from": "2026-12-23"})),
            call(6, "search_transcripts", json!({"query": "parkkipaikka", "date_to": "2026-12-21"})),
        ]
        .join("\n")
            + "\n";
        let mut out = Vec::new();
        serve(&cfg.paths, Cursor::new(reqs), &mut out).unwrap();
        let replies: Vec<Value> =
            String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(replies.len(), 6);
        assert!(replies.iter().all(|r| r["result"]["isError"] == false));
        let found: Vec<bool> =
            replies.iter().map(|r| r["result"]["content"][0]["text"].as_str().unwrap().contains(&m.id)).collect();
        assert_eq!(found, [true, true, true, true, false, false]);
    }
}
