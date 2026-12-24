//! Model lists for the pickers: a curated shortlist with notes, plus every model OpenRouter
//! offers, fetched live and cached for a day.
//!
//! Notes on curated models come from one person's Finnish/English bench, not from any general
//! benchmark.

use std::time::Duration;

use crate::config::Config;
use crate::openrouter::Http;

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

/// (model id, note) in display order.
pub fn curated(_kind: Kind) -> &'static [(&'static str, &'static str)] {
    todo!()
}

/// All models of a kind, plus where they came from.
pub fn fetch_models(
    _config: &Config,
    _http: &dyn Http,
    _kind: Kind,
    _refresh: bool,
    _timeout: Duration,
) -> (Vec<ModelInfo>, Source) {
    todo!()
}

/// Curated models in their listed order, then the current model if it isn't curated, then
/// everything else from cheapest to most expensive.
pub fn shortlist_first(_kind: Kind, _models: Vec<ModelInfo>, _current: Option<&str>) -> Vec<ModelInfo> {
    todo!()
}

/// Models whose id or name contains every word of the query; all of them for a blank query.
pub fn search(_models: &[ModelInfo], _query: &str) -> Vec<ModelInfo> {
    todo!()
}

/// (label, sort price) from OpenRouter's `pricing` object.
pub fn stt_price(_pricing: &serde_json::Value) -> (String, f64) {
    todo!()
}

pub fn chat_price(_pricing: &serde_json::Value) -> (String, f64) {
    todo!()
}
