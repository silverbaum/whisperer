//! `whisperer run` (and `setup`): the dashboard, or the plain log.

use std::io::{self, IsTerminal};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use chrono::Local;

use super::args::{RunArgs, switch};
use super::{Io, settings, tty};
use crate::config::{Config, Value};
use crate::credentials::Credentials;
use crate::devices::{self, InputDevice};
use crate::engine::{Engine, Event, Mic, Settings, SharedSettings};
use crate::history::History;
use crate::permissions;
use crate::plain::{PlainOptions, PlainUi, log};
use crate::recorder::Recorder;
use crate::util::lock;
use crate::world::{Live, instance_lock};

pub(super) fn run(config: &Config, args: &RunArgs, setup: bool, io: &mut Io) -> Result<i32> {
    // Two hotkey listeners would record and paste everything twice.
    let held = instance_lock(config, "run.lock")
        .with_context(|| format!("could not lock {}", config.paths.cache_dir.join("run.lock").display()))?;
    let Some(_lock) = held else {
        log("whisperer is already running in another window; quit that one first");
        return Ok(1);
    };
    let mut settings = run_settings(config, args)?;
    let has_key = || Credentials::live(config.env.clone()).get().is_some();
    if !args.plain && io.tty && io::stdout().is_terminal() {
        // The device is picked in the dashboard (d).
        if let Some(device) = args.mic.device.clone().filter(|d| !d.is_empty()) {
            settings.device = Some(device);
        }
        // First run (no key, or no config yet) or `whisperer setup`: walk through setup.
        let onboarding = !has_key() || !config.paths.config_file().exists() || setup;
        return Ok(crate::tui::run_dashboard(config, settings, onboarding));
    }
    if !has_key() {
        log("no OpenRouter API key: run `whisperer key set` (or just `whisperer` for guided setup)");
        return Ok(1);
    }
    // One line, and only when something is missing.
    let missing: Vec<_> = permissions::DICTATION.into_iter().filter(|&p| !permissions::granted(p)).collect();
    if !missing.is_empty() {
        let summary = permissions::summary(permissions::host_app(), &missing);
        log(&format!("{summary}: System Settings → Privacy & Security"));
    }
    settings.device = pick_device(config, args.mic.device.as_deref(), args.mic.choose_device, io)?;
    plain(config, settings)
}

fn run_settings(config: &Config, args: &RunArgs) -> Result<Settings> {
    let mut s = settings(config, &args.single)?;
    if let Some(v) = &args.hotkey {
        s.hotkey.clone_from(v);
    }
    if let Some(v) = &args.mode {
        s.mode.clone_from(v);
    }
    if let Some(v) = &args.insert {
        s.insert.clone_from(v);
    }
    s.trailing_space = switch(args.trailing_space, args.no_trailing_space).unwrap_or(s.trailing_space);
    s.sounds = switch(args.sounds, args.no_sounds).unwrap_or(s.sounds);
    s.save_dir = args.save_dir.clone().or(s.save_dir);
    Ok(s)
}

/// Work out which input device spec to use for this session.
///
/// Precedence: --device, WHISPERER_DEVICE, then config. With --choose-device, or on first launch
/// from a terminal, ask interactively.
fn pick_device(config: &Config, flag: Option<&str>, choose: bool, io: &mut Io) -> Result<Option<String>> {
    let saved = config.resolve("device")?;
    let flag = flag.filter(|d| !d.is_empty()).map(String::from);
    // Ask once, before anything has been saved; an unset device after that means "system default".
    let first_launch = saved.source == "default"
        && !config.paths.config_file().exists()
        && flag.is_none()
        && io.tty
        && (io.inputs)().len() > 1;
    let spec = flag.or(config.str("device")?);
    if !choose && !first_launch {
        return Ok(spec);
    }
    if first_launch {
        writeln!(io.out, "Which microphone should whisperer use? (change later with `whisperer devices select`)")?;
    }
    let choice = io.choose(spec.as_deref())?;
    let save = |d: &str| config.set_value("device", Some(&Value::Str(d.into())));
    if first_launch {
        let choice = choice.unwrap_or_else(|| "default".into());
        save(&choice)?;
        writeln!(io.out, "Saved: {choice}\n")?;
        return Ok(Some(choice));
    }
    if let Some(choice) = &choice
        && io.ask("Save as default? (y/N) ")?.is_some_and(|a| a.to_lowercase() == "y")
    {
        save(choice)?;
    }
    Ok(choice.or(spec))
}

/// Spec -> device, logging a fallback if the device is missing.
pub(super) fn find_device(spec: Option<&str>, listed: &[InputDevice]) -> Option<InputDevice> {
    let spec = spec.filter(|s| !devices::is_default_spec(s))?;
    let device = devices::find(spec, listed).cloned();
    if device.is_none() {
        log(&format!("input '{spec}' not found, using system default"));
    }
    device
}

