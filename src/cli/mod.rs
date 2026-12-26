//! The command line: parsing, dispatch and the small commands. `run` and `record` have files of
//! their own.

mod args;
mod record;
mod run;
mod tty;

use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use chrono::Local;
use clap::FromArgMatches;

use self::args::{BenchArgs, Cli, Command, Hints, Single, switch};
use crate::bench::{BenchOptions, collect_files, report, run_bench};
use crate::catalog::{self, Kind, fetch_models, shortlist_first};
use crate::config::{Config, ConfigError, Value, env_name, option, options, parse_value};
use crate::credentials::{Credentials, ENV_VAR, KEYS_URL, KeyOrigin, check_api_key, mask};
use crate::devices::{self, InputDevice, choose_interactive, format_list, list_inputs};
use crate::engine::{Engine, Mic, ProcessOptions, Settings, World};
use crate::history::{History, stats};
use crate::keyterms::{TEMPLATE, write_file};
use crate::meeting::mcp_install;
use crate::openrouter::{Api, Http, UreqHttp};
use crate::plain::{PlainOptions, PlainUi, log};
use crate::recorder::Recorder;
use crate::util::{editor, plural};
use crate::world::Live;
use crate::{hotkey, update};

const COMMANDS: [&str; 14] = [
    "run",
    "transcribe",
    "record",
    "bench",
    "devices",
    "config",
    "models",
    "key",
    "history",
    "setup",
    "update",
    "keyterms",
    "meetings",
    "mcp",
];

/// What the commands talk to, so that tests can stand in for the user and the hardware.
struct Io<'a> {
    input: &'a mut dyn BufRead,
    out: &'a mut dyn Write,
    /// Whether the input is a terminal.
    tty: bool,
    /// The connected microphones.
    inputs: &'a dyn Fn() -> Vec<InputDevice>,
}

impl Io<'_> {
    /// Print `prompt` and read the answer; None at the end of the input.
    fn ask(&mut self, prompt: &str) -> io::Result<Option<String>> {
        write!(self.out, "{prompt}")?;
        self.out.flush()?;
        let mut line = String::new();
        Ok((self.input.read_line(&mut line)? > 0).then(|| line.trim().to_string()))
    }

    fn choose(&mut self, selected: Option<&str>) -> io::Result<Option<String>> {
        choose_interactive(&(self.inputs)(), selected, self.input, self.out)
    }
}

pub fn main(args: Vec<String>) -> i32 {
    let stdin = io::stdin();
    let tty = stdin.is_terminal();
    let mut io = Io { input: &mut BufReader::new(stdin), out: &mut io::stdout(), tty, inputs: &list_inputs };
    let args = with_command(args);
    default_sigpipe(&args);
    execute(&Config::from_env(), &args, &mut io)
}

/// `whisperer` alone and `whisperer -m MODEL` mean `run`.
fn with_command(mut args: Vec<String>) -> Vec<String> {
    let named = |a: &str| COMMANDS.contains(&a) || ["-h", "--help", "-V", "--version"].contains(&a);
    if !args.first().is_some_and(|a| named(a)) {
        args.insert(0, "run".into());
    }
    args
}

/// Rust ignores SIGPIPE, which turns `whisperer history | head` into a panic. The long-running
/// commands keep it ignored: a closed pipe must not kill them in the middle of their work.
fn default_sigpipe(args: &[String]) {
    if !ignores_sigpipe(args) {
        // SAFETY: the default action, set before any thread starts.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
}

fn ignores_sigpipe(args: &[String]) -> bool {
    let words: Vec<&str> = args.iter().take(2).map(String::as_str).collect();
    match words[..] {
        ["run" | "setup", ..] | ["meetings", "start" | "summarize" | "finalize" | "clean"] => true,
        ["mcp", ref rest @ ..] => rest != ["install"],
        _ => false,
    }
}

/// Parse `args` (with the command) and run it; the exit code.
fn execute(config: &Config, args: &[String], io: &mut Io) -> i32 {
    let fail = |e: &dyn std::fmt::Display| {
        log(&e.to_string());
        1
    };
    let line = std::iter::once("whisperer").chain(args.iter().map(String::as_str));
    let parsed = args::command(&config.paths).try_get_matches_from(line).and_then(|m| Cli::from_arg_matches(&m));
    let cli = match parsed {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print(); // nowhere left to report it
            return e.exit_code();
        }
    };
    // A broken config file or variable is reported at once, except by the commands that help to fix it
    // and by the MCP server, which doesn't use the settings and never writes (loading them may).
    let unchecked = match &cli.command {
        Command::Config { action, .. } => matches!(action.as_str(), "edit" | "path"),
        Command::Update { .. } | Command::Mcp { action: None, .. } => true,
        _ => false,
    };
    if !unchecked && let Err(e) = check_config(config) {
        return fail(&e);
    }
    dispatch(config, cli.command, io).unwrap_or_else(|e| fail(&format_args!("{e:#}")))
}

