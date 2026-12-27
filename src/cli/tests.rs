use std::fs;

use super::*;
use crate::devices::InputDevice;
use crate::engine::{Callback, Dictation, InsertError, Listener};
use crate::openrouter::fake::{FakeHttp, error_reply, reply};
use crate::openrouter::{ApiError, SttRequest, Transcript};
use crate::sounds::Sound;
use crate::util::lock;

fn mics() -> Vec<InputDevice> {
    let mic =
        |id, name: &str, is_default| InputDevice { id, name: name.into(), channels: 1, is_default, uid: "".into() };
    vec![mic(3, "MacBook Air Microphone", true), mic(7, "USB Mic", false)]
}

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(String::from).collect()
}

/// Run a command line as a user at a terminal would, typing `typed`: (exit code, stdout).
fn cli_typing(config: &Config, line: &str, typed: &str, tty: bool) -> (i32, String) {
    let (mut input, mut out) = (typed.as_bytes(), Vec::new());
    let mut io = Io { input: &mut input, out: &mut out, tty, inputs: &mics };
    let code = execute(config, &with_command(words(line)), &mut io);
    (code, String::from_utf8(out).unwrap())
}

fn cli(config: &Config, line: &str) -> (i32, String) {
    cli_typing(config, line, "", false)
}

fn temp() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::for_test(dir.path());
    (dir, config)
}

fn parsed(line: &str) -> Result<Command, clap::Error> {
    let (_dir, config) = temp();
    let line = std::iter::once("whisperer".into()).chain(with_command(words(line)));
    let matches = args::command(&config.paths).try_get_matches_from(line)?;
    Cli::from_arg_matches(&matches).map(|c| c.command)
}

#[test]
fn run_is_the_default_command() {
    for line in ["", "--plain", "-m some/model --mode hold"] {
        assert!(matches!(parsed(line), Ok(Command::Run(_))), "{line}");
    }
    let Ok(Command::Run(run)) = parsed("-m a -m b --cleanup --no-cleanup --no-sounds --sounds --keyterm x --keyterm y")
    else {
        panic!("not parsed");
    };
    assert_eq!(run.single.model.as_deref(), Some("b"), "the last one wins");
    assert_eq!(switch(run.single.cleanup, run.single.no_cleanup), Some(false));
    assert_eq!(switch(run.sounds, run.no_sounds), Some(true));
    assert_eq!(switch(run.single.trim_silence, run.single.no_trim_silence), None);
    assert_eq!(run.single.hints.keyterm, ["x", "y"]);
    assert!(matches!(parsed("run --pla"), Ok(Command::Run(r)) if r.plain), "abbreviated like argparse");
}

#[test]
fn usage_errors_exit_2_and_help_and_version_0() {
    let code = |line| parsed(line).map(|_| 0).unwrap_or_else(|e| e.exit_code());
    for line in [
        "nonsense",
        "help",
        "run --mode sideways",
        "run --data-policy none",
        "--audio-format mp3",
        "devices forget",
        "config drop",
        "key show",
        "mcp remove",
        "mcp install vscode",
        "history -n many",
        "transcribe",
        "bench --trim maybe",
        "record --model x",
    ] {
        assert_eq!(code(line), 2, "{line}");
    }
    for line in ["--help", "-V", "--version", "run --help", "meetings --help", "run --cleanup-reasoning anything"] {
        assert_eq!(code(line), 0, "{line}");
    }
    assert_eq!(parsed("--version").unwrap_err().to_string(), format!("whisperer {}\n", crate::VERSION));
}

#[test]
fn help_comes_from_the_config_options() {
    let (_dir, config) = temp();
    let mut cmd = args::command(&config.paths);
    let run = cmd.find_subcommand_mut("run").unwrap();
    let help = |id: &str| run.get_arguments().find(|a| a.get_id() == id).unwrap().get_help().unwrap().to_string();
    assert_eq!(help("model"), "OpenRouter STT model used for dictation (config `model`, env WHISPERER_MODEL)");
    assert!(help("device").ends_with("(config `device`, env WHISPERER_DEVICE); overrides it for this session"));
    for key in ["language", "prompt", "use_keyterms", "cleanup", "cleanup_guide", "trim_silence", "save_dir"] {
        assert!(help(key).ends_with(&format!("(config `{key}`, env {})", env_name(key))), "{key}");
    }
    let bench = cmd.find_subcommand_mut("bench").unwrap().render_help().to_string();
    assert!(bench.contains("model to include, repeatable"), "{bench}");
}