pub(super) fn device_label(spec: Option<&str>, listed: &[InputDevice]) -> String {
    match spec.filter(|s| !devices::is_default_spec(s)).and_then(|s| devices::find(s, listed)) {
        Some(d) => d.name.clone(),
        None => {
            let default = listed.iter().find(|d| d.is_default).map_or("none", |d| &d.name);
            format!("system default ({default})")
        }
    }
}

/// The lines logged once the hotkey is listening.
fn ready(s: &Settings) -> String {
    let how = if s.mode == "hold" { "hold" } else { "press to start, press again to stop" };
    let cleanup =
        if s.cleanup { format!(", cleanup {} ({})", s.cleanup_model, s.cleanup_reasoning) } else { String::new() };
    format!(
        "ready — hotkey {} ({how})\nModel: {}{cleanup}.\n\
         Press c to toggle cleanup, s to discard a recording or transcription, Ctrl+C to quit.",
        s.hotkey, s.model
    )
}

/// What a key pressed in the terminal does.
fn on_key(key: u8, settings: &SharedSettings, cancel: impl FnOnce() -> bool) {
    match key.to_ascii_lowercase() {
        b's' | b'\x1b' => {
            if !cancel() {
                log("nothing to discard");
            }
        }
        b'c' => {
            let mut s = lock(settings);
            s.cleanup = !s.cleanup; // applies from the next dictation
            let state = if s.cleanup { format!("on ({})", s.cleanup_model) } else { "off".into() };
            drop(s);
            log(&format!("cleanup {state} for this session"));
        }
        _ => {}
    }
}

