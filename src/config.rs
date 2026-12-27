//! Paths, the config file and keyterm loading.
//!
//! Settings live in ~/.config/whisperer/config.toml. Precedence for every option:
//! command-line flag > WHISPERER_* environment variable > config file > built-in default.
//!
//! Nothing here is global: everything that needs paths or settings is handed a [`Config`]
//! (cheap to clone), and tests make one with [`Config::for_test`].

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use crate::cleanup::{DEFAULT_CLEANUP_MODEL, DEFAULT_CLEANUP_REASONING, DEFAULT_CLEANUP_ROUTING};
use crate::openrouter::{DATA_POLICIES, DEFAULT_DATA_POLICY};
use crate::util::{lock, py_repr, write_atomic};
use crate::{BENCH_MODELS, DEFAULT_MODEL, DRAFT_MODEL};

// ---------------------------------------------------------------- context

#[derive(Clone, Debug)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl Paths {
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }
    pub fn keyterms_file(&self) -> PathBuf {
        self.config_dir.join("keyterms.txt")
    }
    pub fn legacy_settings(&self) -> PathBuf {
        self.config_dir.join("settings.json")
    }
    pub fn history_file(&self) -> PathBuf {
        self.data_dir.join("history.jsonl")
    }
    pub fn samples_dir(&self) -> PathBuf {
        self.data_dir.join("samples")
    }
    pub fn failed_dir(&self) -> PathBuf {
        self.data_dir.join("failed")
    }
    pub fn meetings_dir(&self) -> PathBuf {
        self.data_dir.join("meetings")
    }
}

/// A snapshot of the environment variables, so tests can supply their own.
#[derive(Clone, Debug, Default)]
pub struct Env(Arc<HashMap<String, String>>);

impl Env {
    pub fn process() -> Self {
        let text = |(k, v): (OsString, OsString)| Some((k.into_string().ok()?, v.into_string().ok()?));
        let mut vars: HashMap<String, String> = std::env::vars_os().filter_map(text).collect();
        // Without $HOME (some launchers), what the system knows about the user.
        if vars.get("HOME").is_none_or(String::is_empty)
            && let Some(home) = std::env::home_dir().and_then(|h| h.into_os_string().into_string().ok())
        {
            vars.insert("HOME".into(), home);
        }
        Env(Arc::new(vars))
    }
    pub fn of(vars: &[(&str, &str)]) -> Self {
        Env(Arc::new(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()))
    }
    /// The variable, or None when it is unset or empty.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str).filter(|v| !v.is_empty())
    }
    pub fn home(&self) -> PathBuf {
        PathBuf::from(self.get("HOME").unwrap_or("/"))
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub paths: Paths,
    pub env: Env,
    /// Keys whose bad value in config.toml has been reported already.
    warned: Arc<Mutex<HashSet<String>>>,
}

// ---------------------------------------------------------------- options

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Str,
    Bool,
    Int,
    List,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Str(String),
    Bool(bool),
    Int(i64),
    List(Vec<String>),
}

pub struct Opt {
    pub key: &'static str,
    pub kind: Kind,
    pub default: Option<Value>,
    pub help: &'static str,
    /// Allowed values for enum-like strings (empty: any).
    pub choices: &'static [&'static str],
    /// Inclusive (min, max) for ints.
    pub bounds: Option<(i64, i64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ConfigError {}

/// An effective value and where it came from: "env WHISPERER_X", "config", "default" or
/// "default (KEY in config ignored: WHY)".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub value: Option<Value>,
    pub source: String,
}

pub const DEFAULT_MEETING_MODEL: &str = "microsoft/mai-transcribe-2.5";
pub const DEFAULT_MEETING_SUMMARY_MODEL: &str = "anthropic/claude-sonnet-5.6";

impl Opt {
    fn new(key: &'static str, kind: Kind, default: Option<Value>, help: &'static str) -> Self {
        Opt { key, kind, default, help, choices: &[], bounds: None }
    }
    fn choices(mut self, choices: &'static [&'static str]) -> Self {
        self.choices = choices;
        self
    }
    fn bounds(mut self, min: i64, max: i64) -> Self {
        self.bounds = Some((min, max));
        self
    }
}

fn string(key: &'static str, default: Option<&str>, help: &'static str) -> Opt {
    Opt::new(key, Kind::Str, default.map(|d| Value::Str(d.into())), help)
}
fn boolean(key: &'static str, default: bool, help: &'static str) -> Opt {
    Opt::new(key, Kind::Bool, Some(Value::Bool(default)), help)
}
fn int(key: &'static str, default: i64, help: &'static str) -> Opt {
    Opt::new(key, Kind::Int, Some(Value::Int(default)), help)
}
fn list(key: &'static str, default: &[&str], help: &'static str) -> Opt {
    Opt::new(key, Kind::List, Some(Value::List(default.iter().map(|s| s.to_string()).collect())), help)
}

static OPTIONS: LazyLock<Vec<Opt>> = LazyLock::new(|| {
    vec![
        string("model", Some(DEFAULT_MODEL), "OpenRouter STT model used for dictation"),
        string("language", None, "ISO-639-1 code like \"fi\" or \"en\"; unset = auto-detect"),
        string("device", None, "microphone name (substring ok) or \"default\" for the system input"),
        string("hotkey", Some("<ctrl>+<alt>+<space>"), "global hotkey in pynput syntax"),
        string("mode", Some("toggle"), "\"toggle\" (press to start/stop) or \"hold\" (record while held)")
            .choices(&["toggle", "hold"]),
        string("insert", Some("paste"), "\"paste\" via clipboard (restored after) or \"type\" keystrokes")
            .choices(&["paste", "type"]),
        string("audio_format", Some("flac"), "format the recording is uploaded in: \"flac\" (lossless, ~half the size), \"wav\" (as recorded), \"opus\" or \"vorbis\" (lossy, ~1/8 the size)")
            .choices(&["wav", "flac", "opus", "vorbis"]),
        boolean("trim_silence", false, "cut silence before and after the speech and shorten long pauses before upload"),
        boolean("trailing_space", false, "append a space after inserted text"),
        boolean("sounds", true, "play start/stop/error sounds"),
        string("save_dir", None, "keep every dictated clip here, with <clip>.draft.txt"),
        list("keyterms", &[], "vocabulary hints, merged with keyterms.txt"),
        boolean("use_keyterms", true, "send key terms to the transcription model (if it accepts them) and to cleanup"),
        string("prompt", None, "free-text context hint for models that support it"),
        string("draft_model", Some(DRAFT_MODEL), "model that pre-fills `whisperer record` references"),
        boolean("cleanup", false, "tidy transcripts with an LLM before inserting (adds ~1-2s)"),
        string("cleanup_model", Some(DEFAULT_CLEANUP_MODEL), "chat model used for cleanup; append @provider to pin one, e.g. openai/gpt-oss-20b@groq"),
        string("cleanup_reasoning", Some(DEFAULT_CLEANUP_REASONING), "\"auto\" (low for Luna, minimal for Muse Ember, off for others), \"off\", or a thinking effort: \"minimal\", \"low\", \"medium\", \"high\"")
            .choices(&["auto", "off", "minimal", "low", "medium", "high"]),
        string("cleanup_routing", Some(DEFAULT_CLEANUP_ROUTING), "which provider serves the cleanup model: \"auto\" (OpenRouter decides), \"latency\" (quickest reply), \"price\" (cheapest) or \"balanced\" (cheapest of the quick ones); model@provider overrides it")
            .choices(&["auto", "latency", "price", "balanced"]),
        string("cleanup_instructions", None, "extra cleanup rules, e.g. \"use British spelling\""),
        boolean("cleanup_guide", true, "add the guide (self-correction rule and examples) to the cleanup prompt"),
        string("cleanup_guide_text", None, "your own guide in place of the built-in one; unset = built-in"),
        string("data_policy", Some(DEFAULT_DATA_POLICY), "provider routing for transcription and cleanup. \"zdr\" requests zero data retention routing. To exclude Safety Retention, select ZDR only in OpenRouter privacy settings. \"deny\" disallows data collection and permits temporary retention. \"any\" uses OpenRouter account settings and guardrails. A model with no matching provider fails.")
            .choices(&DATA_POLICIES),
        int("history_size", 200, "how many dictations to keep in history.jsonl; 0 = keep none"),
        int("max_record_seconds", 600, "auto-stop a recording after this many seconds (0 = no limit)"),
        list("bench_models", &BENCH_MODELS, "models `whisperer bench` compares when no -m is given"),
        string("meeting_model", Some(DEFAULT_MEETING_MODEL), "diarizing transcription model for `whisperer meetings start`; append @provider to pin one"),
        string("meeting_summary_model", Some(DEFAULT_MEETING_SUMMARY_MODEL), "chat model that writes the meeting summary and action items; append @provider to pin one"),
        string("meeting_summary_instructions", None, "extra rules for the meeting summary, e.g. \"list decisions first\""),
        boolean("meeting_cleanup", true, "tidy meeting transcripts with cleanup_model (separate from `cleanup`, which is for dictation)"),
        string("meeting_cleanup_model", None, "chat model that tidies meeting transcripts; unset = cleanup_model"),
        int("meeting_chunk_seconds", 600, "longest audio chunk a meeting is transcribed in, in seconds (60-900); chunks are cut at a pause after 3 minutes, or after half of this if that is shorter")
            .bounds(60, 900),
    ]
});