#[test]
fn a_broken_config_file_or_variable_stops_every_command_but_those_that_fix_it() {
    let (dir, config) = temp();
    let bad = Config::for_test_env(dir.path(), &[("WHISPERER_MODE", "sideways")]);
    assert_eq!(cli(&bad, "history"), (1, String::new()));
    fs::create_dir_all(&config.paths.config_dir).unwrap();
    fs::write(config.paths.config_file(), "nope = [\n").unwrap();
    assert_eq!(cli(&config, "history"), (1, String::new()));
    assert_eq!(cli(&config, "config").0, 1);
    assert_eq!(cli(&config, "config path"), (0, format!("{}\n", config.paths.config_file().display())));
    assert_eq!(cli(&config, "--version").0, 0, "the installer and the updater ask for it");
}

#[test]
fn the_mcp_server_needs_no_working_config_and_writes_nothing() {
    let (dir, _) = temp();
    let config = Config::for_test_env(dir.path(), &[("WHISPERER_MODE", "sideways")]);
    fs::create_dir_all(&config.paths.config_dir).unwrap();
    fs::write(config.paths.config_file(), "nope = [\n").unwrap();
    let files = || {
        let mut all = vec![dir.path().to_path_buf()];
        let mut i = 0;
        while i < all.len() {
            if all[i].is_dir() {
                all.extend(fs::read_dir(&all[i]).unwrap().map(|e| e.unwrap().path()));
            }
            i += 1;
        }
        all.sort();
        all
    };
    let before = files();
    let ask = "{\"jsonrpc\": \"2.0\", \"id\": 1, \"method\": \"tools/list\"}\n";
    let (code, out) = cli_typing(&config, "mcp", ask, false);
    assert_eq!(code, 0);
    assert!(out.contains("list_meetings"), "{out}");
    assert_eq!(files(), before);
    assert_eq!(fs::read_to_string(config.paths.config_file()).unwrap(), "nope = [\n");
}

#[test]
fn work_that_must_finish_survives_a_closed_pipe() {
    let ignored = |line| ignores_sigpipe(&with_command(words(line)));
    for line in [
        "",
        "--plain",
        "run",
        "setup",
        "mcp",
        "meetings start --title x",
        "meetings summarize",
        "meetings finalize 2",
        "meetings clean latest",
    ] {
        assert!(ignored(line), "{line}");
    }
    for line in
        ["history", "mcp install", "mcp install claude", "meetings", "meetings list", "meetings show 1", "models"]
    {
        assert!(!ignored(line), "{line}");
    }
}

#[test]
fn config_show_set_and_unset() {
    let (_dir, config) = temp();
    let file = config.paths.config_file().display().to_string();
    assert_eq!(cli(&config, "config path"), (0, format!("{file}\n")));
    let (code, out) = cli(&config, "config");
    assert_eq!(code, 0);
    assert!(out.starts_with(&format!("# {file} (not created yet)\n")), "{out}");
    assert!(out.contains(&format!("language              = {:<40} (default)\n", "unset")), "{out}");
    assert!(out.contains(&format!("sounds                = {:<40} (default)\n", "true")), "{out}");
    assert_eq!(out.lines().count(), options().len() + 1);

    assert_eq!(cli(&config, "config set prompt Ääni ja kuva"), (0, "prompt = \"Ääni ja kuva\"\n".into()));
    assert_eq!(cli(&config, "config set keyterms a,b"), (0, "keyterms = [\"a\", \"b\"]\n".into()));
    assert_eq!(cli(&config, "config set history_size 7"), (0, "history_size = 7\n".into()));
    let (_, out) = cli(&config, "config show");
    assert!(out.contains(&format!("history_size          = {:<40} (config)\n", "7")), "{out}");
    assert_eq!(cli(&config, "config unset history_size"), (0, "history_size unset (now 200)\n".into()));
    assert_eq!(cli(&config, "config unset prompt"), (0, "prompt unset (now unset)\n".into()));
    for line in [
        "config set",
        "config set prompt",
        "config unset",
        "config unset nope",
        "config set history_size -1",
        "config set mode sideways",
    ] {
        assert_eq!(cli(&config, line), (2, String::new()), "{line}");
    }
}

#[test]
fn editors_get_the_file_and_give_the_exit_code() {
    let (dir, config) = temp();
    let with = |editor: &str| Config::for_test_env(dir.path(), &[("EDITOR", editor)]);
    assert_eq!(cli(&with("test -f"), "keyterms edit").0, 0);
    assert_eq!(fs::read_to_string(config.paths.keyterms_file()).unwrap(), TEMPLATE);
    assert_eq!(cli(&with("test -d"), "keyterms edit").0, 1);
    assert_eq!(cli(&with("test -s"), "config edit").0, 0);
    assert_eq!(cli(&with("/nonexistent/editor"), "config edit").0, 1);
}