fn plain(config: &Config, settings: Settings) -> Result<i32> {
    let live = Live::new(config);
    let mic = Arc::new(Recorder::new());
    let level = mic.clone();
    let ui = Arc::new(PlainUi::new(
        Arc::new(move || level.level()),
        PlainOptions { show_session_cost: true, echo_text: true },
    ));
    let history = Mutex::new(History::new(config.paths.history_file(), settings.history_size));
    let listed = devices::list_inputs();
    let label = device_label(settings.device.as_deref(), &listed);
    let banner = ready(&settings);
    let settings = Arc::new(Mutex::new(settings));
    let events = ui.clone();
    let on_event = move |event: Event| {
        events.handle(&event);
        if let Event::Dictation(d) = &event
            && let Err(e) = lock(&history).add(d, Local::now().naive_local())
        {
            log(&format!("could not save the dictation to history: {e}"));
        }
    };
    let engine = Arc::new(Engine::new(settings.clone(), live.clone(), mic, config.paths.failed_dir(), on_event));

    // Before the terminal changes, so that no signal can leave it that way.
    let signals = tty::Signals::catch().context("could not watch for Ctrl+C")?;
    engine.start().map_err(|e| anyhow!(e))?;
    let stdin = io::stdin();
    let terminal = if stdin.is_terminal() {
        let mode = tty::Mode::single_keys(stdin.as_raw_fd()).context("could not set up the terminal")?;
        let keys = engine.clone();
        let watcher = tty::watch_keys(stdin.as_raw_fd(), move |key| on_key(key, &settings, || keys.cancel()))
            .context("could not watch the keyboard")?;
        Some((watcher, mode)) // dropped in this order: no key is read once the terminal is as before
    } else {
        None
    };
    log(&format!("input: {label}"));
    log(&banner);
    // A listener without permission is dead from the start, and a closed terminal won't take keys.
    while engine.listener_alive()
        && terminal.as_ref().is_none_or(|(w, _)| w.alive())
        && !signals.wait(Duration::from_millis(200))
    {}
    drop(terminal);
    engine.shutdown();
    ui.close();
    live.typer.finish();
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args::Single;

    fn mics() -> Vec<InputDevice> {
        let mic = |id, name: &str, is_default| InputDevice {
            id,
            name: name.into(),
            channels: 1,
            is_default,
            uid: format!("uid-{id}"),
        };
        vec![mic(3, "MacBook Air Microphone", true), mic(7, "USB Mic", false)]
    }

    fn pick(config: &Config, flag: Option<&str>, choose: bool, tty: bool, typed: &str) -> (Option<String>, String) {
        let mut out = Vec::new();
        let mut input = typed.as_bytes();
        let mut io = Io { input: &mut input, out: &mut out, tty, inputs: &mics };
        let spec = pick_device(config, flag, choose, &mut io).unwrap();
        (spec, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_first_launch_asks_once_and_saves_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        // Not from a terminal, or with --device: no question.
        assert_eq!(pick(&config, None, false, false, "").0, None);
        assert_eq!(pick(&config, Some("usb"), false, true, "").0.as_deref(), Some("usb"));
        assert!(!config.paths.config_file().exists());

        let (spec, out) = pick(&config, None, false, true, "2\n");
        assert_eq!(spec.as_deref(), Some("USB Mic"));
        assert!(out.starts_with("Which microphone should whisperer use?"), "{out}");
        assert!(out.ends_with("Saved: USB Mic\n\n"), "{out}");
        assert_eq!(pick(&config, None, false, true, ""), (Some("USB Mic".into()), String::new()));
    }

    #[test]
    fn choose_device_saves_only_on_yes() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        config.ensure_config_file().unwrap(); // not the first launch
        assert_eq!(pick(&config, None, true, true, "2\nn\n").0.as_deref(), Some("USB Mic"));
        assert_eq!(config.str("device").unwrap(), None);
        assert_eq!(pick(&config, Some("air"), true, true, "\n").0.as_deref(), Some("air"), "Enter keeps current");
        assert_eq!(pick(&config, None, true, true, "2\n Y \n").0.as_deref(), Some("USB Mic"));
        assert_eq!(config.str("device").unwrap().as_deref(), Some("USB Mic"));
    }

    #[test]
    fn device_names_and_fallbacks() {
        let listed = mics();
        assert_eq!(device_label(Some("usb"), &listed), "USB Mic");
        for spec in [None, Some("default"), Some("gone")] {
            assert_eq!(device_label(spec, &listed), "system default (MacBook Air Microphone)");
        }
        assert_eq!(device_label(None, &[]), "system default (none)");
        assert_eq!(find_device(Some("usb"), &listed).map(|d| d.id), Some(7));
        assert_eq!(find_device(Some("gone"), &listed), None);
    }

    #[test]
    fn flags_override_the_environment_which_overrides_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test_env(dir.path(), &[("WHISPERER_MODE", "hold"), ("WHISPERER_SOUNDS", "off")]);
        config.set_value("mode", Some(&Value::Str("toggle".into()))).unwrap();
        config.set_value("language", Some(&Value::Str("fi".into()))).unwrap();
        config.set_value("save_dir", Some(&Value::Str("/clips".into()))).unwrap();
        let s = run_settings(&config, &RunArgs::default()).unwrap();
        assert_eq!((s.mode.as_str(), s.sounds, s.language.as_deref()), ("hold", false, Some("fi")));
        assert_eq!(s.save_dir.as_deref(), Some("/clips".as_ref()));

        let mut single = Single { model: Some("m".into()), cleanup: true, ..Default::default() };
        single.hints.language = Some("en".into());
        single.hints.keyterm = vec!["Kvasir".into()];
        single.hints.no_use_keyterms = true;
        let args = RunArgs { single, mode: Some("toggle".into()), sounds: true, ..Default::default() };
        let s = run_settings(&config, &args).unwrap();
        assert_eq!((s.mode.as_str(), s.sounds, s.language.as_deref()), ("toggle", true, Some("en")));
        assert_eq!((s.model.as_str(), s.cleanup, s.use_keyterms), ("m", true, false));
        assert_eq!(s.keyterms, ["Kvasir"]);
    }

    #[test]
    fn keys_cancel_and_toggle_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Arc::new(Mutex::new(Settings::load(&Config::for_test(dir.path())).unwrap()));
        let cancelled = std::cell::Cell::new(0);
        for key in [b's', b'S', 0x1b, b'x', b'c'] {
            on_key(key, &settings, || {
                cancelled.set(cancelled.get() + 1);
                true
            });
        }
        assert_eq!(cancelled.get(), 3);
        assert!(lock(&settings).cleanup);
        on_key(b'C', &settings, || false);
        assert!(!lock(&settings).cleanup);
    }

    #[test]
    fn a_second_instance_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let _held = instance_lock(&config, "run.lock").unwrap().unwrap();
        let (mut input, mut out) = ("".as_bytes(), Vec::new());
        let mut io = Io { input: &mut input, out: &mut out, tty: false, inputs: &mics };
        assert_eq!(run(&config, &RunArgs::default(), false, &mut io).unwrap(), 1);
    }

    #[test]
    fn the_ready_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Settings::load(&Config::for_test(dir.path())).unwrap();
        assert_eq!(
            ready(&s),
            "ready — hotkey <ctrl>+<alt>+<space> (press to start, press again to stop)\n\
             Model: microsoft/mai-transcribe-2.5.\n\
             Press c to toggle cleanup, s to discard a recording or transcription, Ctrl+C to quit."
        );
        (s.mode, s.cleanup, s.cleanup_model) = ("hold".into(), true, "chat".into());
        assert!(ready(&s).contains("(hold)\nModel: microsoft/mai-transcribe-2.5, cleanup chat (auto).\n"));
    }
}