/// Every config key, in display order.
pub fn options() -> &'static [Opt] {
    &OPTIONS
}

pub fn option(key: &str) -> Option<&'static Opt> {
    OPTIONS.iter().find(|o| o.key == key)
}

fn known(key: &str) -> Result<&'static Opt, ConfigError> {
    option(key).ok_or_else(|| ConfigError(format!("unknown option: {key}")))
}

pub fn env_name(key: &str) -> String {
    format!("WHISPERER_{}", key.to_uppercase())
}

/// Parse a value given on the command line or in the environment.
pub fn parse_value(key: &str, raw: &str) -> Result<Value, ConfigError> {
    let opt = known(key)?;
    let err = |why: &str| ConfigError(format!("{key} {why}"));
    match opt.kind {
        Kind::Bool => match raw.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(Value::Bool(true)),
            "0" | "false" | "no" | "off" => Ok(Value::Bool(false)),
            _ => Err(err("must be true or false")),
        },
        Kind::Int => {
            let n: i64 = raw.trim().parse().map_err(|_| err("must be a whole number"))?;
            if n < 0 {
                return Err(err("can't be negative"));
            }
            match opt.bounds {
                Some((min, max)) if !(min..=max).contains(&n) => Err(err(&format!("must be between {min} and {max}"))),
                _ => Ok(Value::Int(n)),
            }
        }
        Kind::List => {
            Ok(Value::List(raw.split(',').map(str::trim).filter(|p| !p.is_empty()).map(String::from).collect()))
        }
        Kind::Str if !opt.choices.is_empty() && !opt.choices.contains(&raw) => {
            Err(err(&format!("must be one of: {}", opt.choices.join(", "))))
        }
        Kind::Str => Ok(Value::Str(raw.into())),
    }
}

/// Why a value from config.toml isn't usable for `opt`, or None if it is.
fn problem(opt: &Opt, value: &toml::Value) -> Option<String> {
    use toml::Value as T;
    match (opt.kind, value) {
        (Kind::Int, T::Integer(n)) if *n < 0 => return Some("must be a whole number".into()),
        (Kind::Int, T::Integer(n)) => {
            if let Some((min, max)) = opt.bounds.filter(|(min, max)| !(min..=max).contains(&n)) {
                return Some(format!("must be between {min} and {max}"));
            }
        }
        (Kind::Int, _) => return Some("must be a whole number".into()),
        (Kind::Str, T::String(_)) | (Kind::Bool, T::Boolean(_)) => {}
        // Python doesn't look inside the list; here a non-string term could not be used.
        (Kind::List, T::Array(items)) if items.iter().all(toml::Value::is_str) => {}
        (Kind::List, T::Array(_)) => return Some("must be a list of strings".into()),
        (Kind::Str, _) => return Some("must be a str".into()),
        (Kind::Bool, _) => return Some("must be a bool".into()),
        (Kind::List, _) => return Some("must be a list".into()),
    }
    match value {
        T::String(s) if !opt.choices.is_empty() && !opt.choices.contains(&s.as_str()) => {
            Some(format!("must be one of: {}", opt.choices.join(", ")))
        }
        _ => None,
    }
}

impl From<&Value> for toml::Value {
    fn from(v: &Value) -> Self {
        match v {
            Value::Str(s) => toml::Value::String(s.clone()),
            Value::Bool(b) => toml::Value::Boolean(*b),
            Value::Int(n) => toml::Value::Integer(*n),
            Value::List(l) => toml::Value::Array(l.iter().cloned().map(toml::Value::String).collect()),
        }
    }
}

fn from_toml(v: &toml::Value) -> Option<Value> {
    Some(match v {
        toml::Value::String(s) => Value::Str(s.clone()),
        toml::Value::Boolean(b) => Value::Bool(*b),
        toml::Value::Integer(n) => Value::Int(*n),
        toml::Value::Array(a) => Value::List(a.iter().map(|x| x.as_str().map(String::from)).collect::<Option<_>>()?),
        _ => return None,
    })
}

/// A JSON string literal, which is also a valid TOML basic string (but for DEL, which TOML
/// wants escaped).
fn quoted(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default().replace('\u{7f}', "\\u007f")
}

impl fmt::Display for Value {
    /// As it would be written in config.toml.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Str(s) => f.write_str(&quoted(s)),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Int(n) => write!(f, "{n}"),
            Value::List(l) => {
                let items: Vec<String> = l.iter().map(|s| quoted(s)).collect();
                write!(f, "[{}]", items.join(", "))
            }
        }
    }
}

/// Python's `repr` of a value from the file, for the warning about a bad one.
fn repr(v: &toml::Value) -> String {
    use toml::Value as T;
    match v {
        T::String(s) => py_repr(s),
        T::Boolean(b) => if *b { "True" } else { "False" }.into(),
        T::Array(a) => format!("[{}]", a.iter().map(repr).collect::<Vec<_>>().join(", ")),
        T::Table(t) => format!(
            "{{{}}}",
            t.iter().map(|(k, v)| format!("{}: {}", py_repr(k), repr(v))).collect::<Vec<_>>().join(", ")
        ),
        other => other.to_string(),
    }
}

