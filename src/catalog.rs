//! Model lists for the pickers: a curated shortlist with notes, plus every model OpenRouter
//! offers, fetched live and cached for a day.
//!
//! Notes on curated models come from one person's Finnish/English bench, not from any general
//! benchmark.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::cleanup::DEFAULT_CLEANUP_MODEL;
use crate::config::Config;
use crate::openrouter::{BASE_URL, Body, Http, Method, Request};
use crate::util::write_atomic;

const MAX_AGE: f64 = 24.0 * 3600.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Stt,
    Cleanup,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    /// Human-readable price, "?" if unknown.
    pub price: String,
    /// For ordering; per audio hour or per M output tokens. Infinite if unknown.
    pub sort_price: f64,
    pub note: String,
    pub curated: bool,
    pub default: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Live,
    Cache,
    /// OpenRouter unreachable.
    StaleCache,
    /// Curated only.
    Offline,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Live => "live",
            Source::Cache => "cache",
            Source::StaleCache => "stale cache",
            Source::Offline => "offline",
        }
    }
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Stt => "stt",
            Kind::Cleanup => "cleanup",
        }
    }
    fn default_model(self) -> &'static str {
        match self {
            Kind::Stt => crate::DEFAULT_MODEL,
            Kind::Cleanup => DEFAULT_CLEANUP_MODEL,
        }
    }
}

const STT: [(&str, &str); 4] = [
    ("microsoft/mai-transcribe-2.5", "accurate enough to skip cleanup (14% WER) · fast · masks profanity"),
    ("elevenlabs/scribe-v2", "most accurate (13% WER) · use when MAI doesn't answer · keeps profanity"),
    (
        "nvidia/parakeet-tdt-0.6b-v3",
        "cheap (25% WER) · English as good as Scribe, Finnish weak: use Luna cleanup · ignores key terms",
    ),
    (
        "openai/whisper-large-v3-turbo",
        "dirt cheap (25% WER) · needs cleanup · may translate mixed-language speech · ignores key terms",
    ),
];

const CLEANUP: [(&str, &str); 4] = [
    (
        "openai/gpt-6-luna",
        "25/26 · meaning 4.6/5 · ~175 tok/s · the only one that also repairs misheard Finnish · $0.09 per 1000",
    ),
    ("deepseek/deepseek-v4.1-flash-1214", "open · 26/26 · meaning 4.2/5 · ~240 tok/s · $0.045 per 1000"),
    (
        "qwen/qwen4-35b-a3b",
        "open · 23/26 · meaning 4.6/5 · fastest (~1.2 s, ~270 tok/s) · occasional missed correction · $0.045 per 1000",
    ),
    (
        "meta/muse-ember-1.1",
        "20/20 · changes English least · ~0.9 s (1.1 s long) · $0.06 per 1000 · zero data retention only via Google",
    ),
];

/// (model id, note) in display order.
pub fn curated(kind: Kind) -> &'static [(&'static str, &'static str)] {
    match kind {
        Kind::Stt => &STT,
        Kind::Cleanup => &CLEANUP,
    }
}

// ---------------------------------------------------------------- pricing

/// A price field of `pricing`: absent (or ""), a number or a string that is one, or garbage.
enum Price {
    Absent,
    Number(f64),
    Garbage,
}

fn price_field(pricing: &Value, key: &str) -> Price {
    let valid = |n: f64| {
        if n.is_finite() && n >= 0.0 { Price::Number(if n == 0.0 { 0.0 } else { n }) } else { Price::Garbage }
    };
    match &pricing[key] {
        Value::Null => Price::Absent,
        Value::String(s) if s.is_empty() => Price::Absent,
        Value::String(s) => s.trim().parse().map_or(Price::Garbage, valid),
        Value::Number(n) => n.as_f64().map_or(Price::Garbage, valid),
        _ => Price::Garbage,
    }
}

/// (prompt, completion) as numbers (unusable ones count as 0), or None when there is no usable
/// price at all (absent or unparsable), as opposed to a real 0.
fn prices(pricing: &Value) -> Option<(f64, f64)> {
    let (p, c) = (price_field(pricing, "prompt"), price_field(pricing, "completion"));
    let number = |v: &Price| if let Price::Number(n) = v { *n } else { 0.0 };
    let missing = matches!((&p, &c), (Price::Absent, Price::Absent))
        || matches!(p, Price::Garbage)
        || matches!(c, Price::Garbage);
    (!missing).then(|| (number(&p), number(&c)))
}

