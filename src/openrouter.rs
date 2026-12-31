//! Client for OpenRouter's transcription and chat endpoints.
//!
//! [`Api`] talks to the network through the [`Http`] trait, so tests answer requests themselves.
//! Code that transcribes or chats takes a `&dyn Remote` / `Arc<dyn Remote>` instead of an `Api`.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::util::py_repr;

pub const BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_DATA_POLICY: &str = "zdr";
pub const DATA_POLICIES: [&str; 3] = ["zdr", "deny", "any"];

pub type Usage = Map<String, Value>;

// ---------------------------------------------------------------- HTTP

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    None,
    Json(Value),
    Multipart { fields: Vec<(String, String)>, file: FilePart },
}

#[derive(Clone, Debug, PartialEq)]
pub struct FilePart {
    pub field: String,
    pub filename: String,
    pub mime: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub method: Method,
    pub url: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Body,
    pub timeout: Duration,
}

#[derive(Clone, Debug, Default)]
pub struct Response {
    pub status: u16,
    /// Header names are lowercase.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpError {
    Timeout,
    Other(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::Timeout => f.write_str("timed out"),
            HttpError::Other(e) => f.write_str(e),
        }
    }
}

pub trait Http: Send + Sync {
    /// Any HTTP status is Ok; Err means no answer was received.
    fn send(&self, request: &Request) -> Result<Response, HttpError>;
}

/// The real client: one shared connection pool, so transcription and cleanup reuse the same
/// keep-alive connection instead of a new TLS handshake per request.
pub struct UreqHttp {
    agent: ureq::Agent,
}

/// Uploads are given this much time on top of the request timeout per byte: 20 kB/s.
const UPLOAD_BYTES_PER_S: f64 = 20_000.0;
const MAX_RESPONSE_BYTES: u64 = 64 << 20;

impl UreqHttp {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // httpx doesn't follow redirects either; never carry the key to another host.
            .max_redirects(0)
            .max_idle_connections(4)
            .max_idle_connections_per_host(4)
            .max_idle_age(Duration::from_secs(300))
            .build();
        UreqHttp { agent: ureq::Agent::new_with_config(config) }
    }
}

impl Default for UreqHttp {
    fn default() -> Self {
        Self::new()
    }
}

fn http_error(e: ureq::Error) -> HttpError {
    match e {
        ureq::Error::Timeout(_) => HttpError::Timeout,
        ureq::Error::Io(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
            HttpError::Timeout
        }
        e => HttpError::Other(e.to_string()),
    }
}