/// The file's text as a table; the error names the line like Python's tomllib does.
fn parse_toml(path: &Path, text: &str) -> Result<toml::Table, ConfigError> {
    text.parse::<toml::Table>().map_err(|e| {
        let at = e.span().map(|s| {
            let before = &text[..s.start.min(text.len())];
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
            format!(" (at line {line}, column {column})")
        });
        ConfigError(format!("{} is not valid TOML: {}{}", path.display(), e.message(), at.unwrap_or_default()))
    })
}

fn io_error(what: &str, path: &Path, e: io::Error) -> ConfigError {
    ConfigError(format!("could not {what} {}: {e}", path.display()))
}

impl Config {
    /// The real thing: XDG_* variables or ~/.config, ~/.local/share and ~/.cache.
    pub fn from_env() -> Self {
        Self::with_env(Env::process())
    }

    pub fn with_env(env: Env) -> Self {
        let dir = |var: &str, fallback: &str| {
            env.get(var).map(PathBuf::from).unwrap_or_else(|| env.home().join(fallback)).join("whisperer")
        };
        let paths = Paths {
            config_dir: dir("XDG_CONFIG_HOME", ".config"),
            data_dir: dir("XDG_DATA_HOME", ".local/share"),
            cache_dir: dir("XDG_CACHE_HOME", ".cache"),
        };
        Config { paths, env, warned: Arc::default() }
    }

    /// Everything under `dir`, with an empty environment.
    pub fn for_test(dir: &Path) -> Self {
        Self::for_test_env(dir, &[])
    }

    pub fn for_test_env(dir: &Path, vars: &[(&str, &str)]) -> Self {
        let paths = Paths { config_dir: dir.join("config"), data_dir: dir.join("data"), cache_dir: dir.join("cache") };
        Config { paths, env: Env::of(vars), warned: Arc::default() }
    }

    /// The parsed config file (empty if there is none).
    pub fn load(&self) -> Result<toml::Table, ConfigError> {
        self.migrate_legacy()?;
        let path = self.paths.config_file();
        match fs::read_to_string(&path) {
            Ok(text) => parse_toml(&path, &text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(toml::Table::new()),
            Err(e) => Err(io_error("read", &path, e)),
        }
    }

    /// Effective value for `key` from env > config file > default, plus its source.
    pub fn resolve(&self, key: &str) -> Result<Resolved, ConfigError> {
        // The environment wins even over a config file that doesn't parse.
        match self.env_override(key)? {
            Some(r) => Ok(r),
            None => self.read_table(known(key)?, &self.load()?),
        }
    }

    /// The same with an already loaded config file.
    pub fn resolve_in(&self, key: &str, table: &toml::Table) -> Result<Resolved, ConfigError> {
        match self.env_override(key)? {
            Some(r) => Ok(r),
            None => self.read_table(known(key)?, table),
        }
    }

    fn env_override(&self, key: &str) -> Result<Option<Resolved>, ConfigError> {
        let name = env_name(key);
        let Some(raw) = self.env.get(&name) else { return Ok(None) };
        Ok(Some(Resolved { value: Some(parse_value(key, raw)?), source: format!("env {name}") }))
    }

    fn read_table(&self, opt: &Opt, table: &toml::Table) -> Result<Resolved, ConfigError> {
        let Some(raw) = table.get(opt.key) else {
            return Ok(Resolved { value: opt.default.clone(), source: "default".into() });
        };
        let Some(why) = problem(opt, raw) else {
            return Ok(Resolved { value: from_toml(raw), source: "config".into() });
        };
        // A bad value falls back to the default instead of crashing later.
        if lock(&self.warned).insert(opt.key.to_string()) {
            eprintln!(
                "whisperer: ignoring {} = {} in {}: {why}",
                opt.key,
                repr(raw),
                self.paths.config_file().display()
            );
        }
        Ok(Resolved { value: opt.default.clone(), source: format!("default ({} in config ignored: {why})", opt.key) })
    }

    // Typed shortcuts. Asking for a key with the wrong type is a bug and panics.
    pub fn str(&self, key: &str) -> Result<Option<String>, ConfigError> {
        Ok(match self.resolve(key)?.value {
            Some(Value::Str(s)) => Some(s),
            None => None,
            v => panic!("{key} is not a string: {v:?}"),
        })
    }
    pub fn bool(&self, key: &str) -> Result<bool, ConfigError> {
        Ok(match self.resolve(key)?.value {
            Some(Value::Bool(b)) => b,
            v => panic!("{key} is not a bool: {v:?}"),
        })
    }
    pub fn int(&self, key: &str) -> Result<i64, ConfigError> {
        Ok(match self.resolve(key)?.value {
            Some(Value::Int(n)) => n,
            v => panic!("{key} is not an int: {v:?}"),
        })
    }
    pub fn list(&self, key: &str) -> Result<Vec<String>, ConfigError> {
        Ok(match self.resolve(key)?.value {
            Some(Value::List(l)) => l,
            v => panic!("{key} is not a list: {v:?}"),
        })
    }

    /// Create the commented template on first use.
    pub fn ensure_config_file(&self) -> io::Result<PathBuf> {
        let path = self.paths.config_file();
        if !path.exists() {
            write_atomic(&path, template().as_bytes())?;
        }
        Ok(path)
    }

    /// Set (or with None, comment out) a key in the root table, keeping the rest of the file,
    /// its comments and any `[table]` sections intact.
    pub fn set_value(&self, key: &str, value: Option<&Value>) -> Result<(), ConfigError> {
        let opt = known(key)?;
        if let Some(why) = value.and_then(|v| problem(opt, &v.into())) {
            return Err(ConfigError(format!("{key} {why}")));
        }
        let path = self.ensure_config_file().map_err(|e| io_error("create", &self.paths.config_file(), e))?;
        let text = fs::read_to_string(&path).map_err(|e| io_error("read", &path, e))?;
        let mut text = text.replace("\r\n", "\n");
        parse_toml(&path, &text)?; // refuse to touch an already broken file
        let scan = scan_root(&text, opt.key);
        match value {
            None => {
                for (line_start, _, last_line_end) in scan.active.into_iter().rev() {
                    let commented = text[line_start..last_line_end]
                        .split('\n')
                        .map(|l| format!("# {l}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    text.replace_range(line_start..last_line_end, &commented);
                }
            }
            Some(v) => {
                let line = format!("{} = {v}", opt.key);
                if let Some(&(line_start, val_end, _)) = scan.active.first() {
                    text.replace_range(line_start..val_end, &line);
                } else if let Some((line_start, line_end)) = scan.commented {
                    text.replace_range(line_start..line_end, &line);
                } else {
                    text = insert_in_root(&text, scan.root_end, &line);
                }
            }
        }
        parse_toml(&path, &text)?; // never write a broken file
        write_atomic(&path, text.as_bytes()).map_err(|e| io_error("write", &path, e))
    }

    /// Fold the old settings.json (device only) into config.toml.
    fn migrate_legacy(&self) -> Result<(), ConfigError> {
        let path = self.paths.legacy_settings();
        if !path.exists() {
            return Ok(());
        }
        let text = fs::read_to_string(&path).map_err(|e| io_error("read", &path, e))?;
        let old = serde_json::from_str::<serde_json::Value>(&text).ok();
        for (key, v) in old.as_ref().and_then(|v| v.as_object()).into_iter().flatten() {
            let Some(opt) = option(key) else { continue };
            // A value the file can't hold any more is dropped rather than blocking every start.
            if let Some(value) = legacy_value(opt, v) {
                self.set_value(key, Some(&value))?;
            }
        }
        // Removed last, so a failed write is tried again next time (Python deletes it first).
        fs::remove_file(&path).map_err(|e| io_error("remove", &path, e))
    }

    /// Merge keyterms from the CLI (comma-separated), the config file's `keyterms` list and a file
    /// with one term per line (default keyterms.txt). `#` at the start of a line or after a space
    /// starts a comment, so C# and F# survive.
    pub fn load_keyterms(
        &self,
        cli: &[String],
        file: Option<&Path>,
        config_terms: &[String],
    ) -> io::Result<Vec<String>> {
        let mut terms: Vec<String> = cli.iter().flat_map(|t| t.split(',')).map(|p| p.trim().to_string()).collect();
        terms.extend(config_terms.iter().cloned());
        let path = file.map_or_else(|| self.paths.keyterms_file(), Path::to_path_buf);
        match fs::read_to_string(&path) {
            Ok(text) => terms.extend(split_lines(&text).filter_map(keyterm_on_line).map(String::from)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut seen = HashSet::new();
        Ok(terms.into_iter().filter(|t| !t.is_empty() && seen.insert(t.clone())).collect())
    }

    /// The key terms from keyterms.txt and the config list, whether or not `use_keyterms` is on.
    pub fn keyterms(&self) -> Result<Vec<String>, ConfigError> {
        let listed = self.list("keyterms")?;
        self.load_keyterms(&[], None, &listed).map_err(|e| ConfigError(format!("could not read the key terms: {e}")))
    }
}

struct RootScan {
    /// Byte offset where the first `[table]` / `[[array]]` header line starts, or `text.len()`.
    root_end: usize,
    /// `(line_start, value_end, last_line_end)` for active root-table definitions of the key.
    active: Vec<(usize, usize, usize)>,
    /// `(line_start, line_end)` of the first commented `# key = ...` line in the root table.
    commented: Option<(usize, usize)>,
}

fn is_bare_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn skip_hspace(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    pos
}

fn skip_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() {
        match bytes[pos] {
            b' ' | b'\t' | b'\n' | b'\r' => pos += 1,
            b'#' => {
                while pos < bytes.len() && bytes[pos] != b'\n' {
                    pos += 1;
                }
            }
            _ => break,
        }
    }
    pos
}

fn line_end(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos] != b'\n' {
        pos += 1;
    }
    pos
}

fn scan_basic_string(bytes: &[u8], mut pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b'"') {
        return None;
    }
    pos += 1;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => {
                if pos + 1 >= bytes.len() || bytes[pos + 1] == b'\n' {
                    return None;
                }
                pos += 2;
            }
            b'"' => return Some(pos + 1),
            b'\n' => return None,
            _ => pos += 1,
        }
    }
    None
}

