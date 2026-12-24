//! Paths, the config file and keyterm loading.
//!
//! Settings live in ~/.config/whisperer/config.toml. Precedence for every option:
//! command-line flag > WHISPERER_* environment variable > config file > built-in default.
//!
//! Nothing here is global: everything that needs paths or settings is handed a [`Config`]
//! (cheap to clone), and tests make one with [`Config::for_test`].

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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
        Env(Arc::new(
            std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect(),
        ))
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

/// Every config key, in display order.
pub fn options() -> &'static [Opt] {
    todo!()
}

pub fn option(_key: &str) -> Option<&'static Opt> {
    todo!()
}

pub fn env_name(key: &str) -> String {
    format!("WHISPERER_{}", key.to_uppercase())
}

/// Parse a value given on the command line or in the environment.
pub fn parse_value(_key: &str, _raw: &str) -> Result<Value, ConfigError> {
    todo!()
}

impl fmt::Display for Value {
    /// As it would be written in config.toml.
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        todo!()
    }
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
        todo!()
    }

    /// Effective value for `key` from env > config file > default, plus its source.
    pub fn resolve(&self, key: &str) -> Result<Resolved, ConfigError> {
        self.resolve_in(key, &self.load()?)
    }

    /// The same with an already loaded config file.
    pub fn resolve_in(&self, _key: &str, _table: &toml::Table) -> Result<Resolved, ConfigError> {
        todo!()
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
    pub fn ensure_config_file(&self) -> std::io::Result<PathBuf> {
        todo!()
    }

    /// Set (or with None, comment out) a key, keeping the rest of the file and its comments intact.
    pub fn set_value(&self, _key: &str, _value: Option<&Value>) -> Result<(), ConfigError> {
        todo!()
    }

    /// Merge keyterms from the CLI (comma-separated), the config file's `keyterms` list and a file
    /// with one term per line (default keyterms.txt).
    pub fn load_keyterms(
        &self,
        _cli: &[String],
        _file: Option<&Path>,
        _config_terms: &[String],
    ) -> std::io::Result<Vec<String>> {
        todo!()
    }

    /// The key terms from keyterms.txt and the config list, whether or not `use_keyterms` is on.
    pub fn keyterms(&self) -> Result<Vec<String>, ConfigError> {
        let listed = self.list("keyterms")?;
        self.load_keyterms(&[], None, &listed).map_err(|e| ConfigError(format!("could not read the key terms: {e}")))
    }
}

/// The key term on a line of keyterms.txt; `#` at the start of a line or after a space starts a
/// comment, so C# and F# survive. None for blank lines and comments.
pub fn keyterm_on_line(_line: &str) -> Option<&str> {
    todo!()
}