#[test]
fn keyterms_lists_and_shows_the_path() {
    let (_dir, config) = temp();
    let path = config.paths.keyterms_file();
    let (_, out) = cli(&config, "keyterms");
    assert_eq!(
        out,
        format!(
            "0 key terms (from {} and config `keyterms`):\n  \
             none yet: `whisperer keyterms edit`, or press k in the dashboard\n",
            path.display()
        )
    );
    fs::create_dir_all(&config.paths.config_dir).unwrap();
    fs::write(&path, "# c\nKvasir\n").unwrap();
    assert!(cli(&config, "keyterms list").1.starts_with("1 key term (from "));
    assert!(cli(&config, "keyterms").1.ends_with("):\n  Kvasir\n"));
    assert_eq!(cli(&config, "keyterms path"), (0, format!("{}\n", path.display())));
}

#[test]
fn devices_list_set_select_and_clear() {
    let (_dir, config) = temp();
    let device = || config.str("device").unwrap();
    let (code, out) = cli(&config, "devices");
    assert_eq!(code, 0);
    assert!(out.starts_with(" * 1) MacBook Air Microphone  (system default)\n   2) USB Mic\n\n"), "{out}");
    assert!(out.contains("whisperer default: system default  ("), "{out}");

    assert_eq!(cli(&config, "devices set 2"), (0, "Saved: USB Mic\n".into()));
    assert_eq!(device().as_deref(), Some("USB Mic"));
    assert_eq!(cli(&config, "devices set air"), (0, "Saved: MacBook Air Microphone\n".into()));
    assert_eq!(cli(&config, "devices set Default"), (0, "Saved: default\n".into()));
    assert_eq!(cli(&config, "devices set 0"), (1, String::new()));
    assert_eq!(cli(&config, "devices set 99999999999999999999"), (1, String::new()));
    assert_eq!(cli(&config, "devices set zoom"), (1, String::new()));
    assert_eq!(cli(&config, "devices set"), (2, String::new()));
    assert!(cli_typing(&config, "devices select", "2\n", true).1.ends_with("Saved: USB Mic\n"));
    assert_eq!(cli(&config, "devices clear"), (0, "Saved: default (follow system input)\n".into()));
    assert_eq!(device().as_deref(), Some("default"));
}

fn save(config: &Config, texts: &[&str]) {
    let mut history = History::new(config.paths.history_file(), 200);
    for text in texts {
        let d = Dictation {
            raw: format!("raw {text}"),
            text: text.to_string(),
            model: "m".into(),
            stt_cost: Some(0.001),
            total_s: Some(1.25),
            ..Default::default()
        };
        history.add(&d, Local::now().naive_local()).unwrap();
    }
}

#[test]
fn history_lists_recent_entries() {
    let (_dir, config) = temp();
    assert_eq!(cli(&config, "history"), (0, "No saved transcripts.\n".into()));
    save(&config, &["line 0", "line 1", "line 2"]);
    let (code, out) = cli(&config, "history -n 2");
    assert_eq!(code, 0);
    assert!(!out.contains("line 0") && out.contains("line 1") && out.contains("line 2"), "{out}");
    assert!(out.contains("  $0.00100   1.2s  line 1\n"), "{out}");
    assert!(out.ends_with("\n\n2 shown · keeping the last 200 (config history_size) · today $0.0030\n"), "{out}");
    assert!(cli(&config, "history --raw").1.contains("raw line 2"));
    assert!(cli(&config, "history -n 0").1.contains("3 shown"));
    assert!(cli(&config, "history -n -2").1.contains("1 shown"));
    assert!(cli(&config, "history --stats").1.contains('m'));
    assert_eq!(cli(&config, "history --path").1, format!("{}\n", config.paths.history_file().display()));
}

#[test]
fn history_with_saving_off_still_shows_what_is_there() {
    let (_dir, config) = temp();
    config.set_value("history_size", Some(&Value::Int(0))).unwrap();
    assert_eq!(cli(&config, "history"), (0, "No saved transcripts. Saving is off (history_size = 0).\n".into()));
    save(&config, &["kept"]);
    assert!(cli(&config, "history").1.contains("1 shown · keeping the last 0 "));
}