/// A multipart/form-data body; names and filenames are escaped the way browsers do.
fn multipart(fields: &[(String, String)], file: &FilePart) -> (String, Vec<u8>) {
    use std::hash::{BuildHasher, Hasher, RandomState};
    let random = || RandomState::new().build_hasher().finish();
    let boundary = format!("whisperer-{:016x}{:016x}", random(), random());
    let escape = |s: &str| s.replace('"', "%22").replace('\r', "%0D").replace('\n', "%0A");
    let mut body = Vec::with_capacity(file.data.len() + 1024);
    for (name, value) in fields {
        body.extend(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n", escape(name)).bytes(),
        );
        body.extend(value.bytes());
        body.extend(b"\r\n");
    }
    body.extend(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            escape(&file.field),
            escape(&file.filename),
            file.mime
        )
        .bytes(),
    );
    body.extend(&file.data);
    body.extend(format!("\r\n--{boundary}--\r\n").bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

/// Apply query, headers and the global + per-phase timeouts. The request timeout bounds each
/// phase and the whole exchange together; multipart audio uploads get extra send/global time for
/// their size, while JSON requests keep the strict deadline.
fn prepare<B>(rb: ureq::RequestBuilder<B>, request: &Request, extra_upload: usize) -> ureq::RequestBuilder<B> {
    let t = Some(request.timeout);
    let total = Some(request.timeout.saturating_add(secs(extra_upload as f64 / UPLOAD_BYTES_PER_S)));
    let mut rb = rb.query_pairs(request.query.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    for (name, value) in &request.headers {
        rb = rb.header(name.as_str(), value.as_str());
    }
    rb.config()
        .timeout_global(total)
        .timeout_resolve(t)
        .timeout_connect(t)
        .timeout_send_request(t)
        .timeout_send_body(total)
        .timeout_recv_response(t)
        .timeout_per_read(t)
        .build()
}

impl Http for UreqHttp {
    fn send(&self, request: &Request) -> Result<Response, HttpError> {
        let (content_type, payload, extra_upload) = match &request.body {
            Body::None => (None, None, 0),
            Body::Json(v) => (Some("application/json".to_string()), Some(v.to_string().into_bytes()), 0),
            Body::Multipart { fields, file } => {
                let (ct, body) = multipart(fields, file);
                let len = body.len();
                (Some(ct), Some(body), len)
            }
        };
        let sent = match (request.method, payload, content_type) {
            (Method::Get, ..) => prepare(self.agent.get(&request.url), request, 0).call(),
            (Method::Post, Some(payload), Some(ct)) => {
                prepare(self.agent.post(&request.url), request, extra_upload).content_type(ct).send(&payload)
            }
            (Method::Post, ..) => prepare(self.agent.post(&request.url), request, 0).send_empty(),
        };
        let mut resp = sent.map_err(http_error)?;
        let headers = resp
            .headers()
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
            .collect();
        let status = resp.status().as_u16();
        let body = resp.body_mut().with_config().limit(MAX_RESPONSE_BYTES).read_to_vec().map_err(http_error)?;
        Ok(Response { status, headers, body })
    }
}

// ---------------------------------------------------------------- requests and results

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    pub message: String,
    pub status: Option<u16>,
}

impl ApiError {
    pub fn new(message: impl Into<String>) -> Self {
        ApiError { message: message.into(), status: None }
    }
    pub fn http(status: u16, message: impl Into<String>) -> Self {
        ApiError { message: message.into(), status: Some(status) }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ApiError {}

#[derive(Clone, Debug, PartialEq)]
pub struct SttRequest {
    /// `model` or `model@provider`.
    pub model: String,
    /// The API's name for the format: wav, flac, ogg, or a file's own extension.
    pub audio_format: String,
    pub language: Option<String>,
    pub keyterms: Vec<String>,
    pub prompt: Option<String>,
    pub data_policy: String,
    pub timeout: Duration,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transcript {
    pub text: String,
    pub usage: Usage,
    /// The provider rejected the key terms or prompt; retried without them.
    pub keyterms_dropped: bool,
    /// Which OpenRouter provider served it, when reported.
    pub provider: Option<String>,
}

impl Transcript {
    pub fn cost(&self) -> Option<f64> {
        usage_cost(&self.usage)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiarizeRequest {
    pub model: String,
    /// Our name for the format (wav / flac / opus / vorbis).
    pub audio_format: String,
    pub language: Option<String>,
    pub keyterms: Vec<String>,
    pub data_policy: String,
    pub timeout: Duration,
}

impl DiarizeRequest {
    /// FLAC audio with the default 180 s timeout.
    pub fn new(model: &str, data_policy: &str) -> Self {
        DiarizeRequest {
            model: model.into(),
            audio_format: "flac".into(),
            language: None,
            keyterms: vec![],
            data_policy: data_policy.into(),
            timeout: Duration::from_secs(180),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub speaker: i64,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diarized {
    pub segments: Vec<Segment>,
    pub usage: Usage,
    pub keyterms_dropped: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub system: String,
    pub user: String,
    pub data_policy: String,
    /// An effort ("minimal" … "high"), "off", or None to leave it to the model.
    pub reasoning: Option<String>,
    /// OpenRouter provider preferences (see `cleanup::routing_body`); a pinned provider wins.
    pub preferences: Option<Usage>,
    pub timeout: Duration,
}

/// What the rest of the program needs from OpenRouter. Tests implement it with canned answers.
pub trait Remote: Send + Sync {
    /// Transcribe a clip. If the provider rejects the key terms or prompt (HTTP 400), retries
    /// once without them and flags it on the result.
    fn transcribe(&self, _audio: &[u8], _req: &SttRequest) -> Result<Transcript, ApiError> {
        unimplemented!()
    }
    /// Transcribe with speaker diarization (multipart, verbose_json).
    fn transcribe_diarized(&self, _audio: &[u8], _req: &DiarizeRequest) -> Result<Diarized, ApiError> {
        unimplemented!()
    }
    /// One chat completion: (reply text, usage).
    fn chat(&self, _req: &ChatRequest) -> Result<(String, Usage), ApiError> {
        unimplemented!()
    }
}

type KeySource = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Clone)]
pub struct Api {
    pub http: Arc<dyn Http>,
    /// Looked up for every request, so a key saved while running is used at once.
    pub key: KeySource,
    /// Replaced in tests so retries don't wait.
    pub sleep: Arc<dyn Fn(Duration) + Send + Sync>,
}

/// Rate limits and brief provider outages: worth a quick retry.
const RETRY_STATUSES: [u16; 4] = [429, 502, 503, 504];
const RETRY_BASE_DELAY: f64 = 0.6;
const MAX_RETRY_AFTER: f64 = 5.0;

impl Api {
    pub fn new(http: Arc<dyn Http>, key: KeySource) -> Self {
        Api { http, key, sleep: Arc::new(std::thread::sleep) }
    }

    /// The real client with the key from the environment or the Keychain.
    pub fn live(config: &crate::config::Config) -> Self {
        let creds = crate::credentials::Credentials::live(config.env.clone());
        Api::new(Arc::new(UreqHttp::new()), Arc::new(move || creds.get()))
    }

    /// POST that retries 429/502/503/504 with short exponential backoff (0.6 s, 1.2 s, …),
    /// honouring a small Retry-After header. Returns the last response either way. With `deadline`
    /// all attempts together stay within it: each attempt's timeout shrinks to the time left,
    /// and no retry starts after it.
    pub fn post_with_retry(
        &self,
        mut request: Request,
        retries: u32,
        deadline: Option<Instant>,
    ) -> Result<Response, HttpError> {
        let timeout = request.timeout;
        let mut attempt = 0;
        loop {
            if let Some(deadline) = deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(HttpError::Timeout);
                }
                request.timeout = timeout.min(left);
            }
            let resp = self.http.send(&request)?;
            if !RETRY_STATUSES.contains(&resp.status) || attempt == retries {
                return Ok(resp);
            }
            let mut delay = RETRY_BASE_DELAY * 2f64.powi(attempt.min(10) as i32);
            // A header that isn't a number is ignored (NaN too: Python's max/min would keep `delay`).
            if let Some(wait) = resp.header("retry-after").and_then(|v| v.trim().parse::<f64>().ok())
                && !wait.is_nan()
            {
                delay = delay.max(wait.min(MAX_RETRY_AFTER));
            }
            let delay = secs(delay);
            if deadline.is_some_and(|d| Instant::now() + delay >= d) {
                return Ok(resp);
            }
            (self.sleep)(delay);
            attempt += 1;
        }
    }

    fn api_key(&self) -> Result<String, ApiError> {
        (self.key)()
            .filter(|k| !k.is_empty())
            .ok_or_else(|| ApiError::new("no OpenRouter API key: run `whisperer key set`"))
    }

    /// The ZDR endpoint rows, or None when the list can't be fetched (never fatal).
    fn zdr_rows(&self) -> Option<Vec<Value>> {
        let headers =
            (self.key)().filter(|k| !k.is_empty()).map(|k| ("Authorization".to_string(), format!("Bearer {k}")));
        let request = Request {
            method: Method::Get,
            url: format!("{BASE_URL}/endpoints/zdr"),
            query: vec![],
            headers: headers.into_iter().collect(),
            body: Body::None,
            timeout: Duration::from_secs(15),
        };
        let resp = self.http.send(&request).ok()?;
        if resp.status != 200 {
            return None;
        }
        // No list at all counts as an empty one: the model is not among the endpoints.
        match resp.json()?.as_object()?.get("data") {
            Some(Value::Array(rows)) => Some(rows.clone()),
            _ => Some(vec![]),
        }
    }

    /// A warning (not a block) when `model` has no ZDR endpoint under `zdr`: the summary
    /// call would then fail only after the meeting. None if fine or unknown.
    pub fn summary_model_warning(&self, model: &str, data_policy: &str) -> Option<String> {
        if data_policy != "zdr" {
            return None;
        }
        let rows = self.zdr_rows()?;
        let (base, _) = split_provider(model);
        let canonical = strip_routing_suffix(base);
        if rows
            .iter()
            .any(|r| r.get("model_id").and_then(Value::as_str).is_some_and(|id| id == base || id == canonical))
        {
            return None;
        }
        Some(format!(
            "warning: {base} has no zero-data-retention endpoint (data_policy = zdr), so the summary \
             will probably fail; pick another meeting_summary_model or relax data_policy \
             (the transcript is kept either way, and `whisperer meetings summarize latest` retries)"
        ))
    }

    /// Why `model` can't be used for meetings under `data_policy`, or None. Only `zdr` is checked
    /// up front (the ZDR endpoint list says which endpoints diarize); other policies fail lazily
    /// with the provider's 400. A metadata hiccup never blocks recording.
    pub fn meeting_model_problem(&self, model: &str, data_policy: &str) -> Option<String> {
        if data_policy != "zdr" {
            return None;
        }
        let rows = self.zdr_rows()?;
        let (base, pinned) = split_provider(model);
        let canonical = strip_routing_suffix(base);
        let mut mine: Vec<&Value> =
            rows.iter().filter(|r| r.get("model_id").and_then(Value::as_str) == Some(base)).collect();
        if mine.is_empty() && canonical != base {
            mine = rows.iter().filter(|r| r.get("model_id").and_then(Value::as_str) == Some(canonical)).collect();
        }
        let diarizes = |r: &&Value| r.get("supports_diarization").is_some_and(truthy);
        if let Some(pinned) = pinned {
            // The pin means no other provider will ever serve it.
            let want = pinned.to_lowercase();
            let text =
                |r: &Value, key: &str| r.get(key).filter(|v| truthy(v)).map(py_str).unwrap_or_default().to_lowercase();
            let on_pin = |r: &&&Value| {
                want == text(r, "provider_name") || want == text(r, "tag").split('/').next().unwrap_or_default()
            };
            if mine.iter().filter(on_pin).any(diarizes) {
                return None;
            }
            if !mine.is_empty() {
                return Some(format!(
                    "{base}@{pinned} has no zero-data-retention endpoint that supports diarization (data_policy = zdr)"
                ));
            }
        }
        if mine.iter().any(diarizes) {
            return None;
        }
        Some(if mine.is_empty() {
            format!(
                "{base} has no zero-data-retention endpoint (data_policy = zdr); pick another meeting_model or relax data_policy"
            )
        } else {
            format!("{base} has no zero-data-retention endpoint that supports diarization (data_policy = zdr)")
        })
    }

    fn post_json(&self, url: String, payload: Value, key: &str, timeout: Duration) -> Result<Response, ApiError> {
        let request = Request {
            method: Method::Post,
            url,
            query: vec![],
            headers: auth_headers(key),
            body: Body::Json(payload),
            timeout,
        };
        self.post_with_retry(request, 2, None).map_err(request_failed)
    }

    /// One STT request; Ok only for a 200 with a `text`.
    fn stt_post(&self, payload: Value, key: &str, req: &SttRequest) -> Result<Value, ApiError> {
        let resp = self.post_json(format!("{BASE_URL}/audio/transcriptions"), payload, key, req.timeout)?;
        let body = expect_ok(&resp, &req.data_policy)?;
        match body {
            Some(b) if b.get("text").is_some_and(Value::is_string) => Ok(b),
            _ => Err(unexpected(&resp)),
        }
    }

    fn diarize_post(
        &self,
        fields: Vec<(String, String)>,
        audio: &[u8],
        key: &str,
        req: &DiarizeRequest,
    ) -> Result<Value, ApiError> {
        let format = crate::audio::api_format(&req.audio_format);
        let mime = match format {
            "flac" => "audio/flac",
            "ogg" => "audio/ogg",
            _ => "audio/wav",
        };
        let request = Request {
            method: Method::Post,
            url: format!("{BASE_URL}/audio/transcriptions"),
            query: vec![],
            headers: auth_headers(key),
            body: Body::Multipart {
                fields,
                file: FilePart {
                    field: "file".into(),
                    filename: format!("audio.{format}"),
                    mime: mime.into(),
                    data: audio.to_vec(),
                },
            },
            timeout: req.timeout,
        };
        let resp = self.post_with_retry(request, 2, None).map_err(request_failed)?;
        match expect_ok(&resp, &req.data_policy)? {
            Some(b) if b.is_object() => Ok(b),
            _ => Err(unexpected(&resp)),
        }
    }
}

fn auth_headers(key: &str) -> Vec<(String, String)> {
    vec![("Authorization".into(), format!("Bearer {key}")), ("X-Title".into(), "whisperer".into())]
}

fn request_failed(e: HttpError) -> ApiError {
    ApiError::new(format!("request failed: {e}"))
}

fn unexpected(resp: &Response) -> ApiError {
    ApiError::new(format!("unexpected response: {}", first_chars(&resp.text(), 500)))
}

/// The parsed JSON body of a 200; any other status becomes "HTTP n: reason".
fn expect_ok(resp: &Response, data_policy: &str) -> Result<Option<Value>, ApiError> {
    if resp.status != 200 {
        return Err(status_error(resp, data_policy, 500));
    }
    Ok(resp.json())
}

/// "HTTP 402: …" with the message OpenRouter gave, or the start of the body.
pub(crate) fn status_error(resp: &Response, data_policy: &str, body_chars: usize) -> ApiError {
    let message = resp
        .json()
        .and_then(|b| b.get("error")?.get("message").filter(|m| truthy(m)).map(py_str))
        .unwrap_or_else(|| first_chars(&resp.text(), body_chars));
    ApiError::http(resp.status, format!("HTTP {}: {}", resp.status, explain(&message, data_policy)))
}

impl Remote for Api {
    fn transcribe(&self, audio: &[u8], req: &SttRequest) -> Result<Transcript, ApiError> {
        let key = self.api_key()?;
        let (model, pinned) = split_provider(&req.model);
        let data = base64::engine::general_purpose::STANDARD.encode(audio);
        let provider = provider_body(pinned, None, &req.data_policy)?;
        let language = req.language.as_deref().filter(|l| !l.is_empty());
        let prompt = req.prompt.as_deref().filter(|p| !p.is_empty());
        let has_hints = !req.keyterms.is_empty() || prompt.is_some();
        let payload = |hints: bool| {
            let mut p = json!({"model": model, "input_audio": {"data": data, "format": req.audio_format}});
            if let Some(language) = language {
                p["language"] = json!(language);
            }
            if let Some(provider) = &provider {
                p["provider"] = Value::Object(provider.clone());
            }
            if hints {
                if !req.keyterms.is_empty() {
                    p["keyterms"] = json!(req.keyterms);
                }
                if let Some(prompt) = prompt {
                    p["prompt"] = json!(prompt);
                }
            }
            p
        };
        let (body, dropped) = match self.stt_post(payload(true), &key, req) {
            Err(e) if has_hints && e.status == Some(400) => (self.stt_post(payload(false), &key, req)?, true),
            other => (other?, false),
        };
        Ok(Transcript {
            text: clean(body["text"].as_str().unwrap_or_default()),
            usage: usage_of(&body),
            keyterms_dropped: dropped,
            provider: body.get("provider").and_then(Value::as_str).map(String::from),
        })
    }

    fn transcribe_diarized(&self, audio: &[u8], req: &DiarizeRequest) -> Result<Diarized, ApiError> {
        static WARNED_NO_SPEAKER: AtomicBool = AtomicBool::new(false);
        let key = self.api_key()?;
        let (model, pinned) = split_provider(&req.model);
        let mut fields: Vec<(String, String)> =
            [("model", model), ("response_format", "verbose_json"), ("diarize", "true")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        if let Some(language) = req.language.as_deref().filter(|l| !l.is_empty()) {
            fields.push(("language".into(), language.into()));
        }
        if let Some(provider) = provider_body(pinned, None, &req.data_policy)? {
            fields.push(("provider".into(), Value::Object(provider).to_string()));
        }
        // One form field per key term: a JSON list counts as a single term, refused over 100 characters.
        let with_terms: Vec<_> =
            fields.iter().cloned().chain(req.keyterms.iter().map(|t| ("keyterms".into(), t.clone()))).collect();
        let (body, dropped) = match self.diarize_post(with_terms, audio, &key, req) {
            Err(e) if !req.keyterms.is_empty() && e.status == Some(400) => {
                (self.diarize_post(fields, audio, &key, req)?, true)
            }
            other => (other?, false),
        };
        let raw: &[Value] = match body.get("segments").filter(|s| truthy(s)) {
            None => &[],
            Some(Value::Array(segments)) => segments,
            // An empty transcript would hide that the audio of this chunk was lost.
            Some(other) => {
                return Err(ApiError::new(format!(
                    "malformed segments in response: {}",
                    first_chars(&py_str(other), 200)
                )));
            }
        };
        let objects = || raw.iter().filter_map(Value::as_object);
        if objects().next().is_some()
            && !objects().any(|s| s.contains_key("speaker"))
            && !WARNED_NO_SPEAKER.swap(true, Ordering::Relaxed)
        {
            eprintln!(
                "whisperer: {model} returned segments without speaker labels; it did not diarize, \
                 so everyone will show as one speaker"
            );
        }
        let mut segments = vec![];
        for s in raw {
            let Some(s) = s.as_object() else {
                return Err(ApiError::new(format!("malformed segment in response: {}", first_chars(&py_str(s), 200))));
            };
            let text = s.get("text").filter(|t| truthy(t)).map(py_str).unwrap_or_default();
            let text = clean(&text);
            if text.is_empty() {
                continue;
            }
            let number = |key: &str| s.get(key).filter(|v| truthy(v));
            let parsed = (|| {
                Ok::<_, String>((
                    number("start").map_or(Ok(0.0), py_float)?,
                    number("end").map_or(Ok(0.0), py_float)?,
                    number("speaker").map_or(Ok(0), py_int)?,
                ))
            })();
            match parsed {
                Ok((start, end, speaker)) => segments.push(Segment { start, end, speaker, text }),
                Err(e) => {
                    let shown = first_chars(&Value::Object(s.clone()).to_string(), 200);
                    return Err(ApiError::new(format!("malformed segment in response ({e}): {shown}")));
                }
            }
        }
        Ok(Diarized { segments, usage: usage_of(&body), keyterms_dropped: dropped })
    }

    fn chat(&self, req: &ChatRequest) -> Result<(String, Usage), ApiError> {
        let key = self.api_key()?;
        let (model, pinned) = split_provider(&req.model);
        let mut payload = json!({"model": model, "messages": [
            {"role": "system", "content": req.system},
            {"role": "user", "content": req.user},
        ]});
        // A pinned provider wins over the routing preferences.
        if let Some(provider) = provider_body(pinned, req.preferences.as_ref(), &req.data_policy)? {
            payload["provider"] = Value::Object(provider);
        }
        if let Some(reasoning) = req.reasoning.as_deref().filter(|r| !r.is_empty()) {
            payload["reasoning"] = if reasoning == "off" {
                json!({"enabled": false})
            } else {
                json!({"effort": reasoning, "exclude": true})
            };
        }
        let url = format!("{BASE_URL}/chat/completions");
        let resp = loop {
            let resp = self.post_json(url.clone(), payload.clone(), &key, req.timeout)?;
            if resp.status != 400
                || payload.get("reasoning").is_none()
                || !resp.text().to_lowercase().contains("reasoning")
            {
                break resp;
            }
            // The model rejects this setting (some can't turn it off).
            if let Some(p) = payload.as_object_mut() {
                p.remove("reasoning");
            }
        };
        let body = expect_ok(&resp, &req.data_policy)?;
        let content = body.as_ref().and_then(|b| b["choices"][0]["message"]["content"].as_str());
        match (content, &body) {
            (Some(content), Some(body)) => Ok((content.to_string(), usage_of(body))),
            _ => Err(unexpected(&resp)),
        }
    }
}

// ---------------------------------------------------------------- helpers

/// "openai/gpt-oss-20b@groq" -> ("openai/gpt-oss-20b", Some("groq")). The suffix pins one
/// OpenRouter provider (no fallback to others).
pub fn split_provider(model: &str) -> (&str, Option<&str>) {
    match model.split_once('@') {
        Some((m, p)) => (m, Some(p).filter(|p| !p.is_empty())),
        None => (model, None),
    }
}

/// Strip a routing/variant suffix (`openai/gpt-6-luna:nitro` -> `openai/gpt-6-luna`).
pub(crate) fn strip_variant(model: &str) -> &str {
    model.split_once(':').map_or(model, |(m, _)| m)
}

/// Strip only OpenRouter routing suffixes (`:nitro`, `:floor`) that share the base model's ZDR
/// endpoints. Variant suffixes like `:free` denote a distinct tier and are kept intact.
fn strip_routing_suffix(model: &str) -> &str {
    model.strip_suffix(":nitro").or_else(|| model.strip_suffix(":floor")).unwrap_or(model)
}

/// The request's `provider` object, or None when there is nothing to ask for. Err on an unknown
/// data policy: never send data under a laxer policy than asked for.
pub fn provider_body(
    pinned: Option<&str>,
    preferences: Option<&Usage>,
    data_policy: &str,
) -> Result<Option<Usage>, ApiError> {
    let policy = match data_policy {
        "zdr" => Map::from_iter([("zdr".to_string(), json!(true))]),
        "deny" => Map::from_iter([("data_collection".to_string(), json!("deny"))]),
        "any" => Map::new(),
        other => {
            return Err(ApiError::new(format!(
                "data_policy must be one of {}, not '{other}'",
                DATA_POLICIES.join(", ")
            )));
        }
    };
    let mut body = match pinned {
        Some(p) => Map::from_iter([("order".to_string(), json!([p])), ("allow_fallbacks".to_string(), json!(false))]),
        None => preferences.cloned().unwrap_or_default(),
    };
    body.extend(policy);
    Ok(Some(body).filter(|b| !b.is_empty()))
}

/// Show the request policy alongside OpenRouter's own explanation.
pub fn explain(message: &str, data_policy: &str) -> String {
    if !message.to_lowercase().contains("data policy") {
        return message.to_string();
    }
    format!(
        "{message} (whisperer data_policy = \"{data_policy}\"; OpenRouter account settings and guardrails still apply)"
    )
}

/// What a request really cost. With BYOK (your own provider key) OpenRouter reports cost 0 (or
/// just its fee) and puts the provider's charge in cost_details.upstream_inference_cost.
pub fn usage_cost(usage: &Usage) -> Option<f64> {
    let cost = number(usage.get("cost")?)?;
    let upstream = usage
        .get("is_byok")
        .filter(|b| truthy(b))
        .and_then(|_| usage.get("cost_details")?.get("upstream_inference_cost"))
        .filter(|v| truthy(v))
        .and_then(number)
        .unwrap_or(0.0);
    Some(cost + upstream).filter(|t| t.is_finite())
}

/// Request timeout scaled to clip length so a stuck STT endpoint fails in ~25-30 s on typical
/// short dictations instead of waiting 2 full minutes.
pub fn stt_timeout(seconds: f64) -> Duration {
    if seconds.is_nan() || seconds <= 0.0 {
        return Duration::from_secs(120);
    }
    secs((25.0 + seconds * 0.5).min(120.0))
}

static SPECIAL_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<\|[^|>]*\|>").unwrap());
// Sound-event annotations like "[pause]", "[typing sound]", "[rustling noise]", not glued to a word.
static EVENT_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[a-z][a-z _-]{1,40}\]").unwrap());
// Python's `\s` also counts the ASCII separators 0x1c-0x1f.
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s\x1c-\x1f]+").unwrap());
static SPACE_BEFORE_PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+([.,!?;:])").unwrap());

/// Drop model control tokens (fish-audio's `<|speaker:0|>`) and sound-event tags (`[pause]`) so
/// only spoken words get pasted.
pub fn clean(text: &str) -> String {
    let text = strip_event_tags(&SPECIAL_TOKEN.replace_all(text, " "));
    let text = WHITESPACE.replace_all(&text, " ");
    SPACE_BEFORE_PUNCTUATION.replace_all(&text, "$1").trim().to_string()
}

/// Replace sound-event annotations like "[pause]" or "[typing sound]" with a space.
pub fn strip_event_tags(text: &str) -> String {
    // The Python pattern has a look-behind for a word character; here a match that follows
    // one is kept. Matches never overlap a rejected one (each starts at its own "["), so
    // continuing after it finds the same matches.
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for m in EVENT_TAG.find_iter(text) {
        let glued = text[..m.start()].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
        if !glued {
            out.push_str(&text[last..m.start()]);
            out.push(' ');
            last = m.end();
        }
    }
    out.push_str(&text[last..]);
    out
}

// Python-flavoured conversions for JSON values, so odd answers are treated as the Python version did.

/// Python truthiness.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(v)`; containers come out as JSON rather than Python reprs.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        v => v.to_string(),
    }
}

fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
        Value::Null => "NoneType",
        _ => "value",
    }
}