/// OpenRouter mixes units for STT: most models give USD per second in `prompt`, some
/// (Microsoft) give USD per hour, and a few are priced per token. Normalise to USD per hour of
/// audio where possible.
pub fn stt_price(pricing: &Value) -> (String, f64) {
    let Some((p, c)) = prices(pricing) else { return ("?".into(), f64::INFINITY) };
    if p == 0.0 && c == 0.0 {
        return ("free".into(), 0.0);
    }
    if c > 0.0 {
        // Token-priced (LLM-based transcription).
        return (format!("${:.2}/${:.2} per M tokens", p * 1e6, c * 1e6), c * 1e6);
    }
    let hourly = if p >= 0.01 { p } else { p * 3600.0 };
    (format!("${hourly:.2}/h"), hourly)
}

pub fn chat_price(pricing: &Value) -> (String, f64) {
    let Some((p, c)) = prices(pricing) else { return ("?".into(), f64::INFINITY) };
    if p == 0.0 && c == 0.0 {
        return ("free".into(), 0.0);
    }
    (format!("${:.2} in / ${:.2} out per M", p * 1e6, c * 1e6), c * 1e6)
}

// ---------------------------------------------------------------- fetching

fn usable_for_cleanup(m: &Value) -> bool {
    let has_text = |key: &str| match &m["architecture"][key] {
        Value::Array(modalities) if !modalities.is_empty() => modalities.iter().any(|x| x == "text"),
        _ => true, // not stated: assume text
    };
    has_text("input_modalities") && has_text("output_modalities") && !m["id"].as_str().unwrap_or("").ends_with(":batch")
}

fn parse(kind: Kind, raw: &[Value]) -> Vec<ModelInfo> {
    let price = if kind == Kind::Stt { stt_price } else { chat_price };
    raw.iter()
        .filter(|m| kind == Kind::Stt || usable_for_cleanup(m))
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            let (price, sort_price) = price(&m["pricing"]);
            let note = curated(kind).iter().find(|(i, _)| *i == id).map(|(_, n)| *n);
            Some(ModelInfo {
                id: id.into(),
                name: m["name"].as_str().unwrap_or("").into(),
                price,
                sort_price,
                note: note.unwrap_or("").into(),
                curated: note.is_some(),
                default: id == kind.default_model(),
            })
        })
        .collect()
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// A cache file (`{"fetched": seconds, "data": [models]}`); anything else counts as no cache.
fn read_cache(path: &std::path::Path) -> Option<(f64, Vec<Value>)> {
    let cached: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let data = cached["data"].as_array()?.clone();
    Some((cached["fetched"].as_f64().unwrap_or(0.0), data))
}

fn fetch_raw(http: &dyn Http, kind: Kind, timeout: Duration) -> Option<Vec<Value>> {
    let query = match kind {
        Kind::Stt => vec![("output_modalities".to_string(), "transcription".to_string())],
        Kind::Cleanup => vec![],
    };
    let request = Request {
        method: Method::Get,
        url: format!("{BASE_URL}/models"),
        query,
        headers: vec![],
        body: Body::None,
        timeout,
    };
    let resp = http.send(&request).ok().filter(|r| (200..300).contains(&r.status))?;
    resp.json()?["data"].as_array().cloned()
}

/// All models of a kind, plus where they came from.
pub fn fetch_models(
    config: &Config,
    http: &dyn Http,
    kind: Kind,
    refresh: bool,
    timeout: Duration,
) -> (Vec<ModelInfo>, Source) {
    let cache = config.paths.cache_dir.join(format!("models-{}.json", kind.name()));
    let cached = read_cache(&cache);
    if let Some((fetched, data)) = &cached
        && !refresh
        && now() - fetched < MAX_AGE
    {
        return (parse(kind, data), Source::Cache);
    }
    let Some(raw) = fetch_raw(http, kind, timeout) else {
        return match cached {
            Some((_, data)) => (parse(kind, &data), Source::StaleCache),
            None => {
                let offline = curated(kind).iter().map(|(id, note)| ModelInfo {
                    id: id.to_string(),
                    name: String::new(),
                    price: "?".into(),
                    sort_price: f64::INFINITY,
                    note: note.to_string(),
                    curated: true,
                    default: *id == kind.default_model(),
                });
                (offline.collect(), Source::Offline)
            }
        };
    };
    // A cache that can't be written costs only the next fetch.
    let _ = write_atomic(&cache, json!({"fetched": now(), "data": raw}).to_string().as_bytes());
    (parse(kind, &raw), Source::Live)
}