/// Load the config file and every setting a flag can override, warning about unusable values.
fn check_config(config: &Config) -> Result<(), ConfigError> {
    let table = config.load()?;
    for key in [
        "language",
        "prompt",
        "use_keyterms",
        "data_policy",
        "model",
        "cleanup",
        "cleanup_model",
        "cleanup_reasoning",
        "cleanup_routing",
        "cleanup_instructions",
        "cleanup_guide",
        "audio_format",
        "trim_silence",
        "cleanup_guide_text",
        "hotkey",
        "mode",
        "insert",
        "trailing_space",
        "sounds",
        "save_dir",
        "draft_model",
    ] {
        config.resolve_in(key, &table)?;
    }
    Ok(())
}

fn dispatch(config: &Config, command: Command, io: &mut Io) -> Result<i32> {
    match command {
        Command::Run(args) => {
            hotkey::prepare(); // the keyboard layout can only be read on the main thread
            run::run(config, &args, false, io)
        }
        Command::Setup { single, mic } => {
            hotkey::prepare();
            run::run(config, &args::RunArgs { single, mic, ..Default::default() }, true, io)
        }
        Command::Transcribe { single, file } => {
            let settings = transcribe_settings(config, &single)?;
            let live = Live::new(config);
            let code = transcribe(config, settings, live.clone(), Arc::new(Recorder::new()), &file, io.out);
            live.typer.finish();
            code
        }
        Command::Record(args) => record::record(config, &args, io),
        Command::Bench(args) => bench(config, &args, io.out),
        Command::Devices { action, name } => devices_command(config, &action, name.as_deref(), io),
        Command::Config { action, key, value } => config_command(config, &action, key.as_deref(), &value, io.out),
        Command::Models { cleanup, all, search, refresh } => {
            let kind = if cleanup { Kind::Cleanup } else { Kind::Stt };
            models(config, &UreqHttp::new(), kind, all, search.as_deref(), refresh, io.out)
        }
        Command::History { n, raw, clear, path, stats } => {
            history(config, HistoryArgs { n, raw, clear, path, stats }, io)
        }
        Command::Mcp { action: Some(_), targets } => {
            let out = &mut io.out;
            Ok(mcp_install::install(&config.env, &targets, &mut |line| {
                let _ = writeln!(out, "{line}");
            }))
        }
        Command::Mcp { .. } => {
            crate::meeting::mcp::serve(&config.paths, &mut *io.input, &mut *io.out)?;
            Ok(0)
        }
        Command::Meetings(args) => Ok(crate::meeting::cli::run(config, args)),
        Command::Key { action } => {
            let creds = Credentials::live(config.env.clone());
            key(&action, &creds, &UreqHttp::new(), || read_key(io.tty, &mut *io.input), io.out)
        }
        Command::Keyterms { action } => keyterms(config, &action, io.out),
        Command::Update { check } => update_command(config, check, io.out),
    }
}

// ---------------------------------------------------------------- shared by the commands

/// The key terms from the flags, the config file and keyterms.txt, saying how many there are.
/// Loaded even when `use_keyterms` is off, so that the dashboard can switch them on.
fn keyterms_from(config: &Config, hints: &Hints) -> Result<Vec<String>> {
    let terms = config
        .load_keyterms(&hints.keyterm, hints.keyterms_file.as_deref(), &config.list("keyterms")?)
        .context("could not read the key terms")?;
    if !terms.is_empty() {
        let off = if use_keyterms(config, hints)? { "" } else { " but switched off (config `use_keyterms`)" };
        log(&format!("{} keyterms loaded{off}", terms.len()));
    }
    Ok(terms)
}

fn use_keyterms(config: &Config, hints: &Hints) -> Result<bool, ConfigError> {
    switch(hints.use_keyterms, hints.no_use_keyterms).map_or_else(|| config.bool("use_keyterms"), Ok)
}