/// Finite `float(v)`.
fn py_float(v: &Value) -> Result<f64, String> {
    let f = match v {
        Value::Number(n) => n.as_f64().ok_or_else(|| "float too large".to_string())?,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::String(s) => {
            s.trim().parse().map_err(|_| format!("could not convert string to float: {}", py_repr(s)))?
        }
        v => return Err(format!("float() argument must be a string or a real number, not '{}'", py_type(v))),
    };
    if !f.is_finite() {
        return Err(format!("non-finite float: {f}"));
    }
    Ok(f)
}

/// `int(v)`: floats are truncated, strings must be whole numbers.
fn py_int(v: &Value) -> Result<i64, String> {
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.abs() < i64::MAX as f64).map(|f| f as i64))
            .ok_or_else(|| "int too large".to_string()),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::String(s) => {
            s.trim().parse().map_err(|_| format!("invalid literal for int() with base 10: {}", py_repr(s)))
        }
        v => {
            Err(format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type(v)))
        }
    }
}

/// A finite JSON number, or a string holding one (never a boolean).
fn number(v: &Value) -> Option<f64> {
    if v.is_boolean() {
        return None;
    }
    py_float(v).ok()
}

/// Python's `str.strip()`.
pub(crate) fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

pub(crate) fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// A duration from seconds; negative or NaN counts as zero.
pub(crate) fn secs(s: f64) -> Duration {
    Duration::try_from_secs_f64(s).unwrap_or(Duration::ZERO)
}

