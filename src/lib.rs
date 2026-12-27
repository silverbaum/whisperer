//! whisperer: push-to-talk dictation for macOS through OpenRouter speech-to-text models.

pub mod audio;
pub mod bench;
pub mod catalog;
pub mod cleanup;
pub mod cli;
pub mod config;
pub mod credentials;
pub mod devices;
pub mod engine;
pub mod history;
pub mod hotkey;
pub mod indicator;
pub mod keyterms;
pub mod meeting;
pub mod openrouter;
pub mod permissions;
pub mod plain;
pub mod recorder;
pub mod sounds;
pub mod tui;
pub mod typer;
pub mod update;
pub mod util;
pub mod world;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const DEFAULT_MODEL: &str = "microsoft/mai-transcribe-2.5";
/// Pre-fills `whisperer record` references; deliberately not the dictation default.
/// Must have a zero-data-retention endpoint, or `record` fails under the default `data_policy`.
pub const DRAFT_MODEL: &str = "elevenlabs/scribe-v2";
/// Built-in `bench_models` list; each model has a zero-data-retention endpoint.
/// `whisperer models --all` lists every transcription model OpenRouter offers.
pub const BENCH_MODELS: [&str; 5] = [
    "microsoft/mai-transcribe-2.5",
    "elevenlabs/scribe-v3",
    "mistralai/voxtral-small-transcribe-3-1",
    "nvidia/parakeet-tdt-0.6b-v3",
    "assemblyai/universal-3-6-pro",
];