fn scan_literal_string(bytes: &[u8], mut pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b'\'') {
        return None;
    }
    pos += 1;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\'' => return Some(pos + 1),
            b'\n' => return None,
            _ => pos += 1,
        }
    }
    None
}

fn scan_multiline_string(bytes: &[u8], mut pos: usize, quote: u8, escapes: bool) -> Option<usize> {
    if bytes.get(pos..pos + 3) != Some(&[quote, quote, quote]) {
        return None;
    }
    pos += 3;
    while pos < bytes.len() {
        if escapes && bytes[pos] == b'\\' {
            if pos + 1 >= bytes.len() {
                return None;
            }
            pos += 2;
            continue;
        }
        if bytes[pos] == quote {
            let mut run = 1;
            while pos + run < bytes.len() && bytes[pos + run] == quote {
                run += 1;
            }
            if run >= 3 {
                return (run <= 5).then_some(pos + run);
            }
            pos += run;
            continue;
        }
        pos += 1;
    }
    None
}

fn scan_key(text: &str, mut pos: usize) -> Option<(usize, Option<&str>)> {
    let bytes = text.as_bytes();
    let mut parts = 0usize;
    let mut first = None;
    loop {
        let start = pos;
        let part = match *bytes.get(pos)? {
            b'"' => {
                let end = scan_basic_string(bytes, pos)?;
                let inner = &text[start + 1..end - 1];
                pos = end;
                (!inner.contains('\\')).then_some(inner)
            }
            b'\'' => {
                let end = scan_literal_string(bytes, pos)?;
                let inner = &text[start + 1..end - 1];
                pos = end;
                Some(inner)
            }
            b if is_bare_key_byte(b) => {
                while pos < bytes.len() && is_bare_key_byte(bytes[pos]) {
                    pos += 1;
                }
                Some(&text[start..pos])
            }
            _ => return None,
        };
        parts += 1;
        if parts == 1 {
            first = part;
        }
        let next = skip_hspace(bytes, pos);
        if bytes.get(next) == Some(&b'.') {
            pos = skip_hspace(bytes, next + 1);
            continue;
        }
        return Some((pos, (parts == 1).then_some(first).flatten()));
    }
}

fn scan_value(text: &str, pos: usize, nested: bool) -> Option<usize> {
    let bytes = text.as_bytes();
    match *bytes.get(pos)? {
        b'"' => {
            if bytes.get(pos..pos + 3) == Some(b"\"\"\"") {
                scan_multiline_string(bytes, pos, b'"', true)
            } else {
                scan_basic_string(bytes, pos)
            }
        }
        b'\'' => {
            if bytes.get(pos..pos + 3) == Some(b"'''") {
                scan_multiline_string(bytes, pos, b'\'', false)
            } else {
                scan_literal_string(bytes, pos)
            }
        }
        b'[' => {
            let mut p = pos + 1;
            loop {
                p = skip_ws_and_comments(bytes, p);
                match *bytes.get(p)? {
                    b']' => return Some(p + 1),
                    _ => {
                        p = scan_value(text, p, true)?;
                        p = skip_ws_and_comments(bytes, p);
                        match *bytes.get(p)? {
                            b',' => p += 1,
                            b']' => return Some(p + 1),
                            _ => return None,
                        }
                    }
                }
            }
        }
        b'{' => {
            let mut p = pos + 1;
            loop {
                p = skip_ws_and_comments(bytes, p);
                match *bytes.get(p)? {
                    b'}' => return Some(p + 1),
                    _ => {
                        let (after_key, _) = scan_key(text, p)?;
                        p = skip_hspace(bytes, after_key);
                        if bytes.get(p) != Some(&b'=') {
                            return None;
                        }
                        p = skip_hspace(bytes, p + 1);
                        p = scan_value(text, p, true)?;
                        p = skip_ws_and_comments(bytes, p);
                        match *bytes.get(p)? {
                            b',' => p += 1,
                            b'}' => return Some(p + 1),
                            _ => return None,
                        }
                    }
                }
            }
        }
        _ => {
            let mut p = pos;
            while p < bytes.len() {
                match bytes[p] {
                    b'\n' | b'#' => break,
                    b',' | b']' | b'}' if nested => break,
                    _ => p += 1,
                }
            }
            while p > pos && matches!(bytes[p - 1], b' ' | b'\t') {
                p -= 1;
            }
            (p > pos).then_some(p)
        }
    }
}