/// The configured settings with the flags on top.
fn settings(config: &Config, single: &Single) -> Result<Settings> {
    let mut s = Settings::load(config)?;
    let hints = &single.hints;
    s.keyterms = keyterms_from(config, hints)?;
    s.use_keyterms = use_keyterms(config, hints)?;
    let set = |to: &mut String, flag: &Option<String>| {
        if let Some(v) = flag {
            to.clone_from(v);
        }
    };
    set(&mut s.model, &single.model);
    set(&mut s.data_policy, &hints.data_policy);
    set(&mut s.cleanup_model, &single.cleanup_model);
    set(&mut s.cleanup_reasoning, &single.cleanup_reasoning);
    set(&mut s.cleanup_routing, &single.cleanup_routing);
    set(&mut s.audio_format, &single.audio_format);
    s.language = hints.language.clone().or(s.language);
    s.prompt = hints.prompt.clone().or(s.prompt);
    s.cleanup_instructions = single.cleanup_instructions.clone().or(s.cleanup_instructions);
    s.cleanup = switch(single.cleanup, single.no_cleanup).unwrap_or(s.cleanup);
    s.cleanup_guide = switch(single.cleanup_guide, single.no_cleanup_guide).unwrap_or(s.cleanup_guide);
    s.trim_silence = switch(single.trim_silence, single.no_trim_silence).unwrap_or(s.trim_silence);
    Ok(s)
}

/// Run `$VISUAL`/`$EDITOR` (or `fallback`) on `path`; its exit code.
fn edit(config: &Config, path: &Path, fallback: &[&str]) -> Result<i32> {
    let words = editor(&config.env).unwrap_or_else(|| fallback.iter().map(|w| w.to_string()).collect());
    let status = process::Command::new(&words[0])
        .args(&words[1..])
        .arg(path)
        .status()
        .with_context(|| format!("could not run {}", words[0]))?;
    Ok(status.code().unwrap_or(1))
}

// ---------------------------------------------------------------- transcribe

fn transcribe_settings(config: &Config, single: &Single) -> Result<Settings> {
    let mut s = settings(config, single)?;
    // Both are for dictation: a file that is transcribed isn't kept again, and a failure is only printed.
    s.save_dir = None;
    s.sounds = false;
    Ok(s)
}

fn transcribe(
    config: &Config,
    settings: Settings,
    world: Arc<dyn World>,
    mic: Arc<dyn Mic>,
    file: &str,
    out: &mut dyn Write,
) -> Result<i32> {
    let path = PathBuf::from(file);
    let audio = std::fs::read(&path).with_context(|| format!("could not read {file}"))?;
    let audio_format = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "wav".into());
    let ui = Arc::new(PlainUi::new(Arc::new(|| 0.0), PlainOptions { show_session_cost: false, echo_text: false }));
    let events = ui.clone();
    let engine =
        Engine::new(Arc::new(Mutex::new(settings)), world, mic, config.paths.failed_dir(), move |e| events.handle(&e));
    let done = engine.process(&audio, &ProcessOptions { seconds: 0.0, audio_format, insert: false });
    ui.close();
    let Some(dictation) = done else { return Ok(1) };
    writeln!(out, "{}", dictation.text)?;
    out.flush()?;
    Ok(0)
}

// ---------------------------------------------------------------- bench

fn bench(config: &Config, args: &BenchArgs, out: &mut dyn Write) -> Result<i32> {
    let samples = config.paths.samples_dir();
    let paths = if args.files.is_empty() { std::slice::from_ref(&samples) } else { &args.files };
    let files = collect_files(paths);
    if files.is_empty() {
        log(&format!("no audio files found (record some with `whisperer record`, saved to {})", samples.display()));
        return Ok(1);
    }
    let models = if args.model.is_empty() { config.list("bench_models")? } else { args.model.clone() };
    let terms = keyterms_from(config, &args.hints)?;
    let keyterms = if use_keyterms(config, &args.hints)? { terms } else { vec![] };
    let prompt = args.hints.prompt.clone().map_or_else(|| config.str("prompt"), |p| Ok(Some(p)))?;
    if args.keyterms_ab && keyterms.is_empty() && prompt.as_deref().is_none_or(str::is_empty) {
        log("--keyterms-ab needs keyterms or --prompt");
        return Ok(1);
    }
    let ab = if args.keyterms_ab { " × with/without keyterms" } else { "" };
    log(&format!("{} clip(s) × {} model(s){ab}…", files.len(), models.len()));
    let trims: &[bool] = match args.trim.as_str() {
        "on" => &[true],
        "both" => &[false, true],
        _ => &[false],
    };
    let formats = if args.audio_format.is_empty() { vec!["wav".to_string()] } else { args.audio_format.clone() };
    let opts = BenchOptions {
        language: args.hints.language.clone().map_or_else(|| config.str("language"), |l| Ok(Some(l)))?,
        keyterms,
        prompt,
        keyterms_ab: args.keyterms_ab,
        data_policy: match &args.hints.data_policy {
            Some(p) => p.clone(),
            None => config.str("data_policy")?.unwrap_or_default(),
        },
        workers: usize::try_from(args.workers).unwrap_or(1),
        audio_variants: formats.iter().flat_map(|f| trims.iter().map(move |&t| (f.clone(), t))).collect(),
    };
    let runs = run_bench(&Api::live(config), &files, &models, &opts, &std::thread::sleep)?;
    writeln!(out, "{}", report(&runs))?;
    Ok(0)
}