#[test]
fn history_clear_asks_first_on_a_terminal() {
    let (_dir, config) = temp();
    let file = config.paths.history_file();
    save(&config, &["a"]);
    for answer in ["n\n", "\n", ""] {
        let (code, out) = cli_typing(&config, "history --clear", answer, true);
        assert_eq!(code, 0);
        assert!(out.starts_with("Delete all saved transcripts in ") && out.ends_with("? (y/N) Kept.\n"), "{out}");
        assert!(file.exists());
    }
    assert!(cli_typing(&config, "history --clear", "Y\n", true).1.ends_with("History cleared.\n"));
    assert!(!file.exists());
    save(&config, &["a"]);
    assert_eq!(cli(&config, "history --clear"), (0, "History cleared.\n".into()));
    assert!(!file.exists());
}

#[test]
fn models_marks_the_one_in_use() {
    let (_dir, config) = temp();
    let http = FakeHttp::new(|_| {
        reply(
            200,
            serde_json::json!({"data": [
                {"id": "elevenlabs/scribe-v3", "name": "Scribe v3", "pricing": {"prompt": "0.0000555556", "completion": "0"}},
                {"id": "nvidia/parakeet-tdt-0.6b-v3"},
                {"id": "openai/whisper-large-v3-turbo"},
                {"id": "mistralai/voxtral-small-transcribe-3-1"},
                {"id": "microsoft/mai-transcribe-2.5"},
                {"id": "other/ASR", "name": "Other", "pricing": {"prompt": "0", "completion": "0"}},
            ]}),
        )
    });
    let listed = |all, search| {
        let mut out = Vec::new();
        assert_eq!(models(&config, &*http, Kind::Stt, all, search, false, &mut out).unwrap(), 0);
        String::from_utf8(out).unwrap()
    };
    let short = listed(false, None);
    assert!(short.starts_with("transcription models (live, shortlist; --all for every model):\n"), "{short}");
    let rows = short.lines().skip(1).take_while(|line| !line.is_empty());
    assert_eq!(
        rows.map(|line| line.trim_start_matches([' ', '*']).split_whitespace().next().unwrap()).collect::<Vec<_>>(),
        [
            "microsoft/mai-transcribe-2.5",
            "elevenlabs/scribe-v3",
            "mistralai/voxtral-small-transcribe-3-1",
            "nvidia/parakeet-tdt-0.6b-v3",
        ]
    );
    assert!(short.contains("\n* = in use. Change with: whisperer config set model MODEL\nbench set (default): "));
    let all = listed(true, None);
    assert!(all.starts_with("transcription models (cache):\n") && all.contains("   other/ASR"), "{all}");
    assert!(all.lines().all(|l| l == l.trim_end()));
    config.set_value("model", Some(&Value::Str("other/ASR".into()))).unwrap();
    assert!(listed(false, None).contains(" * other/ASR"));
    let found = listed(false, Some("scribe"));
    assert!(found.contains("scribe-v3") && !found.contains("other/ASR"), "{found}");
}

#[derive(Default)]
struct FakeKeychain(Mutex<Option<String>>);

impl crate::credentials::Keychain for FakeKeychain {
    fn get(&self) -> Option<String> {
        lock(&self.0).clone()
    }
    fn set(&self, key: &str) -> Result<(), String> {
        *lock(&self.0) = Some(key.into());
        Ok(())
    }
    fn delete(&self) -> bool {
        lock(&self.0).take().is_some()
    }
}

const KEY: &str = "sk-or-v1-0123456789abcdef";