/// Scan only the root table of a TOML document (stopping at the first `[table]` / `[[array]]`
/// header outside strings and comments).
fn scan_root(text: &str, target: &str) -> RootScan {
    let bytes = text.as_bytes();
    let mut pos = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let mut active = Vec::new();
    let mut commented = None;
    let mut root_end = bytes.len();

    while pos < bytes.len() {
        let stmt_line_start = pos;
        pos = skip_hspace(bytes, pos);
        if pos >= bytes.len() {
            break;
        }
        match bytes[pos] {
            b'\n' => pos += 1,
            b'#' => {
                let end = line_end(bytes, pos);
                if commented.is_none() {
                    let after_hash = text[pos + 1..end].trim_start_matches([' ', '\t']);
                    if let Some(rest) = after_hash.strip_prefix(target)
                        && rest.trim_start_matches([' ', '\t']).starts_with('=')
                    {
                        commented = Some((stmt_line_start, end));
                    }
                }
                pos = (end + 1).min(bytes.len());
            }
            b'[' => {
                root_end = stmt_line_start;
                break;
            }
            _ => {
                let Some((after_key, single_key)) = scan_key(text, pos) else {
                    break;
                };
                let eq = skip_hspace(bytes, after_key);
                if bytes.get(eq) != Some(&b'=') {
                    break;
                }
                let val_start = skip_hspace(bytes, eq + 1);
                let Some(val_end) = scan_value(text, val_start, false) else {
                    break;
                };
                let end = line_end(bytes, val_end);
                if single_key == Some(target) {
                    active.push((stmt_line_start, val_end, end));
                }
                pos = (end + 1).min(bytes.len());
            }
        }
    }

    RootScan { root_end, active, commented }
}

/// Insert `line` at the end of the root table, right before any blank lines preceding `[table]`.
fn insert_in_root(text: &str, root_end: usize, line: &str) -> String {
    let root = &text[..root_end];
    let rest = &text[root_end..];
    let mut split = root.len();
    while split > 0 {
        let without_nl = root[..split].strip_suffix('\n').unwrap_or(&root[..split]);
        let line_start = without_nl.rfind('\n').map_or(0, |i| i + 1);
        if without_nl[line_start..].bytes().all(|b| b == b' ' || b == b'\t') {
            split = line_start;
        } else {
            break;
        }
    }
    let head = &root[..split];
    let gap = &root[split..];
    let mut out = String::with_capacity(text.len() + line.len() + 2);
    out.push_str(head);
    if !head.strip_prefix('\u{feff}').unwrap_or(head).is_empty() && !head.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(line);
    out.push('\n');
    if !rest.is_empty() {
        out.push_str(gap);
        out.push_str(rest);
    }
    out
}

fn legacy_value(opt: &Opt, v: &serde_json::Value) -> Option<Value> {
    let value = match (opt.kind, v) {
        (Kind::Str, serde_json::Value::String(s)) => Value::Str(s.clone()),
        (Kind::Bool, serde_json::Value::Bool(b)) => Value::Bool(*b),
        (Kind::Int, serde_json::Value::Number(n)) => Value::Int(n.as_i64()?),
        (Kind::List, serde_json::Value::Array(a)) => {
            Value::List(a.iter().map(|x| x.as_str().map(String::from)).collect::<Option<_>>()?)
        }
        _ => return None,
    };
    problem(opt, &(&value).into()).is_none().then_some(value)
}

/// Python's `str.splitlines`: besides \n and \r it breaks at a few control and Unicode separators.
fn split_lines(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c| matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c'..='\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'))
}

/// The key term on a line of keyterms.txt; `#` at the start of a line or after a space starts a
/// comment, so C# and F# survive. None for blank lines and comments.
pub fn keyterm_on_line(line: &str) -> Option<&str> {
    let mut prev_space = true;
    let end = line
        .char_indices()
        .find(|&(_, c)| {
            let comment = c == '#' && prev_space;
            prev_space = c.is_whitespace();
            comment
        })
        .map_or(line.len(), |(i, _)| i);
    Some(line[..end].trim()).filter(|t| !t.is_empty())
}

