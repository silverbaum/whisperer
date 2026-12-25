//! The arguments, as clap sees them. Flags that mirror a config key are named after it and get
//! their help and choices from `config::options()`; absent ones are resolved later.

use std::path::PathBuf;

use clap::builder::PossibleValuesParser;
use clap::{Arg, Args, CommandFactory, Parser, Subcommand};

use crate::config::{self, Paths};
use crate::meeting::cli::MeetingsArgs;

#[derive(Parser, Debug)]
#[command(
    name = "whisperer",
    version = crate::VERSION,
    about = "whisperer: push-to-talk transcription through OpenRouter STT models.",
    args_override_self = true,
    infer_long_args = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    #[command(about = "start dictating: full-screen dashboard, or a plain log with --plain (default)")]
    Run(RunArgs),
    #[command(about = "guided setup: API key, microphone, permissions")]
    Setup {
        #[command(flatten)]
        single: Single,
        #[command(flatten)]
        mic: MicArgs,
    },
    #[command(about = "transcribe an audio file and print it")]
    Transcribe {
        #[command(flatten)]
        single: Single,
        file: String,
    },
    #[command(about = "record bench clips with reference transcripts")]
    Record(RecordArgs),
    #[command(about = "compare models on recorded clips")]
    Bench(BenchArgs),
    #[command(about = "list or choose the microphone")]
    Devices {
        #[arg(value_parser = ["list", "select", "set", "clear"], default_value = "list",
              help = "list (default) | select: pick interactively | set NAME | clear: follow system default")]
        action: String,
        #[arg(help = "device name or index for `set`")]
        name: Option<String>,
    },
    #[command(about = "show or change settings in config.toml")]
    Config {
        #[arg(value_parser = ["show", "set", "unset", "edit", "path"], default_value = "show",
              help = "show (default) | set KEY VALUE | unset KEY | edit: open in $EDITOR | path")]
        action: String,
        key: Option<String>,
        #[arg(num_args = 0.., allow_negative_numbers = true, help = "new value; lists are comma-separated, booleans true/false")]
        value: Vec<String>,
    },
    #[command(about = "list transcription or cleanup models with prices")]
    Models {
        #[arg(long, help = "list chat models for cleanup instead")]
        cleanup: bool,
        #[arg(long, help = "every model OpenRouter offers, cheapest first")]
        all: bool,
        #[arg(short, long, help = "filter by words in the id or name")]
        search: Option<String>,
        #[arg(long, help = "ignore the 24 h cache")]
        refresh: bool,
    },
    #[command(about = "show or clear saved transcripts")]
    History {
        #[arg(
            short,
            default_value_t = 20,
            allow_negative_numbers = true,
            value_name = "N",
            hide_default_value = true,
            help = "how many recent entries (0 = all, default 20)"
        )]
        n: i64,
        #[arg(long, help = "show the transcript before cleanup")]
        raw: bool,
        #[arg(long, help = "delete all saved transcripts")]
        clear: bool,
        #[arg(long, help = "print where history is stored")]
        path: bool,
        #[arg(long, help = "median and p95 time per stage, model and provider, and the cleanup fallback rate")]
        stats: bool,
    },
    #[command(
        about = "run the read-only meetings MCP server on stdio, or `mcp install` it in Claude",
        long_about = "Without an action, serve the read-only meetings MCP server on stdio. \
                      `whisperer mcp install [claude] [desktop]` registers it with Claude Code \
                      (user scope; the default) and/or Claude Desktop."
    )]
    Mcp {
        #[arg(value_name = "install", value_parser = ["install"], help = "install: register the server with Claude")]
        action: Option<String>,
        #[arg(value_name = "TARGET", value_parser = ["claude", "desktop"],
              help = "claude (Claude Code, default) and/or desktop (Claude Desktop)")]
        targets: Vec<String>,
    },
    #[command(
        about = "record, list, read, re-run or delete meetings",
        long_about = "Without an action, list recorded meetings."
    )]
    Meetings(MeetingsArgs),
    #[command(about = "set, check or remove the OpenRouter API key (macOS Keychain)")]
    Key {
        #[arg(value_parser = ["status", "set", "delete"], default_value = "status")]
        action: String,
    },
    #[command(about = "list or edit key terms (names the model should spell exactly)")]
    Keyterms {
        #[arg(value_parser = ["list", "edit", "path"], default_value = "list",
              help = "list (default) | edit: open keyterms.txt in $EDITOR | path")]
        action: String,
    },
    #[command(about = "install the newest release from GitHub")]
    Update {
        #[arg(long, help = "only say whether a newer release exists")]
        check: bool,
    },
}

/// Hints for the transcription model.
#[derive(Args, Debug, Default)]
pub struct Hints {
    #[arg(short, long)]
    pub language: Option<String>,
    #[arg(long, help = "extra vocabulary hint, repeatable or comma-separated; merged with config `keyterms`")]
    pub keyterm: Vec<String>,
    #[arg(long)]
    pub keyterms_file: Option<PathBuf>,
    #[arg(long)]
    pub prompt: Option<String>,
    #[arg(long, overrides_with = "no_use_keyterms")]
    pub use_keyterms: bool,
    #[arg(long, overrides_with = "use_keyterms")]
    pub no_use_keyterms: bool,
    #[arg(long)]
    pub data_policy: Option<String>,
}