#[test]
fn key_set_status_and_delete_never_show_the_key() {
    let keychain = Arc::new(FakeKeychain::default());
    let creds = |env: &[(&str, &str)]| Credentials::new(crate::config::Env::of(env), keychain.clone());
    let good = FakeHttp::new(|_| reply(200, serde_json::json!({"data": {"usage": 1.5}})));
    let bad = FakeHttp::new(|_| error_reply(401, "no such key"));
    let run = |action, creds: &Credentials, http: &FakeHttp, typed: Option<&str>| {
        let mut out = Vec::new();
        let read = || Ok(typed.map(String::from));
        let code = key(action, creds, http, read, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains(KEY), "{out}");
        (code, out)
    };
    let none = creds(&[]);
    assert_eq!(
        run("status", &none, &good, None).1,
        "No API key. Run `whisperer key set`, or export OPENROUTER_API_KEY.\n"
    );
    assert_eq!(run("set", &none, &good, Some("  \n")).0, 1);
    assert_eq!(run("set", &none, &good, None).0, 130);
    assert_eq!(run("set", &none, &bad, Some(KEY)).0, 1);
    assert_eq!(none.keychain_key(), None, "a rejected key is not saved");

    let (code, out) = run("set", &none, &good, Some(&format!(" {KEY}\n")));
    assert_eq!(code, 0);
    assert!(out.ends_with("Saved sk-or-v1-…cdef to the macOS Keychain (valid, $1.50 used).\n"), "{out}");
    assert_eq!(none.keychain_key().as_deref(), Some(KEY));
    let env = creds(&[("OPENROUTER_API_KEY", KEY)]);
    assert!(run("set", &env, &good, Some(KEY)).1.ends_with("takes priority over the Keychain.\n"));
    assert_eq!(
        run("status", &env, &good, None),
        (
            0,
            "Using sk-or-v1-…cdef from the environment variable OPENROUTER_API_KEY.\n\
             (A Keychain key also exists; the environment variable wins.)\n\
             OpenRouter says: valid, $1.50 used\n"
                .into()
        )
    );
    let (code, out) = run("status", &none, &bad, None);
    assert_eq!(code, 1);
    assert!(out.starts_with("Using sk-or-v1-…cdef from the macOS Keychain.\nOpenRouter says: invalid: HTTP 401"));
    assert_eq!(run("delete", &none, &good, None).1, "Removed the key from the Keychain.\n");
    assert_eq!(run("delete", &none, &good, None).1, "No key in the Keychain.\n");
}

#[test]
fn a_piped_key_is_one_line() {
    let mut input = "sk-or-x\nmore\n".as_bytes();
    assert_eq!(read_key(false, &mut input).unwrap().as_deref(), Some("sk-or-x\n"));
}

struct FakeWorld(Result<&'static str, &'static str>, Mutex<Vec<String>>);

impl World for FakeWorld {
    fn transcribe(&self, _: &[u8], req: &SttRequest) -> Result<Transcript, ApiError> {
        lock(&self.1).push(req.audio_format.clone());
        self.0.map(|text| Transcript { text: text.into(), ..Default::default() }).map_err(ApiError::new)
    }
    fn cleanup(&self, _: &str, _: &crate::cleanup::CleanupRequest) -> crate::cleanup::CleanupResult {
        unreachable!("cleanup is off")
    }
    fn insert(&self, _: &str, _: &str) -> Result<(), InsertError> {
        unreachable!("a transcribed file is only printed")
    }
    fn copy(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn resolve_device(&self, _: Option<&str>) -> Option<InputDevice> {
        None
    }
    fn listen(&self, _: &str, _: Callback, _: Option<Callback>) -> Result<Box<dyn Listener>, String> {
        unreachable!()
    }
    fn play(&self, _: Sound) {}
    fn host_app(&self) -> String {
        "test".into()
    }
}

#[test]
fn transcribe_prints_only_the_text() {
    let (dir, config) = temp();
    config.set_value("save_dir", Some(&Value::Str(dir.path().join("clips").display().to_string()))).unwrap();
    let file = dir.path().join("talk.MP3");
    fs::write(&file, b"not really audio").unwrap();
    let run = |answer, file: &Path| {
        let world = Arc::new(FakeWorld(answer, Mutex::default()));
        let settings = transcribe_settings(&config, &Single::default()).unwrap();
        assert!(!settings.sounds, "nobody waits for a sound here");
        let mut out = Vec::new();
        let code = transcribe(
            &config,
            settings,
            world.clone(),
            Arc::new(Recorder::new()),
            &file.display().to_string(),
            &mut out,
        );
        let formats = lock(&world.1).clone();
        (code.ok(), String::from_utf8(out).unwrap(), formats)
    };
    assert_eq!(run(Ok("Hei."), &file), (Some(0), "Hei.\n".into(), vec!["mp3".to_string()]));
    assert_eq!(run(Err("offline"), &file), (Some(1), String::new(), vec!["mp3".to_string()]));
    assert_eq!(run(Ok("x"), &dir.path().join("missing")).0, None);
    assert!(!dir.path().join("clips").exists(), "a transcribed file isn't kept again");
}

#[test]
fn bench_needs_clips_and_hints_for_ab() {
    let (dir, config) = temp();
    assert_eq!(cli(&config, "bench"), (1, String::new()));
    let clip = dir.path().join("a.wav");
    fs::write(&clip, b"RIFF").unwrap();
    assert_eq!(cli(&config, &format!("bench --keyterms-ab {}", clip.display())), (1, String::new()));
}
