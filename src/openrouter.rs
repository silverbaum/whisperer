//! Client for OpenRouter's transcription and chat endpoints.
//!
//! [`Api`] talks to the network through the [`Http`] trait, so tests answer requests themselves.
//! Code that transcribes or chats takes a `&dyn Remote` / `Arc<dyn Remote>` instead of an `Api`.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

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
    // TODO(openrouter)
}

impl UreqHttp {
    pub fn new() -> Self {
        todo!()
    }
}

impl Default for UreqHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl Http for UreqHttp {
    fn send(&self, _request: &Request) -> Result<Response, HttpError> {
        todo!()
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
        _request: Request,
        _retries: u32,
        _deadline: Option<Instant>,
    ) -> Result<Response, HttpError> {
        todo!()
    }

    /// A warning (not a block) when `model` has no ZDR endpoint under `zdr`.
    pub fn summary_model_warning(&self, _model: &str, _data_policy: &str) -> Option<String> {
        todo!()
    }

    /// Why `model` can't be used for meetings under `data_policy`, or None.
    pub fn meeting_model_problem(&self, _model: &str, _data_policy: &str) -> Option<String> {
        todo!()
    }
}

impl Remote for Api {
    fn transcribe(&self, _audio: &[u8], _req: &SttRequest) -> Result<Transcript, ApiError> {
        todo!()
    }
    fn transcribe_diarized(&self, _audio: &[u8], _req: &DiarizeRequest) -> Result<Diarized, ApiError> {
        todo!()
    }
    fn chat(&self, _req: &ChatRequest) -> Result<(String, Usage), ApiError> {
        todo!()
    }
}

// ---------------------------------------------------------------- helpers

/// "openai/gpt-oss-20b@groq" -> ("openai/gpt-oss-20b", Some("groq")). The suffix pins one
/// OpenRouter provider (no fallback to others).
pub fn split_provider(_model: &str) -> (&str, Option<&str>) {
    todo!()
}

/// The request's `provider` object, or None when there is nothing to ask for. Err on an unknown
/// data policy: never send data under a laxer policy than asked for.
pub fn provider_body(
    _pinned: Option<&str>,
    _preferences: Option<&Usage>,
    _data_policy: &str,
) -> Result<Option<Usage>, ApiError> {
    todo!()
}

/// Show the request policy alongside OpenRouter's own explanation.
pub fn explain(_message: &str, _data_policy: &str) -> String {
    todo!()
}

/// What a request really cost, BYOK upstream cost included.
pub fn usage_cost(_usage: &Usage) -> Option<f64> {
    todo!()
}

/// Request timeout scaled to clip length.
pub fn stt_timeout(_seconds: f64) -> Duration {
    todo!()
}

/// Drop model control tokens (`<|speaker:0|>`) and sound-event tags (`[pause]`).
pub fn clean(_text: &str) -> String {
    todo!()
}

/// Replace sound-event annotations like "[pause]" or "[typing sound]" with a space.
pub fn strip_event_tags(_text: &str) -> String {
    todo!()
}