/// What a single transcription is run with.
#[derive(Args, Debug, Default)]
pub struct Single {
    #[command(flatten)]
    pub hints: Hints,
    #[arg(short, long)]
    pub model: Option<String>,
    #[arg(long, overrides_with = "no_cleanup")]
    pub cleanup: bool,
    #[arg(long, overrides_with = "cleanup")]
    pub no_cleanup: bool,
    #[arg(long)]
    pub cleanup_model: Option<String>,
    #[arg(long)]
    pub cleanup_reasoning: Option<String>,
    #[arg(long)]
    pub cleanup_routing: Option<String>,
    #[arg(long)]
    pub cleanup_instructions: Option<String>,
    #[arg(long, overrides_with = "no_cleanup_guide")]
    pub cleanup_guide: bool,
    #[arg(long, overrides_with = "cleanup_guide")]
    pub no_cleanup_guide: bool,
    #[arg(long)]
    pub audio_format: Option<String>,
    #[arg(long, overrides_with = "no_trim_silence")]
    pub trim_silence: bool,
    #[arg(long, overrides_with = "trim_silence")]
    pub no_trim_silence: bool,
}

#[derive(Args, Debug, Default)]
pub struct MicArgs {
    #[arg(short, long, help = "; overrides it for this session")]
    pub device: Option<String>,
    #[arg(long, help = "pick the input device interactively at launch")]
    pub choose_device: bool,
}

#[derive(Args, Debug, Default)]
pub struct RunArgs {
    #[command(flatten)]
    pub single: Single,
    #[command(flatten)]
    pub mic: MicArgs,
    #[arg(long, help = "scrolling log instead of the dashboard (also used when not in a terminal)")]
    pub plain: bool,
    #[arg(short = 'k', long)]
    pub hotkey: Option<String>,
    #[arg(long)]
    pub mode: Option<String>,
    #[arg(long)]
    pub insert: Option<String>,
    #[arg(long, overrides_with = "no_trailing_space")]
    pub trailing_space: bool,
    #[arg(long, overrides_with = "trailing_space")]
    pub no_trailing_space: bool,
    #[arg(long, overrides_with = "no_sounds")]
    pub sounds: bool,
    #[arg(long, overrides_with = "sounds")]
    pub no_sounds: bool,
    #[arg(long)]
    pub save_dir: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct RecordArgs {
    #[command(flatten)]
    pub hints: Hints,
    #[command(flatten)]
    pub mic: MicArgs,
    #[arg(long, help = "; kept apart from `model` so the bench doesn't favour it")]
    pub draft_model: Option<String>,
    #[arg(long)]
    pub dir: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct BenchArgs {
    #[command(flatten)]
    pub hints: Hints,
    pub files: Vec<PathBuf>,
    #[arg(short, long, help = "model to include, repeatable (default: config `bench_models`)")]
    pub model: Vec<String>,
    #[arg(long, help = "run each model with and without keyterms/prompt")]
    pub keyterms_ab: bool,
    #[arg(long, value_parser = ["wav", "flac", "opus", "vorbis"],
          help = "upload WAV clips in this format, repeatable to compare (default: as recorded)")]
    pub audio_format: Vec<String>,
    #[arg(long, value_parser = ["off", "on", "both"], default_value = "off", hide_default_value = true,
          help = "trim silence from WAV clips before upload; both = compare (default off)")]
    pub trim: String,
    #[arg(
        long,
        default_value_t = 1,
        allow_negative_numbers = true,
        hide_default_value = true,
        help = "parallel requests (default 1: parallel runs skew latency and can hit 402 credit reservations)"
    )]
    pub workers: i64,
}

/// `--x` / `--no-x`: what was asked for, if either.
pub fn switch(yes: bool, no: bool) -> Option<bool> {
    (yes || no).then_some(yes)
}

/// Help for what depends on the config's paths and keys. A flag named after a config key gets its
/// help and choices; a help text of its own wins, unless it starts with ";": that is added after
/// the key's help.
fn describe(arg: Arg, paths: &Paths) -> Arg {
    let id = arg.get_id().as_str();
    let samples = || paths.samples_dir().display().to_string();
    match id {
        "key" => {
            let keys: Vec<&str> = config::options().iter().map(|o| o.key).collect();
            return arg.help(format!("one of: {}", keys.join(", ")));
        }
        "keyterms_file" => {
            let file = paths.keyterms_file();
            return arg.help(format!("one keyterm per line (default {}, used if it exists)", file.display()));
        }
        "dir" => return arg.help(format!("output directory (default {})", samples())),
        "files" => return arg.help(format!("audio files or directories (default {})", samples())),
        _ => {}
    }
    if let Some(opt) = id.strip_prefix("no_").and_then(config::option) {
        return arg.help(format!("the opposite of --{}", opt.key.replace('_', "-")));
    }
    let Some(opt) = config::option(id) else { return arg };
    let own = arg.get_help().map(ToString::to_string).unwrap_or_default();
    if !own.is_empty() && !own.starts_with(';') {
        return arg;
    }
    let key = opt.key;
    let arg = arg.help(format!("{} (config `{key}`, env {}){own}", opt.help, config::env_name(key)));
    // The command line takes any reasoning effort, unlike the config file and the environment.
    if opt.choices.is_empty() || key == "cleanup_reasoning" {
        arg
    } else {
        arg.value_parser(PossibleValuesParser::new(opt.choices))
    }
}

/// The parser, with the help texts that depend on the config and its paths.
pub fn command(paths: &Paths) -> clap::Command {
    let mut cmd =
        Cli::command().after_help(format!("Settings: {} (see `whisperer config`)", paths.config_file().display()));
    // `mut_args` keeps the order of the arguments, which `mut_arg` does not.
    for name in ["run", "setup", "transcribe", "record", "bench", "config"] {
        cmd = cmd.mut_subcommand(name, |c| c.mut_args(|a| describe(a, paths)));
    }
    cmd
}