fn usage_of(body: &Value) -> Usage {
    body.get("usage").and_then(Value::as_object).cloned().unwrap_or_default()
}

/// Fakes shared by the tests of this module and of `cleanup`.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::Mutex;

    use super::*;

    type Handler = Box<dyn Fn(&Request) -> Result<Response, HttpError> + Send + Sync>;

    /// Answers every request with `handler` and remembers what it was asked.
    pub struct FakeHttp {
        handler: Handler,
        pub seen: Mutex<Vec<Request>>,
    }

    impl FakeHttp {
        pub fn new(handler: impl Fn(&Request) -> Result<Response, HttpError> + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(FakeHttp { handler: Box::new(handler), seen: Mutex::new(vec![]) })
        }

        /// The given answers one after the other.
        pub fn script(answers: Vec<Result<Response, HttpError>>) -> Arc<Self> {
            let answers = Mutex::new(answers.into_iter());
            Self::new(move |_| answers.lock().unwrap().next().expect("more requests than answers"))
        }

        pub fn requests(&self) -> Vec<Request> {
            self.seen.lock().unwrap().clone()
        }

        /// The JSON bodies sent so far.
        pub fn bodies(&self) -> Vec<Value> {
            self.requests()
                .into_iter()
                .map(|r| match r.body {
                    Body::Json(v) => v,
                    other => panic!("not a JSON body: {other:?}"),
                })
                .collect()
        }
    }

    impl Http for FakeHttp {
        fn send(&self, request: &Request) -> Result<Response, HttpError> {
            self.seen.lock().unwrap().push(request.clone());
            (self.handler)(request)
        }
    }

    pub fn reply(status: u16, body: Value) -> Result<Response, HttpError> {
        Ok(Response { status, headers: vec![], body: body.to_string().into_bytes() })
    }

    pub fn reply_text(status: u16, headers: &[(&str, &str)], body: &str) -> Result<Response, HttpError> {
        let headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Ok(Response { status, headers, body: body.as_bytes().to_vec() })
    }

    pub fn error_reply(status: u16, message: &str) -> Result<Response, HttpError> {
        reply(status, json!({"error": {"message": message}}))
    }

    /// An `Api` with the key "k" whose retry pauses are recorded instead of waited for.
    pub fn api(http: Arc<FakeHttp>) -> (Api, Arc<Mutex<Vec<Duration>>>) {
        let pauses = Arc::new(Mutex::new(vec![]));
        let log = pauses.clone();
        let api = Api {
            http,
            key: Arc::new(|| Some("k".to_string())),
            sleep: Arc::new(move |d| log.lock().unwrap().push(d)),
        };
        (api, pauses)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use super::fake::*;
    use super::*;

    fn stt(model: &str) -> SttRequest {
        SttRequest {
            model: model.into(),
            audio_format: "wav".into(),
            language: None,
            keyterms: vec![],
            prompt: None,
            data_policy: "zdr".into(),
            timeout: Duration::from_secs(30),
        }
    }

    fn object(v: Value) -> Usage {
        v.as_object().unwrap().clone()
    }

    fn fields(req: &Request) -> (Vec<(String, String)>, FilePart) {
        match &req.body {
            Body::Multipart { fields, file } => (fields.clone(), file.clone()),
            other => panic!("not multipart: {other:?}"),
        }
    }

    fn field<'a>(fields: &'a [(String, String)], name: &str) -> Vec<&'a str> {
        fields.iter().filter(|(k, _)| k == name).map(|(_, v)| v.as_str()).collect()
    }

    // ------------------------------------------------------------ transcription

    #[test]
    fn transcription_request_body() {
        let http = FakeHttp::new(|_| reply(200, json!({"text": "hei", "usage": {"cost": 0.001}, "provider": "Groq"})));
        let (api, _) = api(http.clone());
        let req = SttRequest {
            audio_format: "flac".into(),
            language: Some("fi".into()),
            keyterms: vec!["Acme".into(), "Örebro".into()],
            prompt: Some("a meeting".into()),
            ..stt("openai/whisper-large-v3-turbo@groq")
        };
        let t = api.transcribe(b"WAV", &req).unwrap();
        assert_eq!((t.text.as_str(), t.provider.as_deref(), t.keyterms_dropped), ("hei", Some("Groq"), false));
        assert_eq!(t.usage, object(json!({"cost": 0.001})));
        assert_eq!(t.cost(), Some(0.001));
        assert_eq!(
            http.bodies(),
            vec![json!({
                "model": "openai/whisper-large-v3-turbo",
                "input_audio": {"data": "V0FW", "format": "flac"},
                "language": "fi",
                "provider": {"order": ["groq"], "allow_fallbacks": false, "zdr": true},
                "keyterms": ["Acme", "Örebro"],
                "prompt": "a meeting",
            })]
        );
        let sent = &http.requests()[0];
        assert_eq!(
            (sent.method, sent.url.as_str()),
            (Method::Post, "https://openrouter.ai/api/v1/audio/transcriptions")
        );
        assert_eq!(
            sent.headers,
            vec![
                ("Authorization".to_string(), "Bearer k".to_string()),
                ("X-Title".to_string(), "whisperer".to_string())
            ]
        );
        assert_eq!(sent.timeout, Duration::from_secs(30));
    }

    #[test]
    fn transcription_body_is_minimal_and_follows_the_data_policy() {
        let http = FakeHttp::new(|_| reply(200, json!({"text": "hei"})));
        let (api, _) = api(http.clone());
        for (policy, provider) in
            [("any", None), ("deny", Some(json!({"data_collection": "deny"}))), ("zdr", Some(json!({"zdr": true})))]
        {
            let req = SttRequest { data_policy: policy.into(), language: Some(String::new()), ..stt("m") };
            api.transcribe(b"", &req).unwrap();
            let mut expected = json!({"model": "m", "input_audio": {"data": "", "format": "wav"}});
            if let Some(p) = provider {
                expected["provider"] = p;
            }
            assert_eq!(http.bodies().last(), Some(&expected));
        }
    }

    #[test]
    fn a_typo_in_the_data_policy_sends_nothing() {
        let http = FakeHttp::new(|_| panic!("must not send"));
        let (api, _) = api(http);
        let req = SttRequest { data_policy: "zrd".into(), ..stt("m") };
        let e = api.transcribe(b"", &req).unwrap_err();
        assert_eq!(e.message, "data_policy must be one of zdr, deny, any, not 'zrd'");
    }

    #[test]
    fn no_key_is_reported_before_anything_is_sent() {
        let http = FakeHttp::new(|_| panic!("must not send"));
        let api = Api { key: Arc::new(|| None), ..api(http).0 };
        assert_eq!(
            api.transcribe(b"", &stt("m")).unwrap_err().message,
            "no OpenRouter API key: run `whisperer key set`"
        );
        let api = Api { key: Arc::new(|| Some(String::new())), ..api };
        assert!(api.chat(&chat_request("m")).is_err());
    }

    #[test]
    fn rejected_key_terms_are_retried_without_them() {
        let http = FakeHttp::script(vec![error_reply(400, "bad keyterms"), reply(200, json!({"text": "hei"}))]);
        let (api, _) = api(http.clone());
        let req = SttRequest { keyterms: vec!["Acme".into()], prompt: Some("p".into()), ..stt("m") };
        let t = api.transcribe(b"", &req).unwrap();
        assert!(t.keyterms_dropped);
        let bodies = http.bodies();
        assert!(bodies[0].get("keyterms").is_some() && bodies[0].get("prompt").is_some());
        assert!(bodies[1].get("keyterms").is_none() && bodies[1].get("prompt").is_none());
    }

    #[test]
    fn a_400_without_hints_is_final_and_other_failures_are_not_retried() {
        let (api, _) = api(FakeHttp::script(vec![error_reply(400, "nope")]));
        let e = api.transcribe(b"", &stt("m")).unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (Some(400), "HTTP 400: nope"));

        // Hints don't change that for other statuses; the script has one answer, so a second request would panic.
        let (api, _) = super::fake::api(FakeHttp::script(vec![error_reply(402, "no credit")]));
        let req = SttRequest { keyterms: vec!["Acme".into()], ..stt("m") };
        let e = api.transcribe(b"", &req).unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (Some(402), "HTTP 402: no credit"));
    }

    #[test]
    fn data_policy_errors_keep_openrouter_reason() {
        let msg = "No endpoints found matching your data policy (Zero data retention). Configure: https://openrouter.ai/settings/privacy";
        for policy in ["zdr", "deny", "any"] {
            let http = FakeHttp::script(vec![error_reply(404, msg)]);
            let (api, _) = api(http);
            let e = api.transcribe(b"", &SttRequest { data_policy: policy.into(), ..stt("m") }).unwrap_err();
            assert_eq!(e.status, Some(404));
            assert!(
                e.message.contains(msg) && e.message.contains(&format!("data_policy = \"{policy}\"")),
                "{}",
                e.message
            );
        }
        assert_eq!(explain("rate limited", "zdr"), "rate limited");
    }

    #[test]
    fn odd_answers_are_errors_not_panics() {
        let long = "é".repeat(600);
        for (resp, expected) in [
            (reply(200, json!({"nope": 1})), "unexpected response: {\"nope\":1}".to_string()),
            (reply(200, json!({"text": null})), "unexpected response: {\"text\":null}".into()),
            (reply_text(200, &[], "<html>"), "unexpected response: <html>".into()),
            (reply_text(500, &[], &long), format!("HTTP 500: {}", "é".repeat(500))),
            (reply(502, json!({"error": "plain string"})), "HTTP 502: {\"error\":\"plain string\"}".into()),
            (reply(402, json!({"error": {"message": ""}})), "HTTP 402: {\"error\":{\"message\":\"\"}}".into()),
            (reply(401, json!({"error": {"message": 12}})), "HTTP 401: 12".into()),
            (Err(HttpError::Timeout), "request failed: timed out".into()),
            (Err(HttpError::Other("dns".into())), "request failed: dns".into()),
        ] {
            let (api, _) = api(FakeHttp::script(vec![resp; 3]));
            assert_eq!(api.transcribe(b"", &stt("m")).unwrap_err().message, expected);
        }
    }

    #[test]
    fn transcripts_are_cleaned_of_control_tokens() {
        let http = FakeHttp::new(|_| reply(200, json!({"text": "<|speaker:0|> hei [pause] maailma .", "provider": 3})));
        let t = api(http).0.transcribe(b"", &stt("m")).unwrap();
        assert_eq!((t.text.as_str(), t.provider, t.usage), ("hei maailma.", None, Usage::new()));
    }

    // ------------------------------------------------------------ retries

    fn post(timeout: Duration) -> Request {
        Request {
            method: Method::Post,
            url: "https://x".into(),
            query: vec![],
            headers: vec![],
            body: Body::None,
            timeout,
        }
    }

    #[test]
    fn busy_answers_are_retried_with_growing_pauses() {
        let busy = || reply_text(503, &[], "");
        let http = FakeHttp::script(vec![busy(), busy(), reply(200, json!({}))]);
        let (api, pauses) = api(http.clone());
        assert_eq!(api.post_with_retry(post(Duration::from_secs(9)), 2, None).unwrap().status, 200);
        assert_eq!(*pauses.lock().unwrap(), vec![Duration::from_secs_f64(0.6), Duration::from_secs_f64(1.2)]);
        assert!(http.requests().iter().all(|r| r.timeout == Duration::from_secs(9)));

        // Out of retries: the last response comes back as it is.
        let http = FakeHttp::script(vec![busy(), reply_text(429, &[], "")]);
        let (api, _) = super::fake::api(http);
        assert_eq!(api.post_with_retry(post(Duration::from_secs(9)), 1, None).unwrap().status, 429);
        // Other statuses and transport errors are final at once.
        for answer in [reply_text(500, &[], ""), reply_text(404, &[], ""), Err(HttpError::Timeout)] {
            let (api, pauses) = super::fake::api(FakeHttp::script(vec![answer]));
            let _ = api.post_with_retry(post(Duration::from_secs(9)), 5, None);
            assert!(pauses.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn retry_after_is_honoured_up_to_five_seconds() {
        let after = |v: &str| reply_text(429, &[("Retry-After", v)], "");
        let pause = |header: &str| {
            let http = FakeHttp::script(vec![after(header), reply(200, json!({}))]);
            let (api, pauses) = api(http);
            api.post_with_retry(post(Duration::from_secs(9)), 1, None).unwrap();
            pauses.lock().unwrap()[0].as_secs_f64()
        };
        assert_eq!(pause("2"), 2.0);
        assert_eq!(pause(" 1.5 "), 1.5);
        assert_eq!(pause("120"), 5.0);
        assert_eq!(pause("0.1"), 0.6);
        assert_eq!(pause("soon"), 0.6);
        assert_eq!(pause("nan"), 0.6);
        assert_eq!(pause("-3"), 0.6);
        assert_eq!(pause("inf"), 5.0);
    }

    #[test]
    fn retries_stop_at_the_deadline() {
        let busy = || reply_text(503, &[], "");
        let http = FakeHttp::script(vec![busy(), busy()]);
        let (api, pauses) = api(http.clone());
        let deadline = Instant::now() + Duration::from_millis(500);
        let resp = api.post_with_retry(post(Duration::from_secs(10)), 5, Some(deadline)).unwrap();
        // A 0.6 s pause would overshoot the deadline, so the first answer is final.
        assert_eq!(resp.status, 503);
        assert!(pauses.lock().unwrap().is_empty());
        let requests = http.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].timeout <= Duration::from_millis(500));
    }

    #[test]
    fn a_passed_deadline_is_a_timeout_and_a_long_one_leaves_the_timeout_alone() {
        let http = FakeHttp::new(|_| panic!("must not send"));
        let (api, _) = api(http);
        let passed = Instant::now() - Duration::from_millis(1);
        assert_eq!(
            api.post_with_retry(post(Duration::from_secs(10)), 1, Some(passed)).unwrap_err(),
            HttpError::Timeout
        );

        let http = FakeHttp::script(vec![reply(200, json!({}))]);
        let (api, _) = super::fake::api(http.clone());
        let far = Instant::now() + Duration::from_secs(3600);
        api.post_with_retry(post(Duration::from_secs(10)), 1, Some(far)).unwrap();
        assert_eq!(http.requests()[0].timeout, Duration::from_secs(10));
    }

    // ------------------------------------------------------------ chat

    fn chat_request(model: &str) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            system: "sys".into(),
            user: "usr".into(),
            data_policy: "zdr".into(),
            reasoning: None,
            preferences: None,
            timeout: Duration::from_secs(60),
        }
    }

    fn chat_ok(content: &str) -> Result<Response, HttpError> {
        reply(200, json!({"choices": [{"message": {"content": content}}], "usage": {"cost": 0.5}}))
    }

    #[test]
    fn chat_request_body_and_reply() {
        let http = FakeHttp::new(|_| chat_ok("hi"));
        let (api, _) = api(http.clone());
        let req = ChatRequest { reasoning: Some("low".into()), ..chat_request("m") };
        let (text, usage) = api.chat(&req).unwrap();
        assert_eq!((text.as_str(), usage), ("hi", object(json!({"cost": 0.5}))));
        assert_eq!(
            http.bodies(),
            vec![json!({
                "model": "m",
                "messages": [{"role": "system", "content": "sys"}, {"role": "user", "content": "usr"}],
                "provider": {"zdr": true},
                "reasoning": {"effort": "low", "exclude": true},
            })]
        );
        assert_eq!(http.requests()[0].url, "https://openrouter.ai/api/v1/chat/completions");
        assert_eq!(http.requests()[0].timeout, Duration::from_secs(60));
    }

    #[test]
    fn chat_routing_yields_to_a_pinned_provider() {
        let http = FakeHttp::new(|_| chat_ok("hi"));
        let (api, _) = api(http.clone());
        let prefs = object(json!({"sort": "price"}));
        let req = ChatRequest { preferences: Some(prefs.clone()), data_policy: "deny".into(), ..chat_request("m") };
        api.chat(&req).unwrap();
        let pinned = ChatRequest { preferences: Some(prefs), data_policy: "any".into(), ..chat_request("m@groq") };
        api.chat(&pinned).unwrap();
        let bodies = http.bodies();
        assert_eq!(bodies[0]["provider"], json!({"sort": "price", "data_collection": "deny"}));
        assert_eq!(bodies[1]["provider"], json!({"order": ["groq"], "allow_fallbacks": false}));
        assert_eq!(bodies[1]["model"], "m");
    }

    #[test]
    fn chat_thinking_off_falls_back_when_the_model_must_think() {
        let http = FakeHttp::script(vec![error_reply(400, "Reasoning is mandatory"), chat_ok("hi")]);
        let (api, _) = api(http.clone());
        let req = ChatRequest { reasoning: Some("off".into()), ..chat_request("m") };
        assert_eq!(api.chat(&req).unwrap().0, "hi");
        let bodies = http.bodies();
        assert_eq!(bodies[0]["reasoning"], json!({"enabled": false}));
        assert!(bodies[1].get("reasoning").is_none());

        // A 400 about something else is an error.
        let (api, _) = super::fake::api(FakeHttp::script(vec![error_reply(400, "bad model")]));
        assert_eq!(api.chat(&req).unwrap_err().message, "HTTP 400: bad model");
    }

    #[test]
    fn chat_without_content_is_an_error() {
        for body in [json!({"choices": []}), json!({"choices": [{"message": {"content": null}}]}), json!([1])] {
            let (api, _) = api(FakeHttp::script(vec![reply(200, body)]));
            assert!(api.chat(&chat_request("m")).unwrap_err().message.starts_with("unexpected response: "));
        }
    }

    // ------------------------------------------------------------ diarization

    fn diarize_ok(segments: Value) -> Result<Response, HttpError> {
        reply(200, json!({"segments": segments, "usage": {"cost": 0.001}}))
    }

    #[test]
    fn diarized_request_shape_and_segments() {
        let http = FakeHttp::new(|_| {
            diarize_ok(json!([
                {"start": 0, "end": 1.2, "speaker": 1, "text": " hi [pause] "},
                {"start": 1.2, "end": 2, "speaker": 2, "text": "  "},
                {"start": "2.5", "end": 3.0, "speaker": 2.0, "text": "there"},
                {"text": "no numbers"},
            ]))
        });
        let (api, _) = api(http.clone());
        let req = DiarizeRequest {
            language: Some("fi".into()),
            keyterms: vec!["Acme".into(), "Örebro".into()],
            ..DiarizeRequest::new("microsoft/mai-transcribe-2.5@azure", "zdr")
        };
        let res = api.transcribe_diarized(b"fLaC", &req).unwrap();
        let seg = |start, end, speaker, text: &str| Segment { start, end, speaker, text: text.into() };
        assert_eq!(
            res.segments,
            vec![seg(0.0, 1.2, 1, "hi"), seg(2.5, 3.0, 2, "there"), seg(0.0, 0.0, 0, "no numbers")]
        );
        assert_eq!((res.usage, res.keyterms_dropped), (object(json!({"cost": 0.001})), false));

        let sent = &http.requests()[0];
        let (fields, file) = fields(sent);
        let pairs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            pairs,
            vec![
                ("model", "microsoft/mai-transcribe-2.5"),
                ("response_format", "verbose_json"),
                ("diarize", "true"),
                ("language", "fi"),
                ("provider", r#"{"order":["azure"],"allow_fallbacks":false,"zdr":true}"#),
                ("keyterms", "Acme"),
                ("keyterms", "Örebro"),
            ]
        );
        assert_eq!(
            file,
            FilePart {
                field: "file".into(),
                filename: "audio.flac".into(),
                mime: "audio/flac".into(),
                data: b"fLaC".to_vec()
            }
        );
        assert_eq!(sent.timeout, Duration::from_secs(180));
        assert_eq!(sent.headers[0].1, "Bearer k");
    }

    #[test]
    fn diarized_file_part_follows_the_audio_format() {
        let http = FakeHttp::new(|_| diarize_ok(json!([])));
        let (api, _) = api(http.clone());
        for (format, filename, mime) in [
            ("flac", "audio.flac", "audio/flac"),
            ("wav", "audio.wav", "audio/wav"),
            ("opus", "audio.ogg", "audio/ogg"),
            ("vorbis", "audio.ogg", "audio/ogg"),
            ("mp3", "audio.wav", "audio/wav"),
        ] {
            let req = DiarizeRequest { audio_format: format.into(), ..DiarizeRequest::new("m", "any") };
            api.transcribe_diarized(b"x", &req).unwrap();
            let (fields, file) = fields(http.requests().last().unwrap());
            assert_eq!((file.filename.as_str(), file.mime.as_str()), (filename, mime), "{format}");
            assert!(field(&fields, "provider").is_empty() && field(&fields, "language").is_empty());
        }
    }

    #[test]
    fn diarized_key_terms_are_dropped_after_a_400_and_only_then() {
        let http = FakeHttp::script(vec![error_reply(400, "bad keyterms"), diarize_ok(json!([]))]);
        let (api, _) = api(http.clone());
        let req = DiarizeRequest { keyterms: vec!["Acme".into()], ..DiarizeRequest::new("m", "zdr") };
        assert!(api.transcribe_diarized(b"x", &req).unwrap().keyterms_dropped);
        let sent = http.requests();
        assert_eq!(field(&fields(&sent[0]).0, "keyterms"), vec!["Acme"]);
        assert!(field(&fields(&sent[1]).0, "keyterms").is_empty());

        let http = FakeHttp::script(vec![error_reply(400, "bad")]);
        let (api, _) = super::fake::api(http.clone());
        let e = api.transcribe_diarized(b"x", &DiarizeRequest::new("m", "zdr")).unwrap_err();
        assert_eq!((e.status, http.requests().len()), (Some(400), 1));

        let (api, _) = super::fake::api(FakeHttp::script(vec![error_reply(402, "no credit")]));
        let e = api.transcribe_diarized(b"x", &req).unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (Some(402), "HTTP 402: no credit"));
    }

    #[test]
    fn malformed_diarized_segments_are_errors() {
        for seg in [
            json!({"start": "abc", "end": 1, "speaker": 0, "text": "hi"}),
            json!({"start": "NaN", "end": 1, "speaker": 0, "text": "hi"}),
            json!({"start": 0, "end": "inf", "speaker": 0, "text": "hi"}),
            json!({"start": "-inf", "end": 1, "speaker": 0, "text": "hi"}),
            json!({"start": 0, "end": 1, "speaker": "spk_a", "text": "hi"}),
            json!({"start": 0, "end": [1], "speaker": 0, "text": "hi"}),
            json!("not a dict"),
            json!(7),
        ] {
            let (api, _) = api(FakeHttp::script(vec![diarize_ok(json!([seg]))]));
            let e = api.transcribe_diarized(b"x", &DiarizeRequest::new("m", "zdr")).unwrap_err();
            assert!(e.message.starts_with("malformed segment in response"), "{}", e.message);
        }
        for segments in [json!("not a list"), json!({"0": {"text": "hi"}}), json!(42)] {
            let (api, _) = api(FakeHttp::script(vec![diarize_ok(segments)]));
            let e = api.transcribe_diarized(b"x", &DiarizeRequest::new("m", "zdr")).unwrap_err();
            assert!(e.message.starts_with("malformed segments in response"), "{}", e.message);
        }
        // An empty text is skipped before its numbers are looked at.
        let (api, _) = api(FakeHttp::script(vec![diarize_ok(json!([{"start": "abc", "text": ""}]))]));
        assert!(api.transcribe_diarized(b"x", &DiarizeRequest::new("m", "zdr")).unwrap().segments.is_empty());
        let (api, _) = super::fake::api(FakeHttp::script(vec![reply(200, json!([]))]));
        assert!(api.transcribe_diarized(b"x", &DiarizeRequest::new("m", "zdr")).is_err());
    }

    // ------------------------------------------------------------ ZDR endpoint checks

    fn zdr_api(rows: Value) -> (Api, Arc<FakeHttp>) {
        let http = FakeHttp::new(move |_| reply(200, json!({"data": rows})));
        (api(http.clone()).0, http)
    }

    #[test]
    fn meeting_model_problem_checks_diarization_under_zdr_only() {
        let (api, http) = zdr_api(json!([{"model_id": "m", "supports_diarization": false}]));
        assert_eq!(
            api.meeting_model_problem("m", "zdr").as_deref(),
            Some("m has no zero-data-retention endpoint that supports diarization (data_policy = zdr)")
        );
        assert_eq!(
            api.meeting_model_problem("other", "zdr").as_deref(),
            Some(
                "other has no zero-data-retention endpoint (data_policy = zdr); pick another meeting_model or relax data_policy"
            )
        );
        let asked = http.requests();
        assert_eq!(
            (asked[0].method, asked[0].url.as_str()),
            (Method::Get, "https://openrouter.ai/api/v1/endpoints/zdr")
        );
        assert_eq!(asked[0].headers, vec![("Authorization".to_string(), "Bearer k".to_string())]);
        assert_eq!(asked[0].timeout, Duration::from_secs(15));
        let before = asked.len();
        assert_eq!((api.meeting_model_problem("m", "deny"), api.meeting_model_problem("m", "any")), (None, None));
        assert_eq!(http.requests().len(), before);

        let (api, _) = zdr_api(json!([{"model_id": "m", "supports_diarization": true}]));
        assert_eq!(api.meeting_model_problem("m", "zdr"), None);
    }

    #[test]
    fn a_pinned_provider_must_diarize() {
        let (api, _) = zdr_api(json!([
            {"model_id": "m", "provider_name": "Alpha", "tag": "alpha", "supports_diarization": false},
            {"model_id": "m", "provider_name": "Beta", "tag": "beta/us", "supports_diarization": true},
        ]));
        assert_eq!(
            api.meeting_model_problem("m@ALPHA", "zdr").as_deref(),
            Some("m@ALPHA has no zero-data-retention endpoint that supports diarization (data_policy = zdr)")
        );
        for ok in ["m@beta", "m@Beta", "m"] {
            assert_eq!(api.meeting_model_problem(ok, "zdr"), None, "{ok}");
        }
        assert!(api.meeting_model_problem("m@gamma", "zdr").is_some());
    }

    #[test]
    fn model_checks_never_block_on_a_metadata_failure() {
        for answer in [
            Err(HttpError::Other("down".into())),
            reply_text(500, &[], ""),
            reply_text(200, &[], "nope"),
            reply(200, json!([])),
        ] {
            let (api, _) = api(FakeHttp::script(vec![answer.clone(), answer]));
            assert_eq!(api.meeting_model_problem("m", "zdr"), None);
            assert_eq!(api.summary_model_warning("m", "zdr"), None);
        }
        // No `data` at all is an empty list: the model is not among the endpoints.
        let (api, _) = super::fake::api(FakeHttp::script(vec![reply(200, json!({}))]));
        assert!(api.summary_model_warning("m", "zdr").is_some());
    }

    #[test]
    fn summary_model_warning_looks_for_a_zdr_endpoint() {
        let (api, _) = zdr_api(json!([{"model_id": "a/b"}]));
        assert_eq!(api.summary_model_warning("a/b@prov", "zdr"), None);
        assert_eq!(api.summary_model_warning("a/b:nitro", "zdr"), None);
        assert_eq!(api.summary_model_warning("a/b:floor@prov", "zdr"), None);
        let msg = api.summary_model_warning("c/d", "zdr").unwrap();
        assert!(msg.starts_with("warning: c/d has no zero-data-retention endpoint (data_policy = zdr)"), "{msg}");
        assert!(api.summary_model_warning("c/d:nitro", "zdr").is_some());
        assert_eq!((api.summary_model_warning("c/d", "deny"), api.summary_model_warning("c/d", "any")), (None, None));
    }

    #[test]
    fn variant_suffixes_match_zdr_endpoints_and_stay_in_requests() {
        let (api, _) = zdr_api(json!([
            {"model_id": "m/a", "provider_name": "Beta", "tag": "beta/us", "supports_diarization": true},
            {"model_id": "m/b", "supports_diarization": false},
        ]));
        assert_eq!(api.meeting_model_problem("m/a:nitro", "zdr"), None);
        assert_eq!(api.meeting_model_problem("m/a:floor@beta", "zdr"), None);
        assert!(api.meeting_model_problem("m/b:nitro", "zdr").is_some());
        assert!(api.meeting_model_problem("m/missing:nitro", "zdr").is_some());

        // The outgoing request still carries the `:nitro` / `:floor` suffix.
        let http = FakeHttp::new(|_| chat_ok("hi"));
        let (chat_api, _) = super::fake::api(http.clone());
        chat_api.chat(&chat_request("a/b:nitro@groq")).unwrap();
        assert_eq!(http.bodies()[0]["model"], "a/b:nitro");
    }

    // ------------------------------------------------------------ helpers

    #[test]
    fn split_provider_pins_at_the_first_at_sign() {
        assert_eq!(split_provider("openai/gpt-oss-20b@groq"), ("openai/gpt-oss-20b", Some("groq")));
        assert_eq!(split_provider("a/b"), ("a/b", None));
        assert_eq!(split_provider("a/b@"), ("a/b", None));
        assert_eq!(split_provider("a@b@c"), ("a", Some("b@c")));
    }

    #[test]
    fn provider_body_merges_pin_preferences_and_policy() {
        let prefs = object(json!({"sort": "price"}));
        let body = |pin, prefs: Option<&Usage>, policy| provider_body(pin, prefs, policy).unwrap().map(Value::Object);
        assert_eq!(body(None, None, "any"), None);
        assert_eq!(body(None, None, "zdr"), Some(json!({"zdr": true})));
        assert_eq!(body(None, Some(&prefs), "deny"), Some(json!({"sort": "price", "data_collection": "deny"})));
        assert_eq!(body(None, Some(&prefs), "any"), Some(json!({"sort": "price"})));
        // A pin replaces the preferences.
        assert_eq!(
            body(Some("groq"), Some(&prefs), "zdr"),
            Some(json!({"order": ["groq"], "allow_fallbacks": false, "zdr": true}))
        );
        assert!(provider_body(None, None, "ZDR").is_err());
    }

    #[test]
    fn usage_cost_includes_the_byok_upstream_charge() {
        let cost = |u: Value| usage_cost(&object(u));
        assert_eq!(cost(json!({"cost": 0.0001})), Some(0.0001));
        assert_eq!(cost(json!({})), None);
        assert_eq!(cost(json!({"cost": null})), None);
        assert_eq!(cost(json!({"cost": "0.5"})), Some(0.5));
        assert_eq!(cost(json!({"cost": "free"})), None);
        assert_eq!(cost(json!({"cost": "NaN"})), None);
        assert_eq!(cost(json!({"cost": "inf"})), None);
        assert_eq!(cost(json!({"cost": "-inf"})), None);
        assert_eq!(cost(json!({"cost": true})), None);
        assert_eq!(cost(json!({"cost": false})), None);
        assert_eq!(
            cost(json!({"cost": 0, "is_byok": true, "cost_details": {"upstream_inference_cost": "NaN"}})),
            Some(0.0)
        );
        assert_eq!(
            cost(json!({"cost": 0, "is_byok": true, "cost_details": {"upstream_inference_cost": true}})),
            Some(0.0)
        );
        assert_eq!(
            cost(json!({"cost": 0, "is_byok": true, "cost_details": {"upstream_inference_cost": 4.79e-05}})),
            Some(4.79e-05)
        );
        assert_eq!(
            cost(json!({"cost": 0.000002, "is_byok": false, "cost_details": {"upstream_inference_cost": 4.79e-05}})),
            Some(0.000002)
        );
        assert_eq!(cost(json!({"cost": 1, "is_byok": true, "cost_details": null})), Some(1.0));
        assert_eq!(
            cost(json!({"cost": 1, "is_byok": true, "cost_details": {"upstream_inference_cost": null}})),
            Some(1.0)
        );
    }

    #[test]
    fn stt_timeout_scales_with_the_clip() {
        let s = |x| stt_timeout(x).as_secs_f64();
        assert_eq!((s(0.0), s(-1.0), s(f64::NAN)), (120.0, 120.0, 120.0));
        assert_eq!((s(10.0), s(60.0), s(190.0), s(1e9)), (30.0, 55.0, 120.0, 120.0));
    }

    #[test]
    fn clean_drops_control_tokens_and_sound_events() {
        for (raw, cleaned) in [
            ("hello [pause] world , ok", "hello world, ok"),
            ("<|speaker:0|> hi <|en|>", "hi"),
            ("a [typing sound] b [rustling noise]!", "a b!"),
            ("foo[pause] bar", "foo[pause] bar"), // glued to a word: not an event
            ("é[pause]x _[pause]", "é[pause]x _[pause]"),
            ("[Pause] [a] [ab] [1 2]", "[Pause] [a] [1 2]"),
            ("[pause][pause] hi", "hi"),
            ("日本 [pause] 語", "日本 語"),
            ("a\u{a0}\u{2003}b \u{1c}c", "a b c"),
            ("wait ... ; what ?", "wait...; what?"),
        ] {
            assert_eq!(clean(raw), cleaned, "{raw:?}");
        }
        // At most 41 letters between the brackets.
        let long = format!("[{}]", "a".repeat(42));
        assert_eq!(clean(&format!("x [{}] {long}", "a".repeat(41))), format!("x {long}"));
        assert_eq!(strip_event_tags("a [pause] b"), "a   b");
    }

    // ------------------------------------------------------------ UreqHttp, against a local server

    struct Seen {
        head: String,
        body: Vec<u8>,
    }

    struct Server {
        url: String,
        seen: Arc<Mutex<Vec<Seen>>>,
        connections: Arc<AtomicUsize>,
    }

    /// A tiny HTTP/1.1 server on 127.0.0.1 that records requests and answers `respond` (None: say
    /// nothing, to provoke a timeout). One thread per connection, which stays open for more.
    fn serve(respond: impl Fn(&Seen) -> Option<String> + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let connections = Arc::new(AtomicUsize::new(0));
        let respond = Arc::new(respond);
        let (log, count) = (seen.clone(), connections.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let (log, respond) = (log.clone(), respond.clone());
                std::thread::spawn(move || connection(stream, &log, &*respond));
            }
        });
        Server { url, seen, connections }
    }

    fn connection(mut stream: TcpStream, log: &Mutex<Vec<Seen>>, respond: &dyn Fn(&Seen) -> Option<String>) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        continue;
                    }
                }
            };
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let length = head
                .lines()
                .find_map(|l| {
                    l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while buf.len() < end + 4 + length {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let seen = Seen { head, body: buf[end + 4..end + 4 + length].to_vec() };
            buf.drain(..end + 4 + length);
            let answer = respond(&seen);
            log.lock().unwrap().push(seen);
            match answer {
                Some(a) if stream.write_all(a.as_bytes()).is_ok() => {}
                _ => {
                    // Say nothing, but keep the connection until the client gives up.
                    while matches!(stream.read(&mut chunk), Ok(n) if n > 0) {}
                    return;
                }
            }
        }
    }

    fn http_reply(status: &str, headers: &str, body: &str) -> Option<String> {
        Some(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len()))
    }

    fn get(url: &str, timeout_ms: u64) -> Request {
        Request {
            method: Method::Get,
            url: url.into(),
            query: vec![],
            headers: vec![],
            body: Body::None,
            timeout: Duration::from_millis(timeout_ms),
        }
    }

    #[test]
    fn ureq_sends_json_with_headers_and_query_and_reuses_the_connection() {
        let server =
            serve(|_| http_reply("200 OK", "Content-Type: application/json\r\nX-Thing: Yes\r\n", r#"{"ok":true}"#));
        let http = UreqHttp::new();
        let request = Request {
            method: Method::Post,
            url: format!("{}/api/v1/x", server.url),
            query: vec![("q".into(), "a b&c".into())],
            headers: vec![("Authorization".into(), "Bearer k".into()), ("X-Title".into(), "whisperer".into())],
            body: Body::Json(json!({"text": "Öö"})),
            timeout: Duration::from_secs(5),
        };
        for _ in 0..3 {
            let resp = http.send(&request).unwrap();
            assert_eq!(resp.status, 200);
            assert_eq!(resp.json(), Some(json!({"ok": true})));
            assert_eq!(resp.header("x-thing"), Some("Yes"));
        }
        let seen = server.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        let head = seen[0].head.to_lowercase();
        assert!(head.starts_with("post /api/v1/x?q=a%20b%26c http/1.1"), "{head}");
        assert!(head.contains("authorization: bearer k") && head.contains("x-title: whisperer"));
        assert!(head.contains("content-type: application/json"));
        assert_eq!(serde_json::from_slice::<Value>(&seen[0].body).unwrap(), json!({"text": "Öö"}));
        assert_eq!(server.connections.load(Ordering::SeqCst), 1, "keep-alive connection was not reused");
    }

    #[test]
    fn ureq_sends_multipart_with_each_key_term_as_a_field() {
        let server = serve(|_| http_reply("200 OK", "", "{}"));
        let request = Request {
            method: Method::Post,
            url: server.url.clone(),
            query: vec![],
            headers: vec![],
            body: Body::Multipart {
                fields: vec![
                    ("model".into(), "m".into()),
                    ("keyterms".into(), "Acme".into()),
                    ("keyterms".into(), "Örebro".into()),
                ],
                file: FilePart {
                    field: "file".into(),
                    filename: "a\"b\r\n.flac".into(),
                    mime: "audio/flac".into(),
                    data: vec![0, 159, 255, 13, 10],
                },
            },
            timeout: Duration::from_secs(5),
        };
        assert_eq!(UreqHttp::new().send(&request).unwrap().status, 200);
        let seen = server.seen.lock().unwrap();
        let boundary = seen[0].head.split("boundary=").nth(1).unwrap().lines().next().unwrap().trim().to_string();
        assert!(seen[0].head.to_lowercase().contains("content-type: multipart/form-data; boundary="));
        let part = |d: &str| format!("--{boundary}\r\nContent-Disposition: form-data; {d}\r\n");
        let mut expected = Vec::new();
        for (name, value) in [("model", "m"), ("keyterms", "Acme"), ("keyterms", "Örebro")] {
            expected.extend(format!("{}\r\n{value}\r\n", part(&format!("name=\"{name}\""))).bytes());
        }
        expected.extend(part("name=\"file\"; filename=\"a%22b%0D%0A.flac\"\r\nContent-Type: audio/flac").bytes());
        expected.extend(b"\r\n");
        expected.extend([0u8, 159, 255, 13, 10]);
        expected.extend(format!("\r\n--{boundary}--\r\n").bytes());
        assert_eq!(String::from_utf8_lossy(&seen[0].body), String::from_utf8_lossy(&expected));
        assert_eq!(seen[0].body, expected);
    }

    #[test]
    fn ureq_returns_any_status_and_does_not_follow_redirects() {
        let server = serve(|s| {
            if s.head.starts_with("GET /moved") {
                http_reply("302 Found", "Location: http://127.0.0.1:1/elsewhere\r\n", "")
            } else {
                http_reply("503 Service Unavailable", "Retry-After: 2\r\n", r#"{"error":{"message":"busy"}}"#)
            }
        });
        let http = UreqHttp::new();
        let resp = http.send(&get(&format!("{}/x", server.url), 5000)).unwrap();
        assert_eq!((resp.status, resp.header("retry-after")), (503, Some("2")));
        assert_eq!(resp.text(), r#"{"error":{"message":"busy"}}"#);
        let resp = http.send(&get(&format!("{}/moved", server.url), 5000)).unwrap();
        assert_eq!((resp.status, resp.header("location")), (302, Some("http://127.0.0.1:1/elsewhere")));
        assert_eq!(server.seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn ureq_maps_a_missing_answer_to_timeout_and_a_refused_connection_to_other() {
        let server = serve(|_| None);
        let started = Instant::now();
        assert_eq!(UreqHttp::new().send(&get(&server.url, 50)).unwrap_err(), HttpError::Timeout);
        assert!(started.elapsed() < Duration::from_secs(5));

        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        assert!(matches!(UreqHttp::new().send(&get(&url, 2000)), Err(HttpError::Other(_))));
    }

    #[test]
    fn ureq_global_timeout_cuts_off_slow_trickle_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let head = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n";
            if stream.write_all(head).is_err() {
                return;
            }
            // Trickle 1 byte every 25 ms: each read is well under the 120 ms per-read timeout,
            // so only `timeout_global` can cut the response off before 2.5 s.
            for _ in 0..100 {
                if stream.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        });
        let started = Instant::now();
        let err = UreqHttp::new().send(&get(&url, 120)).unwrap_err();
        assert_eq!(err, HttpError::Timeout);
        assert!(started.elapsed() < Duration::from_millis(1000), "elapsed {:?}", started.elapsed());
        let _ = server.join();
    }

    #[test]
    fn zdr_checks_keep_free_variant_distinct_from_paid_base() {
        let http = FakeHttp::new(|_| {
            reply(
                200,
                json!({
                    "data": [
                        {"model_id": "acme/model", "provider_name": "Acme", "tag": "acme", "supports_diarization": true}
                    ]
                }),
            )
        });
        let (api, _) = api(http);
        assert!(api.summary_model_warning("acme/model:nitro", "zdr").is_none());
        assert!(api.summary_model_warning("acme/model:floor", "zdr").is_none());
        assert!(api.summary_model_warning("acme/model:free", "zdr").is_some());
        assert!(api.meeting_model_problem("acme/model:nitro", "zdr").is_none());
        assert!(api.meeting_model_problem("acme/model:floor", "zdr").is_none());
        assert!(api.meeting_model_problem("acme/model:free", "zdr").is_some());
    }
}