// ---------------------------------------------------------------- ordering

/// Curated models in their listed order, then the current model if it isn't curated, then
/// everything else from cheapest to most expensive.
pub fn shortlist_first(kind: Kind, models: Vec<ModelInfo>, current: Option<&str>) -> Vec<ModelInfo> {
    let by_id: HashMap<&str, &ModelInfo> = models.iter().map(|m| (m.id.as_str(), m)).collect();
    let mut order: Vec<&str> = curated(kind).iter().map(|(id, _)| *id).filter(|id| by_id.contains_key(id)).collect();
    if let Some(current) = current.filter(|c| by_id.contains_key(c) && !order.contains(c)) {
        order.push(current);
    }
    let mut rest: Vec<&ModelInfo> = models.iter().filter(|m| !order.contains(&m.id.as_str())).collect();
    rest.sort_by(|a, b| a.sort_price.total_cmp(&b.sort_price).then_with(|| a.id.cmp(&b.id)));
    order.iter().map(|id| by_id[id]).chain(rest).cloned().collect()
}

/// Models whose id or name contains every word of the query; all of them for a blank query.
pub fn search(models: &[ModelInfo], query: &str) -> Vec<ModelInfo> {
    let query = query.to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    models
        .iter()
        .filter(|m| {
            let hay = format!("{} {}", m.id, m.name).to_lowercase();
            words.iter().all(|w| hay.contains(w))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openrouter::{HttpError, Response};
    use crate::util::lock;
    use std::sync::Mutex;

    fn stt_raw() -> Vec<Value> {
        vec![
            json!({"id": "microsoft/mai-transcribe-2.5", "name": "MAI 2.5", "pricing": {"prompt": "0.1", "completion": "0"}}),
            json!({"id": "elevenlabs/scribe-v2", "name": "Scribe", "pricing": {"prompt": "0.0000611111", "completion": "0"}}),
            json!({"id": "fish-audio/transcribe-2-pro:free", "name": "Fish", "pricing": {"prompt": "0", "completion": "0"}}),
            json!({"id": "openai/gpt-4o-transcribe", "name": "4o", "pricing": {"prompt": "0.0000025", "completion": "0.00001"}}),
            json!({"id": "qwen/qwen3-asr-0.6b", "name": "Qwen ASR", "pricing": {"prompt": "0.00000333", "completion": "0"}}),
        ]
    }

    fn chat_raw() -> Vec<Value> {
        vec![
            json!({"id": "openai/gpt-6-luna", "name": "Luna", "pricing": {"prompt": "0.0000001", "completion": "0.0000005"}}),
            json!({"id": "acme/image-gen", "name": "Img", "architecture": {"input_modalities": ["text"], "output_modalities": ["image"]}, "pricing": {"prompt": "0", "completion": "0"}}),
            json!({"id": "openai/gpt-6-luna:batch", "name": "Luna batch", "pricing": {"prompt": "0", "completion": "0"}}),
            json!({"id": "acme/cheap", "name": "Cheap", "pricing": {"prompt": "0.00000001", "completion": "0.00000002"}}),
            json!({"id": "acme/vision", "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]}}),
            json!({"name": "no id"}),
        ]
    }

    /// Answers each request with the next canned result and keeps the requests.
    struct Fake {
        answers: Mutex<Vec<Result<Response, HttpError>>>,
        seen: Mutex<Vec<Request>>,
    }

    impl Fake {
        fn new(answers: Vec<Result<Response, HttpError>>) -> Self {
            Fake { answers: Mutex::new(answers.into_iter().rev().collect()), seen: Mutex::default() }
        }
        fn serving(raw: &[Value]) -> Self {
            Self::new(vec![Ok(ok(raw))])
        }
        fn offline() -> Self {
            Self::new(vec![Err(HttpError::Other("offline".into()))])
        }
        fn requests(&self) -> usize {
            lock(&self.seen).len()
        }
    }

    fn ok(raw: &[Value]) -> Response {
        Response { status: 200, headers: vec![], body: json!({"data": raw}).to_string().into_bytes() }
    }

    impl Http for Fake {
        fn send(&self, request: &Request) -> Result<Response, HttpError> {
            lock(&self.seen).push(request.clone());
            lock(&self.answers).pop().unwrap_or(Err(HttpError::Other("no more answers".into())))
        }
    }

    fn ids(models: &[ModelInfo]) -> Vec<&str> {
        models.iter().map(|m| m.id.as_str()).collect()
    }

    const T: Duration = Duration::from_secs(10);

    #[test]
    fn stt_price_is_normalised_to_hourly() {
        for (pricing, label, hourly) in [
            (json!({"prompt": "0.1", "completion": "0"}), "$0.10/h", 0.1), // already per hour
            (json!({"prompt": "0.0000611111", "completion": "0"}), "$0.22/h", 0.22), // per second
            (json!({"prompt": 0.1, "completion": 0}), "$0.10/h", 0.1),     // numbers, not strings
            (json!({"prompt": "0", "completion": "0"}), "free", 0.0),
        ] {
            let (got_label, got) = stt_price(&pricing);
            assert_eq!(got_label, label);
            assert!((got - hourly).abs() < 0.005, "{pricing}");
        }
    }

    #[test]
    fn token_priced_stt_model() {
        let (label, sort) = stt_price(&json!({"prompt": "0.0000025", "completion": "0.00001"}));
        assert_eq!(label, "$2.50/$10.00 per M tokens");
        assert!((sort - 10.0).abs() < 1e-9);
    }

    #[test]
    fn chat_price_in_dollars_per_million() {
        let (label, sort) = chat_price(&json!({"prompt": "0.0000001", "completion": "0.0000005"}));
        assert_eq!(label, "$0.10 in / $0.50 out per M");
        assert!((sort - 0.5).abs() < 1e-9);
    }

    #[test]
    fn missing_price_is_unknown_not_free() {
        assert_eq!(stt_price(&json!({})).0, "?");
        assert_eq!(stt_price(&Value::Null), ("?".into(), f64::INFINITY));
        assert_eq!(chat_price(&json!({"prompt": null, "completion": null})).0, "?");
        assert_eq!(chat_price(&json!({"prompt": "", "completion": ""})).0, "?");
        assert_eq!(chat_price(&json!({"prompt": "n/a", "completion": "0.1"})).0, "?");
        assert_eq!(chat_price(&json!({"prompt": "0", "completion": "0"})).0, "free");
        assert_eq!(chat_price(&json!({"prompt": "0.000001"})).0, "$1.00 in / $0.00 out per M");
    }

    #[test]
    fn negative_and_non_finite_prices_are_unknown() {
        for bad in [
            json!({"prompt": "-1", "completion": "-1"}),
            json!({"prompt": -1, "completion": 0}),
            json!({"prompt": "0.1", "completion": -0.5}),
            json!({"prompt": "NaN", "completion": "0"}),
            json!({"prompt": "inf", "completion": "0"}),
            json!({"prompt": "0", "completion": "-inf"}),
        ] {
            assert_eq!(chat_price(&bad), ("?".into(), f64::INFINITY), "{bad}");
            assert_eq!(stt_price(&bad), ("?".into(), f64::INFINITY), "{bad}");
        }
        // A router with "-1" pricing must sort behind free and paid models, not ahead of free.
        let models = parse(
            Kind::Cleanup,
            &[
                json!({"id": "openrouter/auto", "pricing": {"prompt": "-1", "completion": "-1"}}),
                json!({"id": "acme/free", "pricing": {"prompt": "0", "completion": "0"}}),
                json!({"id": "acme/paid", "pricing": {"prompt": "0.000001", "completion": "0.000002"}}),
            ],
        );
        assert_eq!(ids(&shortlist_first(Kind::Cleanup, models, None)), ["acme/free", "acme/paid", "openrouter/auto"]);
    }

    #[test]
    fn parse_marks_curated_and_default() {
        let models = parse(Kind::Stt, &stt_raw());
        let mai = &models[0];
        assert!(mai.curated && mai.default && mai.note.contains("WER"));
        assert_eq!((mai.name.as_str(), mai.price.as_str()), ("MAI 2.5", "$0.10/h"));
        assert!(!models[4].curated && !models[4].default && models[4].note.is_empty());
    }

    #[test]
    fn cleanup_list_drops_non_text_batch_and_id_less_models() {
        let models = parse(Kind::Cleanup, &chat_raw());
        assert_eq!(ids(&models), ["openai/gpt-6-luna", "acme/cheap", "acme/vision"]);
        assert!(models[0].default && models[0].curated);
        assert_eq!(models[2].price, "?");
    }

    #[test]
    fn shortlist_first_orders_curated_then_current_then_cheapest() {
        let models = parse(Kind::Stt, &stt_raw());
        let ordered = shortlist_first(Kind::Stt, models.clone(), Some("openai/gpt-4o-transcribe"));
        assert_eq!(
            ids(&ordered),
            [
                "microsoft/mai-transcribe-2.5",
                "elevenlabs/scribe-v2",
                "openai/gpt-4o-transcribe",
                "fish-audio/transcribe-2-pro:free",
                "qwen/qwen3-asr-0.6b"
            ]
        );
        // A current model that is curated, unknown or absent changes nothing.
        let plain = ids(&shortlist_first(Kind::Stt, models.clone(), None)).join(",");
        assert_eq!(ids(&shortlist_first(Kind::Stt, models.clone(), Some("elevenlabs/scribe-v2"))).join(","), plain);
        assert_eq!(ids(&shortlist_first(Kind::Stt, models, Some("not/listed"))).join(","), plain);
        assert!(plain.starts_with("microsoft/mai-transcribe-2.5,elevenlabs/scribe-v2,fish-audio/"));
    }

    #[test]
    fn shortlist_puts_unknown_prices_last_and_breaks_ties_by_id() {
        let model = |id: &str, price: f64| ModelInfo {
            id: id.into(),
            name: String::new(),
            price: String::new(),
            sort_price: price,
            note: String::new(),
            curated: false,
            default: false,
        };
        let list = vec![model("z", 1.0), model("unknown", f64::INFINITY), model("a", 1.0), model("free", 0.0)];
        assert_eq!(ids(&shortlist_first(Kind::Cleanup, list, None)), ["free", "a", "z", "unknown"]);
    }

    #[test]
    fn search_matches_all_words_in_id_or_name() {
        let models = parse(Kind::Stt, &stt_raw());
        assert_eq!(ids(&search(&models, "openai 4o")), ["openai/gpt-4o-transcribe"]);
        assert_eq!(ids(&search(&models, "ELEVENLABS")), ["elevenlabs/scribe-v2"]);
        assert_eq!(ids(&search(&models, "qwen asr")), ["qwen/qwen3-asr-0.6b"]); // name or id
        assert_eq!(search(&models, "  ").len(), models.len());
        assert!(search(&models, "qwen nothing").is_empty());
    }

    #[test]
    fn curated_lists_start_with_the_defaults() {
        assert_eq!(curated(Kind::Stt)[0].0, crate::DEFAULT_MODEL);
        assert_eq!(curated(Kind::Cleanup)[0].0, DEFAULT_CLEANUP_MODEL);
        assert!(curated(Kind::Stt).iter().chain(curated(Kind::Cleanup)).all(|(_, note)| note.contains(" · ")));
    }

    #[test]
    fn fetch_live_then_cached() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let http = Fake::new(vec![Ok(ok(&stt_raw())), Ok(ok(&stt_raw()[..2]))]);
        let (models, source) = fetch_models(&config, &http, Kind::Stt, false, T);
        assert_eq!((models.len(), source), (5, Source::Live));
        {
            let seen = lock(&http.seen);
            assert_eq!(seen[0].url, "https://openrouter.ai/api/v1/models");
            assert_eq!(seen[0].query, [("output_modalities".to_string(), "transcription".to_string())]);
            assert_eq!(seen[0].timeout, T);
        }
        let (models, source) = fetch_models(&config, &http, Kind::Stt, false, T);
        assert_eq!((models.len(), source), (5, Source::Cache));
        assert_eq!(http.requests(), 1);
        let (models, source) = fetch_models(&config, &http, Kind::Stt, true, T);
        assert_eq!((models.len(), source), (2, Source::Live));
        assert_eq!(http.requests(), 2);
    }

    #[test]
    fn cleanup_models_are_requested_without_a_filter_and_cached_separately() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let http = Fake::serving(&chat_raw());
        let (models, source) = fetch_models(&config, &http, Kind::Cleanup, false, T);
        assert_eq!((models.len(), source), (3, Source::Live));
        assert!(lock(&http.seen)[0].query.is_empty());
        assert!(config.paths.cache_dir.join("models-cleanup.json").exists());
        assert!(!config.paths.cache_dir.join("models-stt.json").exists());
    }

    #[test]
    fn cache_file_has_the_format_python_reads_and_reads_what_python_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let before = now();
        fetch_models(&config, &Fake::serving(&stt_raw()), Kind::Stt, false, T);
        let file: Value =
            serde_json::from_slice(&std::fs::read(config.paths.cache_dir.join("models-stt.json")).unwrap()).unwrap();
        assert!(file["fetched"].as_f64().unwrap() >= before);
        assert_eq!(file["data"], json!(stt_raw()));
        assert_eq!(file.as_object().unwrap().len(), 2);

        // Python's json.dumps escapes non-ASCII; the model names survive that.
        let python = format!(
            r#"{{"fetched": {}, "data": [{{"id": "a/b", "name": "M\u00e4\u00e4", "pricing": {{"prompt": "0.1", "completion": "0"}}}}]}}"#,
            now()
        );
        std::fs::write(config.paths.cache_dir.join("models-stt.json"), python).unwrap();
        let http = Fake::new(vec![]);
        let (models, source) = fetch_models(&config, &http, Kind::Stt, false, T);
        assert_eq!((source, models[0].name.as_str(), http.requests()), (Source::Cache, "Mää", 0));
    }

    #[test]
    fn expired_cache_is_refetched() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        std::fs::create_dir_all(&config.paths.cache_dir).unwrap();
        let old = json!({"fetched": now() - 2.0 * MAX_AGE, "data": &stt_raw()[..1]});
        std::fs::write(config.paths.cache_dir.join("models-stt.json"), old.to_string()).unwrap();
        let (models, source) = fetch_models(&config, &Fake::serving(&stt_raw()), Kind::Stt, false, T);
        assert_eq!((models.len(), source), (5, Source::Live));
    }

    #[test]
    fn offline_uses_a_stale_cache() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        std::fs::create_dir_all(&config.paths.cache_dir).unwrap();
        let stale = json!({"fetched": 0, "data": &stt_raw()[..2]});
        std::fs::write(config.paths.cache_dir.join("models-stt.json"), stale.to_string()).unwrap();
        let (models, source) = fetch_models(&config, &Fake::offline(), Kind::Stt, false, T);
        assert_eq!((models.len(), source), (2, Source::StaleCache));
        // The stale file is kept for the next try.
        assert!(
            std::fs::read_to_string(config.paths.cache_dir.join("models-stt.json")).unwrap().contains("\"fetched\":0")
        );
    }

    #[test]
    fn offline_without_a_cache_falls_back_to_the_curated_list() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let (models, source) = fetch_models(&config, &Fake::offline(), Kind::Cleanup, false, T);
        assert_eq!(source, Source::Offline);
        assert_eq!(ids(&models), curated(Kind::Cleanup).iter().map(|(i, _)| *i).collect::<Vec<_>>());
        assert!(models.iter().all(|m| m.curated && m.price == "?" && m.sort_price.is_infinite() && !m.note.is_empty()));
        assert_eq!(
            models.iter().filter(|m| m.default).map(|m| m.id.as_str()).collect::<Vec<_>>(),
            [DEFAULT_CLEANUP_MODEL]
        );
        assert!(!config.paths.cache_dir.join("models-cleanup.json").exists(), "a failure is not cached");
    }

    #[test]
    fn bad_answers_count_as_offline() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let reply = |status: u16, body: &str| Ok(Response { status, headers: vec![], body: body.as_bytes().to_vec() });
        for answer in [
            reply(500, r#"{"data": []}"#),
            reply(200, "<html>"),
            reply(200, r#"{"models": []}"#),
            Err(HttpError::Timeout),
        ] {
            let (_, source) = fetch_models(&config, &Fake::new(vec![answer]), Kind::Stt, false, T);
            assert_eq!(source, Source::Offline);
        }
    }

    #[test]
    fn a_cache_without_usable_data_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        std::fs::create_dir_all(&config.paths.cache_dir).unwrap();
        for junk in ["not json", "[]", r#"{"fetched": 1}"#, r#"{"data": "x"}"#] {
            std::fs::write(config.paths.cache_dir.join("models-stt.json"), junk).unwrap();
            let (models, source) = fetch_models(&config, &Fake::serving(&stt_raw()), Kind::Stt, false, T);
            assert_eq!((models.len(), source), (5, Source::Live), "{junk}");
        }
    }

    #[test]
    fn source_names() {
        assert_eq!(Source::StaleCache.as_str(), "stale cache");
        assert_eq!(Source::Live.as_str(), "live");
    }
}