/// The commented file written on first use: every option with its help, env name and default.
fn template() -> String {
    let mut out = String::from(
        "# whisperer configuration.\n\
         # Precedence: command-line flag > WHISPERER_* env var > this file > built-in default.\n\
         # Uncomment a line to change it. `whisperer config` shows the effective values.\n\n",
    );
    for opt in options() {
        let default = opt.default.clone().unwrap_or(Value::Str(String::new()));
        out.push_str(&format!("# {}  (env {})\n# {} = {default}\n\n", opt.help, env_name(opt.key), opt.key));
    }
    out.pop(); // the last option is followed by one newline, not a blank line
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn cfg() -> (tempfile::TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::for_test(dir.path());
        (dir, c)
    }

    fn write_config(c: &Config, text: &str) {
        fs::create_dir_all(&c.paths.config_dir).unwrap();
        fs::write(c.paths.config_file(), text).unwrap();
    }

    fn s(v: &str) -> Value {
        Value::Str(v.into())
    }

    #[test]
    fn multiline_text_round_trips_and_unsets() {
        let (_d, c) = cfg();
        let guide = "line one\n\twith \"quotes\", a \\ backslash, ä, ö and \u{7f}\u{1}";
        c.set_value("cleanup_guide_text", Some(&s(guide))).unwrap();
        c.set_value("cleanup_guide", Some(&Value::Bool(false))).unwrap();
        let table = c.load().unwrap();
        assert_eq!(table["cleanup_guide_text"].as_str(), Some(guide));
        assert_eq!(table["cleanup_guide"].as_bool(), Some(false));
        c.set_value("cleanup_guide_text", None).unwrap();
        assert!(!c.load().unwrap().contains_key("cleanup_guide_text"));
        assert_eq!(c.resolve("cleanup_guide_text").unwrap().value, None);
    }

    #[test]
    fn bad_config_values_fall_back_to_defaults_and_warn_once() {
        let (_d, c) = cfg();
        write_config(
            &c,
            "cleanup_routing = \"fastest\"\nhistory_size = \"200\"\nmode = \"hold\"\nkeyterms = [1]\nsounds = 1\n",
        );
        let r = c.resolve("cleanup_routing").unwrap();
        assert_eq!(r.value, Some(s("auto")));
        assert_eq!(
            r.source,
            "default (cleanup_routing in config ignored: must be one of: auto, latency, price, balanced)"
        );
        assert_eq!(c.resolve("history_size").unwrap().value, Some(Value::Int(200)));
        assert_eq!(c.resolve("mode").unwrap(), Resolved { value: Some(s("hold")), source: "config".into() });
        assert!(c.resolve("keyterms").unwrap().source.contains("must be a list of strings"));
        assert!(c.resolve("sounds").unwrap().source.contains("must be a bool"));
        c.resolve("cleanup_routing").unwrap();
        assert_eq!(lock(&c.warned).len(), 4); // cleanup_routing, history_size, keyterms, sounds: once each
    }

    #[test]
    fn config_value_checks_match_python() {
        let (_d, c) = cfg();
        write_config(&c, "history_size = -1\nmeeting_chunk_seconds = 30\nmax_record_seconds = 1.5\nlanguage = 5\n");
        let why = |k: &str| c.resolve(k).unwrap().source;
        assert!(why("history_size").ends_with("must be a whole number)"));
        assert!(why("meeting_chunk_seconds").ends_with("must be between 60 and 900)"));
        assert!(why("max_record_seconds").ends_with("must be a whole number)"));
        assert!(why("language").ends_with("must be a str)"));
    }

    #[test]
    fn invalid_values_are_rejected() {
        let (_d, c) = cfg();
        let err = |r: Result<(), ConfigError>| r.unwrap_err().0;
        assert_eq!(
            err(c.set_value("cleanup_routing", Some(&s("fastest")))),
            "cleanup_routing must be one of: auto, latency, price, balanced"
        );
        assert_eq!(err(c.set_value("history_size", Some(&Value::Int(-5)))), "history_size must be a whole number");
        assert_eq!(err(c.set_value("sounds", Some(&s("yes")))), "sounds must be a bool");
        assert!(err(c.set_value("nope", None)).contains("unknown option"));
        assert_eq!(parse_value("insert", "teleport").unwrap_err().0, "insert must be one of: paste, type");
        for (seconds, fine) in [("59", false), ("60", true), ("900", true), ("901", false)] {
            assert_eq!(parse_value("meeting_chunk_seconds", seconds).is_ok(), fine, "{seconds}");
        }
        assert!(!c.paths.config_file().exists(), "a refused value must not even create the file");
    }

    #[test]
    fn parse_value_by_kind() {
        assert_eq!(parse_value("trim_silence", " Yes ").unwrap(), Value::Bool(true));
        assert_eq!(parse_value("trim_silence", "OFF").unwrap(), Value::Bool(false));
        assert_eq!(parse_value("trim_silence", "maybe").unwrap_err().0, "trim_silence must be true or false");
        assert_eq!(parse_value("history_size", " 50 ").unwrap(), Value::Int(50));
        assert_eq!(parse_value("history_size", "lots").unwrap_err().0, "history_size must be a whole number");
        assert_eq!(parse_value("history_size", "-1").unwrap_err().0, "history_size can't be negative");
        assert_eq!(parse_value("max_record_seconds", "-5").unwrap_err().0, "max_record_seconds can't be negative");
        assert_eq!(
            parse_value("meeting_chunk_seconds", "901").unwrap_err().0,
            "meeting_chunk_seconds must be between 60 and 900"
        );
        assert_eq!(
            parse_value("keyterms", " a, ,b ,C# ").unwrap(),
            Value::List(vec!["a".into(), "b".into(), "C#".into()])
        );
        assert_eq!(parse_value("language", "fi").unwrap(), s("fi"));
    }

    #[test]
    fn precedence_env_then_file_then_default() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::for_test_env(dir.path(), &[("WHISPERER_MODE", "hold"), ("WHISPERER_HISTORY_SIZE", "7")]);
        write_config(&c, "mode = \"toggle\"\nhistory_size = 5\nlanguage = \"fi\"\n");
        assert_eq!(
            c.resolve("mode").unwrap(),
            Resolved { value: Some(s("hold")), source: "env WHISPERER_MODE".into() }
        );
        assert_eq!(c.int("history_size").unwrap(), 7);
        assert_eq!(c.resolve("language").unwrap(), Resolved { value: Some(s("fi")), source: "config".into() });
        assert_eq!(c.resolve("insert").unwrap(), Resolved { value: Some(s("paste")), source: "default".into() });
        assert_eq!(c.str("language").unwrap().as_deref(), Some("fi"));
        assert!(c.bool("sounds").unwrap());
    }

    #[test]
    fn bad_environment_value_is_an_error_but_empty_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::for_test_env(dir.path(), &[("WHISPERER_MODE", "sideways"), ("WHISPERER_INSERT", "")]);
        assert_eq!(c.resolve("mode").unwrap_err().0, "mode must be one of: toggle, hold");
        assert_eq!(c.resolve("insert").unwrap().source, "default");
    }

    #[test]
    fn environment_wins_over_a_config_file_that_does_not_parse() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::for_test_env(dir.path(), &[("WHISPERER_MODE", "hold")]);
        write_config(&c, "not = [valid toml\n");
        assert_eq!(c.str("mode").unwrap().as_deref(), Some("hold"));
        assert!(c.resolve("insert").is_err());
    }

    #[test]
    fn broken_toml_names_file_and_position() {
        let (_d, c) = cfg();
        write_config(&c, "language = \"fi\"\nnot = [valid toml\n");
        let msg = c.load().unwrap_err().0;
        assert!(msg.contains("config.toml is not valid TOML: "), "{msg}");
        assert!(msg.contains("(at line 2, column "), "{msg}");
        assert!(c.set_value("language", Some(&s("en"))).is_err());
        assert_eq!(fs::read_to_string(c.paths.config_file()).unwrap(), "language = \"fi\"\nnot = [valid toml\n");
    }

    #[test]
    fn keyterm_lines_and_comments() {
        assert_eq!(keyterm_on_line("C#"), Some("C#"));
        assert_eq!(keyterm_on_line("F#  # functional"), Some("F#"));
        assert_eq!(keyterm_on_line("Kvasir #name"), Some("Kvasir"));
        assert_eq!(keyterm_on_line("  # whole line"), None);
        assert_eq!(keyterm_on_line("#x"), None);
        assert_eq!(keyterm_on_line("   "), None);
        assert_eq!(keyterm_on_line("Ääkkönen\t#ö"), Some("Ääkkönen"));
    }

    #[test]
    fn load_keyterms_merges_and_dedupes_in_order() {
        let (_d, c) = cfg();
        let file = c.paths.config_dir.join("k.txt");
        fs::create_dir_all(&c.paths.config_dir).unwrap();
        fs::write(&file, "# languages\nC#\r\nF#  # functional\nKvasir #name\n\nrow\u{2028}Ääkkönen\nKvasir\n").unwrap();
        let cli = vec!["Anna, Kvasir,,".to_string()];
        let got = c.load_keyterms(&cli, Some(&file), &["Bo".into(), "Anna".into()]).unwrap();
        assert_eq!(got, ["Anna", "Kvasir", "Bo", "C#", "F#", "row", "Ääkkönen"]);
        // No file at all is fine; the default one is keyterms.txt in the config dir.
        assert_eq!(c.load_keyterms(&[], None, &[]).unwrap(), Vec::<String>::new());
        fs::write(c.paths.keyterms_file(), "Default\n").unwrap();
        write_config(&c, "keyterms = [\"Listed\"]\n");
        assert_eq!(c.keyterms().unwrap(), ["Listed", "Default"]);
    }

    #[test]
    fn max_record_seconds_round_trips() {
        let (_d, c) = cfg();
        assert_eq!(c.resolve("max_record_seconds").unwrap().value, Some(Value::Int(600)));
        c.set_value("max_record_seconds", Some(&Value::Int(120))).unwrap();
        assert_eq!(
            c.resolve("max_record_seconds").unwrap(),
            Resolved { value: Some(Value::Int(120)), source: "config".into() }
        );
        c.set_value("max_record_seconds", Some(&Value::Int(0))).unwrap();
        assert_eq!(c.int("max_record_seconds").unwrap(), 0);
    }

    #[test]
    fn writes_are_private_and_leave_no_temp_files() {
        let (_d, c) = cfg();
        c.set_value("language", Some(&s("fi"))).unwrap();
        let path = c.paths.config_file();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let names: Vec<_> = fs::read_dir(&c.paths.config_dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["config.toml"]);
    }

    #[test]
    fn symlinked_config_stays_a_symlink() {
        let (d, c) = cfg();
        let dotfiles = d.path().join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let real = dotfiles.join("config.toml");
        fs::write(&real, "language = \"en\"\n").unwrap();
        fs::create_dir_all(&c.paths.config_dir).unwrap();
        std::os::unix::fs::symlink(&real, c.paths.config_file()).unwrap();
        c.set_value("language", Some(&s("fi"))).unwrap();
        assert!(fs::symlink_metadata(c.paths.config_file()).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "language = \"fi\"\n");
        assert_eq!(fs::read_dir(&dotfiles).unwrap().count(), 1);
    }

    #[test]
    fn editing_keeps_comments_unknown_keys_and_places_the_line() {
        let (_d, c) = cfg();
        c.ensure_config_file().unwrap();
        let template = fs::read_to_string(c.paths.config_file()).unwrap();
        c.set_value("hotkey", Some(&s("<f13>"))).unwrap();
        let edited = fs::read_to_string(c.paths.config_file()).unwrap();
        // Only the commented `# hotkey = ...` line turned into the active one.
        assert_eq!(edited, template.replace("# hotkey = \"<ctrl>+<alt>+<space>\"", "hotkey = \"<f13>\""));

        write_config(&c, "# mine\nfuture_option = 1\nmodel = \"a/b\"\n  \n[extra]\nx = 2\n");
        c.set_value("model", Some(&s("c/d"))).unwrap();
        c.set_value("language", Some(&s("fi"))).unwrap();
        c.set_value("model", None).unwrap();
        assert_eq!(
            fs::read_to_string(c.paths.config_file()).unwrap(),
            "# mine\nfuture_option = 1\n# model = \"c/d\"\nlanguage = \"fi\"\n  \n[extra]\nx = 2\n"
        );
        assert_eq!(c.str("language").unwrap().as_deref(), Some("fi"));
        assert_eq!(c.load().unwrap()["extra"]["x"].as_integer(), Some(2));
    }

    #[test]
    fn set_value_handles_multiline_indented_and_table_scoped_keys() {
        let (_d, c) = cfg();
        // Multi-line array: update replaces entire span, unset comments every line.
        write_config(&c, "keyterms = [\n  \"A\",\n  \"B\",\n]\nmodel = \"a/b\"\n");
        c.set_value("keyterms", Some(&Value::List(vec!["C".into()]))).unwrap();
        assert_eq!(c.list("keyterms").unwrap(), ["C"]);
        assert_eq!(fs::read_to_string(c.paths.config_file()).unwrap(), "keyterms = [\"C\"]\nmodel = \"a/b\"\n");

        write_config(&c, "keyterms = [\n  \"A\",\n  \"B\",\n]\nmodel = \"a/b\"\n");
        c.set_value("keyterms", None).unwrap();
        assert_eq!(
            fs::read_to_string(c.paths.config_file()).unwrap(),
            "# keyterms = [\n#   \"A\",\n#   \"B\",\n# ]\nmodel = \"a/b\"\n"
        );
        assert!(c.list("keyterms").unwrap().is_empty());

        // Multi-line basic and literal strings containing fake keys and fake table headers.
        write_config(
            &c,
            "cleanup_guide_text = \"\"\"\nmodel = \"fake\"\n[extra]\nlanguage = \"fake\"\n\"\"\"\n  model = \"a/b\"\n",
        );
        // Setting indented `model` must not touch the fake `model` inside the triple-quoted string.
        c.set_value("model", Some(&s("c/d"))).unwrap();
        assert_eq!(c.str("model").unwrap().as_deref(), Some("c/d"));
        assert_eq!(
            c.str("cleanup_guide_text").unwrap().as_deref(),
            Some("model = \"fake\"\n[extra]\nlanguage = \"fake\"\n")
        );
        // Updating the multi-line string replaces its entire span cleanly.
        c.set_value("cleanup_guide_text", Some(&s("short"))).unwrap();
        assert_eq!(c.str("cleanup_guide_text").unwrap().as_deref(), Some("short"));
        assert_eq!(c.str("model").unwrap().as_deref(), Some("c/d"));

        // Unsetting a multi-line literal string comments out every line of it.
        write_config(&c, "cleanup_guide_text = '''\nline 1\nline 2\n'''\nmodel = \"a/b\"\n");
        c.set_value("cleanup_guide_text", None).unwrap();
        assert_eq!(
            fs::read_to_string(c.paths.config_file()).unwrap(),
            "# cleanup_guide_text = '''\n# line 1\n# line 2\n# '''\nmodel = \"a/b\"\n"
        );
        assert_eq!(c.str("cleanup_guide_text").unwrap(), None);

        // Same-named keys inside `[extra]` are never touched by root set/unset, and new root
        // keys land before `[extra]`.
        write_config(&c, "  model = \"root/m\"\n\n[extra]\nmodel = \"extra/m\"\nlanguage = \"sv\"\n");
        c.set_value("language", Some(&s("fi"))).unwrap();
        c.set_value("model", Some(&s("root/m2"))).unwrap();
        let table = c.load().unwrap();
        assert_eq!(table["model"].as_str(), Some("root/m2"));
        assert_eq!(table["language"].as_str(), Some("fi"));
        assert_eq!(table["extra"]["model"].as_str(), Some("extra/m"));
        assert_eq!(table["extra"]["language"].as_str(), Some("sv"));
        c.set_value("model", None).unwrap();
        c.set_value("language", None).unwrap();
        let table = c.load().unwrap();
        assert!(!table.contains_key("model") && !table.contains_key("language"));
        assert_eq!(table["extra"]["model"].as_str(), Some("extra/m"));
        assert_eq!(table["extra"]["language"].as_str(), Some("sv"));
        // Unsetting a key that only exists in `[extra]` leaves `[extra]` intact.
        c.set_value("language", None).unwrap();
        assert_eq!(c.load().unwrap()["extra"]["language"].as_str(), Some("sv"));

        // A file starting with `[extra]` (and containing a commented `# language = ...` inside
        // `[extra]`) still inserts the root key before `[extra]`.
        write_config(&c, "[extra]\n# language = \"en\"\nx = 2\n");
        c.set_value("language", Some(&s("fi"))).unwrap();
        assert_eq!(
            fs::read_to_string(c.paths.config_file()).unwrap(),
            "language = \"fi\"\n[extra]\n# language = \"en\"\nx = 2\n"
        );
        assert_eq!(c.str("language").unwrap().as_deref(), Some("fi"));

        // Leading UTF-8 BOM: existing root keys update/unset in place and new keys stay in root.
        write_config(&c, "\u{feff}model = \"a/b\"\n\n[extra]\nx = 2\n");
        c.set_value("model", Some(&s("c/d"))).unwrap();
        c.set_value("language", Some(&s("fi"))).unwrap();
        assert_eq!(c.str("model").unwrap().as_deref(), Some("c/d"));
        assert_eq!(c.str("language").unwrap().as_deref(), Some("fi"));
        assert_eq!(c.load().unwrap()["extra"]["x"].as_integer(), Some(2));
        c.set_value("model", None).unwrap();
        assert!(!c.load().unwrap().contains_key("model"));
        assert_eq!(c.str("model").unwrap().as_deref(), Some(crate::DEFAULT_MODEL));

        // Leading UTF-8 BOM immediately before `[extra]`: new root key lands right after BOM.
        write_config(&c, "\u{feff}[extra]\nx = 2\n");
        c.set_value("language", Some(&s("fi"))).unwrap();
        assert_eq!(fs::read_to_string(c.paths.config_file()).unwrap(), "\u{feff}language = \"fi\"\n[extra]\nx = 2\n");
        assert_eq!(c.str("language").unwrap().as_deref(), Some("fi"));
    }

    #[test]
    fn template_lists_every_option_and_uncommented_it_yields_the_defaults() {
        let (_d, c) = cfg();
        let text = template();
        assert!(text.starts_with("# whisperer configuration.\n# Precedence: command-line flag"));
        assert!(text.ends_with("\n") && !text.ends_with("\n\n"));
        assert!(text.contains(
            "# global hotkey in pynput syntax  (env WHISPERER_HOTKEY)\n# hotkey = \"<ctrl>+<alt>+<space>\"\n"
        ));
        assert!(text.contains("# language = \"\"\n")); // an unset option is shown empty
        assert!(text.contains("# keyterms = []\n"));
        assert!(text.contains("# bench_models = [\"microsoft/mai-transcribe-2.5\", \"elevenlabs/scribe-v3\","));
        assert!(c.load().unwrap().is_empty()); // all commented
        let active: String = text
            .lines()
            .filter(|l| options().iter().any(|o| l.starts_with(&format!("# {} = ", o.key))))
            .map(|l| format!("{}\n", &l[2..]))
            .collect();
        write_config(&c, &active);
        let table = c.load().unwrap();
        for opt in options() {
            let r = c.resolve_in(opt.key, &table).unwrap();
            assert_eq!(r.source, "config", "{}", opt.key);
            assert_eq!(r.value, opt.default.clone().or(Some(s(""))), "{}", opt.key);
        }
    }

    #[test]
    fn every_default_is_valid_and_every_key_has_a_help_and_env_name() {
        assert_eq!(cfg().1.str("data_policy").unwrap().as_deref(), Some("zdr")); // privacy: never by accident
        for opt in options() {
            if let Some(d) = &opt.default {
                assert_eq!(problem(opt, &d.into()), None, "{}", opt.key);
            }
            assert!(!opt.help.is_empty());
            assert_eq!(option(opt.key).map(|o| o.key), Some(opt.key));
        }
        assert_eq!(env_name("max_record_seconds"), "WHISPERER_MAX_RECORD_SECONDS");
        assert_eq!(options().len(), 32);
    }

    #[test]
    fn values_display_as_toml() {
        assert_eq!(s("Hyvää \"päivää\"\n").to_string(), "\"Hyvää \\\"päivää\\\"\\n\"");
        assert_eq!(s("\u{7f}").to_string(), "\"\\u007f\"");
        assert_eq!(Value::Bool(true).to_string(), "true");
        assert_eq!(Value::Int(600).to_string(), "600");
        assert_eq!(Value::List(vec!["a".into(), "ö".into()]).to_string(), "[\"a\", \"ö\"]");
        assert_eq!(Value::List(vec![]).to_string(), "[]");
    }

    #[test]
    fn python_repr_in_warnings() {
        assert_eq!(repr(&toml::Value::String("it's".into())), "\"it's\"");
        assert_eq!(repr(&toml::Value::String("a'b\"c\n".into())), "'a\\'b\"c\\n'");
        assert_eq!(repr(&toml::Value::Boolean(true)), "True");
        assert_eq!(repr(&toml::Value::Array(vec![toml::Value::Integer(1), "x".into()])), "[1, 'x']");
    }

    #[test]
    fn legacy_settings_json_is_folded_into_the_config() {
        let (_d, c) = cfg();
        fs::create_dir_all(&c.paths.config_dir).unwrap();
        fs::write(
            c.paths.legacy_settings(),
            r#"{"device": "MacBook Pro Mic", "mode": "sideways", "bogus": 1, "sounds": false}"#,
        )
        .unwrap();
        let table = c.load().unwrap();
        assert_eq!(table["device"].as_str(), Some("MacBook Pro Mic"));
        assert_eq!(table["sounds"].as_bool(), Some(false));
        assert!(!table.contains_key("mode") && !table.contains_key("bogus"));
        assert!(!c.paths.legacy_settings().exists());
        assert_eq!(c.str("device").unwrap().as_deref(), Some("MacBook Pro Mic"));
    }

    #[test]
    fn unreadable_legacy_settings_are_removed_and_change_nothing() {
        let (_d, c) = cfg();
        fs::create_dir_all(&c.paths.config_dir).unwrap();
        for junk in ["{not json", "[1, 2]", "null"] {
            fs::write(c.paths.legacy_settings(), junk).unwrap();
            assert!(c.load().unwrap().is_empty());
            assert!(!c.paths.legacy_settings().exists());
        }
        assert!(!c.paths.config_file().exists());
    }

    #[test]
    fn reads_what_python_wrote() {
        let (_d, c) = cfg();
        // Python's json.dumps(ensure_ascii=False) lines, and the stock comments.
        write_config(
            &c,
            "# whisperer configuration.\n# language = \"\"\nlanguage = \"fi\"\nkeyterms = [\"Kvasir\", \"Ääkkönen\"]\nhistory_size = 0\ncleanup = true\n",
        );
        assert_eq!(c.list("keyterms").unwrap(), ["Kvasir", "Ääkkönen"]);
        assert_eq!(c.int("history_size").unwrap(), 0);
        assert!(c.bool("cleanup").unwrap());
        c.set_value("language", None).unwrap();
        assert!(fs::read_to_string(c.paths.config_file()).unwrap().contains("\n# language = \"fi\"\n"));
        assert_eq!(c.resolve("language").unwrap().value, None);
    }

    #[test]
    fn paths_follow_xdg_variables_then_home() {
        let c = Config::with_env(Env::of(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "/data")]));
        assert_eq!(c.paths.config_file(), Path::new("/home/u/.config/whisperer/config.toml"));
        assert_eq!(c.paths.history_file(), Path::new("/data/whisperer/history.jsonl"));
        assert_eq!(c.paths.cache_dir, Path::new("/home/u/.cache/whisperer"));
    }
}
