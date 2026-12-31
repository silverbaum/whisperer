//! `whisperer meetings`: record a meeting, transcribe it with speaker labels, clean it up,
//! summarise it, and read it back (CLI, dashboard, MCP).

pub mod capture;
pub mod channels;
pub mod chunker;
pub mod cleanup;
pub mod cli;
pub mod labels;
pub mod mcp;
pub mod mcp_install;
pub mod pipeline;
pub mod query;
pub mod session;
pub mod speakers;
pub mod store;
pub mod summary;
pub mod tap;
pub mod voices;

use std::collections::BTreeMap;

use crate::openrouter::Segment;

/// (chunk index, the diarizer's speaker number within that chunk)
pub type Pair = (i64, i64);
/// Transcribed chunks by index.
pub type Chunks = BTreeMap<i64, Vec<Segment>>;
pub type Sides = std::collections::HashMap<Pair, Side>;

/// Which side of the call a speaker is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Side {
    Mic,
    Call,
    Unsure,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Mic => "mic",
            Side::Call => "call",
            Side::Unsure => "unsure",
        }
    }
    pub fn parse(s: &str) -> Side {
        match s {
            "mic" => Side::Mic,
            "call" => Side::Call,
            _ => Side::Unsure,
        }
    }
}