// ---------------------------------------------------------------- devices

fn devices_command(config: &Config, action: &str, name: Option<&str>, io: &mut Io) -> Result<i32> {
    let saved = config.str("device")?;
    let save = |device: &str| config.set_value("device", Some(&Value::Str(device.into())));
    match action {
        "list" => {
            writeln!(io.out, "{}", format_list(&(io.inputs)(), saved.as_deref()))?;
            let current = saved.as_deref().filter(|s| !s.is_empty()).unwrap_or("system default");
            writeln!(io.out, "\nwhisperer default: {current}  ({})", config.paths.config_file().display())?;
        }
        "select" => {
            if let Some(choice) = io.choose(saved.as_deref())? {
                save(&choice)?;
                writeln!(io.out, "Saved: {choice}")?;
            }
        }
        "set" => {
            let Some(name) = name.filter(|n| !n.is_empty()) else {
                log("usage: whisperer devices set NAME");
                return Ok(2);
            };
            let listed = (io.inputs)();
            let device = if name.bytes().all(|b| b.is_ascii_digit()) {
                // the number shown by `whisperer devices`, 1-based
                name.parse::<usize>().ok().and_then(|n| listed.get(n.checked_sub(1)?))
            } else if devices::is_default_spec(name) {
                None
            } else {
                devices::find(name, &listed)
            };
            if device.is_none() && name.to_lowercase() != "default" {
                log(&format!("no input device matches '{name}'"));
                return Ok(1);
            }
            let chosen = device.map_or("default", |d| &d.name);
            save(chosen)?;
            writeln!(io.out, "Saved: {chosen}")?;
        }
        _ => {
            save("default")?;
            writeln!(io.out, "Saved: default (follow system input)")?;
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------- config

/// A value as config.toml would have it.
fn shown(value: Option<Value>) -> String {
    value.map_or_else(|| "unset".into(), |v| v.to_string())
}

fn config_command(
    config: &Config,
    action: &str,
    key: Option<&str>,
    value: &[String],
    out: &mut dyn Write,
) -> Result<i32> {
    let file = config.paths.config_file();
    match action {
        "path" => writeln!(out, "{}", file.display())?,
        "edit" => {
            let path = config.ensure_config_file().with_context(|| format!("could not create {}", file.display()))?;
            return edit(config, &path, &["open", "-t"]);
        }
        "set" | "unset" => {
            let Some(key) = key.filter(|_| action == "unset" || !value.is_empty()) else {
                log(&format!("usage: whisperer config {action} KEY{}", if action == "set" { " VALUE" } else { "" }));
                return Ok(2);
            };
            let Some(opt) = option(key) else {
                let keys: Vec<&str> = options().iter().map(|o| o.key).collect();
                log(&format!("unknown key '{key}'. Keys: {}", keys.join(", ")));
                return Ok(2);
            };
            let key = opt.key;
            if action == "set" {
                let value = match parse_value(key, &value.join(" ")) {
                    Ok(v) => v,
                    Err(e) => {
                        log(&e.0);
                        return Ok(2);
                    }
                };
                config.set_value(key, Some(&value))?;
                writeln!(out, "{key} = {value}")?;
            } else {
                config.set_value(key, None)?;
                writeln!(out, "{key} unset (now {})", shown(config.resolve(key)?.value))?;
            }
            let name = env_name(key);
            if config.env.get(&name).is_some() {
                log(&format!("note: {name} is set and overrides the config file"));
            }
        }
        _ => {
            let table = config.load()?;
            let missing = if file.exists() { "" } else { " (not created yet)" };
            writeln!(out, "# {}{missing}", file.display())?;
            for opt in options() {
                let r = config.resolve_in(opt.key, &table)?;
                writeln!(out, "{:<21} = {:<40} ({})", opt.key, shown(r.value), r.source)?;
            }
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------- models

fn models(
    config: &Config,
    http: &dyn Http,
    kind: Kind,
    all: bool,
    search: Option<&str>,
    refresh: bool,
    out: &mut dyn Write,
) -> Result<i32> {
    let (key, what) = match kind {
        Kind::Cleanup => ("cleanup_model", "cleanup (chat)"),
        Kind::Stt => ("model", "transcription"),
    };
    let current = config.str(key)?;
    let (models, source) = fetch_models(config, http, kind, refresh, Duration::from_secs(10));
    let mut models = shortlist_first(kind, models, current.as_deref());
    let search = search.filter(|s| !s.is_empty());
    let is_current = |id: &str| current.as_deref() == Some(id);
    match search {
        Some(query) => models = catalog::search(&models, query),
        None if !all => models.retain(|m| m.curated || is_current(&m.id)),
        None => {}
    }
    let shortlist = if all || search.is_some() { "" } else { ", shortlist; --all for every model" };
    writeln!(out, "{what} models ({}{shortlist}):", source.as_str())?;
    let width = models.iter().map(|m| m.id.chars().count()).max().unwrap_or(0);
    for m in &models {
        let mark = if is_current(&m.id) { "*" } else { " " };
        let tags: Vec<&str> =
            [if m.default { "default" } else { "" }, &m.note].into_iter().filter(|t| !t.is_empty()).collect();
        let line = format!(" {mark} {:<width$}  {:<12}  {}", m.id, m.price, tags.join(", "));
        writeln!(out, "{}", line.trim_end())?;
    }
    writeln!(out, "\n* = in use. Change with: whisperer config set {key} MODEL")?;
    if kind == Kind::Stt {
        let bench = config.resolve("bench_models")?;
        writeln!(out, "bench set ({}): {}", bench.source, config.list("bench_models")?.join(", "))?;
    }
    Ok(0)
}

// ---------------------------------------------------------------- history

struct HistoryArgs {
    n: i64,
    raw: bool,
    clear: bool,
    path: bool,
    stats: bool,
}

fn history(config: &Config, args: HistoryArgs, io: &mut Io) -> Result<i32> {
    let size = usize::try_from(config.int("history_size")?).unwrap_or(0);
    // Read whatever is there, even if saving is now off.
    let mut history = History::new(config.paths.history_file(), if size == 0 { 1_000_000 } else { size });
    let path = history.path().display().to_string();
    if args.clear {
        if io.tty {
            let answer = io.ask(&format!("Delete all saved transcripts in {path}? (y/N) "))?;
            if answer.is_none_or(|a| a.to_lowercase() != "y") {
                writeln!(io.out, "Kept.")?;
                return Ok(0);
            }
        }
        history.clear().with_context(|| format!("could not delete {path}"))?;
        writeln!(io.out, "History cleared.")?;
        return Ok(0);
    }
    if args.path {
        writeln!(io.out, "{path}")?;
        return Ok(0);
    }
    if args.stats {
        writeln!(io.out, "{}", stats(&history.load()))?;
        return Ok(0);
    }
    let entries = history.load();
    let count = usize::try_from(args.n.unsigned_abs()).unwrap_or(usize::MAX).min(entries.len());
    let entries = match args.n {
        0 => &entries[..],
        1.. => &entries[entries.len() - count..],
        _ => &entries[count..], // as Python's slicing has it: all but the oldest
    };
    if entries.is_empty() {
        let off = if size == 0 { " Saving is off (history_size = 0)." } else { "" };
        writeln!(io.out, "No saved transcripts.{off}")?;
        return Ok(0);
    }
    let today = Local::now().date_naive();
    for e in entries {
        let when = e.when();
        let stamp = when.format(if when.date() == today { "%H:%M" } else { "%b %d %H:%M" }).to_string();
        let cost = e.cost().map_or_else(|| "     n/a".into(), |c| format!("${c:.5}"));
        let took = e.total_s.map_or_else(|| "     ".into(), |s| format!("{s:4.1}s"));
        let text = if args.raw { &e.raw } else { &e.text };
        writeln!(io.out, "{stamp:>12}  {cost}  {took}  {text}")?;
    }
    writeln!(
        io.out,
        "\n{} shown · keeping the last {size} (config history_size) · today ${:.4}",
        entries.len(),
        history.cost_on(today)
    )?;
    Ok(0)
}

// ---------------------------------------------------------------- key

/// The API key as typed: hidden on a terminal, else a line of the input. None after Ctrl+C.
fn read_key(tty: bool, input: &mut dyn BufRead) -> io::Result<Option<String>> {
    eprint!("Key (hidden): ");
    if !tty {
        let mut line = String::new();
        input.read_line(&mut line)?;
        return Ok(Some(line));
    }
    let signals = tty::Signals::catch()?;
    let line = tty::read_hidden(io::stdin().as_raw_fd(), signals.fd());
    eprintln!();
    line
}

fn key(
    action: &str,
    creds: &Credentials,
    http: &dyn Http,
    read: impl FnOnce() -> io::Result<Option<String>>,
    out: &mut dyn Write,
) -> Result<i32> {
    match action {
        "set" => {
            writeln!(out, "Paste your OpenRouter API key (create one at {KEYS_URL}).")?;
            out.flush()?;
            let Some(key) = read()? else { return Ok(130) };
            let key = key.trim();
            if key.is_empty() {
                log("no key entered");
                return Ok(1);
            }
            let check = check_api_key(http, key);
            if !check.ok {
                log(&format!("key not saved: {}", check.summary()));
                return Ok(1);
            }
            creds.save(key).map_err(|e| anyhow!(e))?;
            writeln!(out, "Saved {} to the macOS Keychain ({}).", mask(key), check.summary())?;
            if creds.api_key().is_some_and(|(_, origin)| origin == KeyOrigin::Env) {
                writeln!(out, "Note: {ENV_VAR} is set in your environment and takes priority over the Keychain.")?;
            }
        }
        "delete" => {
            let removed = creds.delete();
            let said = if removed { "Removed the key from the Keychain." } else { "No key in the Keychain." };
            writeln!(out, "{said}")?;
        }
        _ => {
            let Some((key, origin)) = creds.api_key() else {
                writeln!(out, "No API key. Run `whisperer key set`, or export {ENV_VAR}.")?;
                return Ok(1);
            };
            let from = match origin {
                KeyOrigin::Env => format!("environment variable {ENV_VAR}"),
                KeyOrigin::Keychain => "macOS Keychain".into(),
            };
            writeln!(out, "Using {} from the {from}.", mask(&key))?;
            if origin == KeyOrigin::Env && creds.keychain_key().is_some() {
                writeln!(out, "(A Keychain key also exists; the environment variable wins.)")?;
            }
            out.flush()?;
            let check = check_api_key(http, &key);
            writeln!(out, "OpenRouter says: {}", check.summary())?;
            return Ok(if check.ok { 0 } else { 1 });
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------- keyterms and update

fn keyterms(config: &Config, action: &str, out: &mut dyn Write) -> Result<i32> {
    let path = config.paths.keyterms_file();
    match action {
        "path" => writeln!(out, "{}", path.display())?,
        "edit" => {
            if !path.exists() {
                write_file(&path, TEMPLATE).with_context(|| format!("could not create {}", path.display()))?;
            }
            return edit(config, &path, &["vi"]);
        }
        _ => {
            let terms = config.keyterms()?;
            let count = terms.len();
            writeln!(out, "{count} key term{} (from {} and config `keyterms`):", plural(count), path.display())?;
            for term in &terms {
                writeln!(out, "  {term}")?;
            }
            if terms.is_empty() {
                writeln!(out, "  none yet: `whisperer keyterms edit`, or press k in the dashboard")?;
            }
        }
    }
    Ok(0)
}

fn update_command(config: &Config, only_check: bool, out: &mut dyn Write) -> Result<i32> {
    let version = crate::VERSION;
    writeln!(out, "whisperer {version}")?;
    out.flush()?;
    let found = update::check(config)?;
    let Some(latest) = &found.latest else {
        writeln!(out, "No releases at {} yet.", found.url)?;
        return Ok(0);
    };
    if !found.available() {
        writeln!(out, "Up to date (latest release {latest}).")?;
    } else if only_check {
        writeln!(out, "{latest} is available: run `whisperer update` to install it.")?;
    } else {
        writeln!(out, "Installing {latest}…")?;
        out.flush()?;
        let installed = update::install(config, &found)?;
        writeln!(
            out,
            "Updated to {installed}. A whisperer that is already running keeps {version} until you start it again."
        )?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
