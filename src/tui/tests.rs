//! The dashboard as a user meets it: keys and clicks in, the screen and the files out. The other
//! screens have tests of their own beside them.

use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

use super::testing::{Rig, Setup, dashboard, input_device, model};
use super::ui::{Input, Severity, Toast};
use super::{Message, Outcome, Pick, Recleaned};
use crate::catalog::Source;
use crate::cleanup::CleanupResult;
use crate::config::Config;
use crate::engine::tests::{FakeMic, FakeWorld, usage};
use crate::engine::{self, Dictation, Event, Phase, Settings};
use crate::history::History;
use crate::meeting::session::{MessageLevel, SessionEvent, State};
use crate::openrouter::{ApiError, Transcript};
use crate::permissions::Permission;
use crate::util::lock;

fn dictation(raw: &str, text: &str) -> Dictation {
    Dictation {
        raw: raw.into(),
        text: text.into(),
        seconds: 1.0,
        model: "stt/model".into(),
        cleanup_model: Some("chat/model".into()),
        stt_cost: Some(0.001),
        cleanup_cost: Some(0.0002),
        inserted: true,
        ..Dictation::default()
    }
}

fn dictated(text: &str) -> Event {
    Event::Dictation(Box::new(dictation(&format!("um {text}"), text)))
}

fn phase(phase: Phase, model: &str, queued: usize) -> Event {
    Event::PhaseChanged { phase, model: Some(model.into()), queued }
}

fn idle() -> Event {
    Event::PhaseChanged { phase: Phase::Idle, model: None, queued: 0 }
}

fn notice(message: &str, retryable: bool) -> Event {
    Event::Notice { message: message.into(), level: engine::Severity::Error, retryable }
}

/// The texts in the history file, oldest first.
fn saved_texts(r: &Rig) -> Vec<String> {
    History::new(r.config.paths.history_file(), 1000).load().into_iter().map(|e| e.text).collect()
}

fn copied(r: &Rig) -> Vec<String> {
    lock(&r.world.copied).clone()
}

/// A dashboard that starts with these dictations in its history.
fn with_history(texts: &[&str]) -> Rig {
    Setup::default().start(|config, _| {
        let mut history = History::new(config.paths.history_file(), 200);
        for text in texts {
            history.add(&dictation(&format!("um {text}"), text), chrono::Local::now().naive_local()).unwrap();
        }
    })
}

fn meeting_started() -> Rig {
    let mut r = dashboard();
    r.press(&["M"]);
    r.meeting(State::Recording, SessionEvent::Started);
    r
}

// ---------------------------------------------------------------- the panel and its keys

#[test]
fn it_opens_with_the_settings_and_how_to_dictate() {
    let mut r = Setup::default().start(|_, s| s.hotkey = "<cmd>+<shift>+e".into());
    for text in [
        "Model    stt/model",
        "Cleanup  off",
        "Mic      system default (MacBook Microphone)",
        "Terms    none",
        "Hotkey   cmd+shift+e (press to start, again to stop)",
        "Press cmd+shift+e in any app to dictate",
        "History · 0 shown · keeping the last 200",
        "last n/a · session $0.0000 (0 dictations) · today $0.0000",
        "q Quit",
    ] {
        r.sees(text);
    }
    assert_eq!(lock(&r.world.hotkey).as_ref().unwrap().0, "<cmd>+<shift>+e", "listening");
    r.sees_not("⚠");
}

#[test]
fn c_switches_cleanup_and_saves_it() {
    let mut r = dashboard();
    r.press(&["c"]);
    assert_eq!(r.saved("cleanup").as_deref(), Some("true"));
    r.sees("on · chat/model (thinking auto: off)");
    r.sees("Cleanup on");
    r.press(&["c"]);
    assert_eq!(r.saved("cleanup").as_deref(), Some("false"));
    assert!(!r.settings().cleanup);
}

#[test]
fn the_cleanup_row_shows_the_thinking_and_routing_really_used() {
    for (model, reasoning, routing, shown) in [
        ("openai/gpt-6-luna", "auto", "auto", "(thinking auto: low)"),
        ("meta/muse-ember-1.1", "auto", "auto", "(thinking auto: minimal)"),
        ("deepseek/deepseek-v4.1-flash-1214", "auto", "latency", "(thinking auto: off, latency provider)"),
        ("openai/gpt-6-luna", "high", "auto", "(thinking high)"),
    ] {
        let mut r = Setup::default().start(|_, s| {
            s.cleanup = true;
            (s.cleanup_model, s.cleanup_reasoning, s.cleanup_routing) =
                (model.into(), reasoning.into(), routing.into());
        });
        r.sees(&format!("on · {model} {shown}"));
    }
}

#[test]
fn a_setting_that_cannot_be_saved_still_applies_and_is_reported() {
    let mut r = dashboard();
    // The config folder is a file.
    std::fs::create_dir_all(r.config.paths.config_dir.parent().unwrap()).unwrap();
    let _ = std::fs::remove_dir_all(&r.config.paths.config_dir);
    std::fs::write(&r.config.paths.config_dir, "").unwrap();
    r.press(&["c"]);
    assert!(r.settings().cleanup);
    r.sees("Cleanup on");
    r.sees("not saved");
}

#[test]
fn a_hotkey_that_does_not_work_keeps_the_dashboard_running() {
    let mut r = Setup::default().start(|_, s| s.hotkey = "bad".into());
    r.sees("hotkey listener failed: invalid hotkey 'bad'");
    r.press(&["c"]);
    assert!(r.settings().cleanup);
}

#[test]
fn chosen_models_and_microphones_are_applied_and_saved() {
    let mut r = dashboard();
    r.app.outcome(Outcome::Model(Pick::Transcription, Some("acme/new".into())));
    assert_eq!((r.settings().model.as_str(), r.saved("model").as_deref()), ("acme/new", Some("\"acme/new\"")));
    r.app.outcome(Outcome::Model(Pick::Cleanup, Some("chat/new".into())));
    assert_eq!(r.saved("cleanup_model").as_deref(), Some("\"chat/new\""));
    r.sees("Cleanup model: chat/new (cleanup is off");
    r.app.outcome(Outcome::Mic(Some("AirPods".into())));
    r.sees("Mic      AirPods");
    assert_eq!(r.saved("device").as_deref(), Some("\"AirPods\""));
    r.app.outcome(Outcome::Mic(None));
    r.sees("Mic      system default (MacBook Microphone)");
    assert_eq!(r.saved("device").as_deref(), Some("\"default\""));
}

#[test]
fn the_microphone_cannot_be_changed_while_recording() {
    let mut r = dashboard();
    lock(&r.world.hotkey).as_ref().unwrap().1();
    r.wait_for("recording");
    r.press(&["d"]);
    r.sees("Stop recording before changing the microphone");
}

#[test]
fn the_microphone_row_follows_the_devices_once_per_burst() {
    let mut r = Setup::default().start(|_, s| s.device = Some("AirPods".into()));
    r.sees("Mic      AirPods");
    *lock(&r.system.inputs) = vec![input_device("USB Mic", true)];
    for _ in 0..3 {
        lock(&r.system.on_devices).as_ref().unwrap()(); // as CoreAudio does, from its own thread
    }
    r.wait_for("'AirPods' not connected, using system default (USB Mic)");
    assert!(r.app.next_wake().is_none(), "nothing left to do");
}

#[test]
fn applying_settings_restarts_the_hotkey_and_saves_only_what_changed() {
    let mut r = dashboard();
    let mut apply = |change: fn(&mut Settings)| {
        let mut s = r.settings();
        change(&mut s);
        r.app.outcome(Outcome::Settings(Box::new(s)));
        (r.settings(), r.config.load().unwrap())
    };
    let (s, saved) = apply(|s| {
        s.language = Some("fi".into());
        s.hotkey = "<f13>".into();
    });
    assert_eq!((s.language.as_deref(), s.hotkey.as_str()), (Some("fi"), "<f13>"));
    let mut keys: Vec<_> = saved.keys().map(|k| k.to_string()).collect();
    keys.sort();
    assert_eq!(keys, ["hotkey", "language"]);
    // A hotkey that doesn't work is taken back; the rest still applies.
    let (s, saved) = apply(|s| {
        s.language = None;
        s.hotkey = "bad".into();
    });
    assert_eq!((s.language, s.hotkey.as_str()), (None, "<f13>"));
    assert_eq!(saved.get("hotkey").unwrap().to_string(), "\"<f13>\"");
    assert!(!saved.contains_key("language"));
    r.sees("Hotkey not changed: invalid hotkey 'bad'");
    r.sees("Settings saved");
    assert_eq!(lock(&r.world.hotkey).as_ref().unwrap().0, "<f13>");
}

// ---------------------------------------------------------------- dictating

#[test]
fn engine_events_drive_the_status_the_history_and_the_costs() {
    let mut r = dashboard();
    lock(&r.world.hotkey).as_ref().unwrap().1();
    r.wait_for("▆"); // the meter moves
    r.engine(phase(Phase::Transcribing, "stt/model", 0));
    r.sees("recording"); // an earlier dictation's work doesn't hide the meter
    r.press(&["esc"]);
    r.wait_for("in any app to dictate");
    r.engine(Event::RecordingStopped { seconds: 1.0, accepted: true });
    r.engine(phase(Phase::Transcribing, "stt/model", 2));
    r.sees("transcribing with stt/model (2 queued)…");
    r.engine(phase(Phase::Cleaning, "chat/model", 0));
    r.sees("cleaning up with chat/model…");
    r.engine(dictated("Hi."));
    r.engine(idle());
    r.sees("in any app to dictate");
    r.sees("Hi.  ✦");
    r.sees("last $0.00120 · session $0.0012 (1 dictation) · today $0.0012");
    let costless = Dictation { stt_cost: None, cleanup_cost: None, inserted: false, ..dictation("a", "a") };
    r.engine(Event::Dictation(Box::new(Dictation { total_s: Some(1.44), ..costless })));
    r.sees("last n/a in 1.4s · session $0.0012 (2 dictations) · today $0.0012");
    r.sees("(not inserted)");
}

#[test]
fn a_dictation_runs_from_the_hotkey_to_the_history() {
    let mut r = Setup::default().start(|_, s| s.cleanup = true);
    let press = |r: &Rig| lock(&r.world.hotkey).as_ref().unwrap().1();
    press(&r);
    r.wait_for("recording");
    press(&r);
    r.wait_for("Hello world.  ✦");
    r.wait_for("in any app to dictate");
    assert_eq!(lock(&r.world.inserted)[0].0, "Hello world.");
    assert_eq!(saved_texts(&r), ["Hello world."]);
    r.app.shutdown();
}

#[test]
fn notices_are_shown_and_say_how_to_retry_when_that_helps() {
    let mut r = dashboard();
    r.engine(Event::RecordingStopped { seconds: 0.1, accepted: false });
    r.sees("Too short (0.1s), ignored");
    r.sees("in any app to dictate");
    r.engine(notice("transcription failed: 503", true));
    r.engine(notice("plain error", false));
    let screen = r.screen().split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(screen.contains("transcription failed: 503 (press shift+r to retry)"), "{screen}");
    assert!(!screen.contains("plain error (press"), "{screen}");
    r.press(&["R"]);
    r.wait_for("No failed recording to retry");
}

#[test]
fn shift_r_retries_a_saved_failed_clip_and_reports_a_deleted_one() {
    // 1. A failed clip is saved; Shift+R retries it, copies to clipboard, and updates history.
    let world = FakeWorld {
        transcribe: Box::new(|attempt, _, _| {
            if attempt == 1 {
                Err(ApiError::http(503, "service unavailable"))
            } else {
                Ok(Transcript { text: "Recovered clip.".into(), usage: usage(0.001), ..Transcript::default() })
            }
        }),
        ..FakeWorld::default()
    };
    let mut r = Setup { world, ..Setup::default() }.start(|_, _| {});
    let press = |r: &Rig| lock(&r.world.hotkey).as_ref().unwrap().1();
    press(&r);
    r.wait_for("recording");
    press(&r);
    r.wait_for("(press shift+r");
    assert!(
        std::fs::read_dir(r.config.paths.failed_dir())
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.path().extension().is_some_and(|x| x == "wav")),
        "failed clip should be saved"
    );

    r.press(&["R"]);
    r.wait_for("Recovered clip.");
    r.wait_for("Retried clip copied to the clipboard");
    assert_eq!(copied(&r), ["Recovered clip."]);
    assert!(lock(&r.world.inserted).is_empty(), "retry must copy, not insert into the terminal");
    assert_eq!(saved_texts(&r), ["Recovered clip."]);
    r.app.shutdown();

    // 2. If the saved clip was deleted before Shift+R, report the read error cleanly.
    let world = FakeWorld {
        transcribe: Box::new(|_, _, _| Err(ApiError::http(503, "service unavailable"))),
        ..FakeWorld::default()
    };
    let mut r = Setup { world, ..Setup::default() }.start(|_, _| {});
    let press = |r: &Rig| lock(&r.world.hotkey).as_ref().unwrap().1();
    press(&r);
    r.wait_for("recording");
    press(&r);
    r.wait_for("(press shift+r");
    for entry in std::fs::read_dir(r.config.paths.failed_dir()).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }

    r.press(&["R"]);
    r.wait_for("could not read saved clip");
    r.wait(|r| !r.app.retrying());
    r.sees_not("No failed recording to retry");
    // A subsequent Shift+R sees that the missing failed clip was cleared.
    r.press(&["R"]);
    r.wait_for("No failed recording to retry");
    r.app.shutdown();
}

#[test]
fn a_notification_goes_away_when_clicked_or_in_time() {
    let mut r = dashboard();
    r.engine(notice("click me", false));
    r.click("click me");
    r.sees_not("click me");
    r.engine(notice("first notice", false));
    r.engine(notice("second notice", false));
    r.sees("ctrl+g Dismiss");
    r.press(&["ctrl+g"]);
    r.sees_not("second notice");
    r.sees("first notice");
    r.press(&["ctrl+g"]);
    r.sees_not("first notice");
    r.app.send(Message::Notify(Toast::new(Severity::Info, "short-lived", 0.02)));
    r.press(&["tab"]);
    r.sees("short-lived");
    r.wait(|r| !r.screen().contains("short-lived"));
}

#[test]
fn modal_notifications_stay_in_the_bottom_strip_without_covering_or_shifting_buttons() {
    let mut r = dashboard();
    r.size = (80, 24);
    r.press(&["s", "backtab"]);
    let save_row_before = r.lines().iter().position(|l| l.contains("Save")).unwrap();

    // Arriving notifications render in the strip above the footer and leave Save unmoved and clickable.
    r.engine(notice("background failure one", false));
    r.engine(notice("background failure two", false));
    let lines = r.lines();
    assert_eq!(lines.iter().position(|l| l.contains("Save")), Some(save_row_before));
    assert!(lines[22].contains("▌ background failure two"), "{:?}", lines[22]);
    assert!(lines[22].contains("(+1) ctrl+g dismiss"), "{:?}", lines[22]);
    assert!(lines[23].contains("ctrl+s Save"), "{:?}", lines[23]);

    // Ctrl+G dismisses the newest toast without closing the modal or typing into fields.
    r.press(&["ctrl+g"]);
    r.sees("Changes are saved to config.toml.");
    r.sees_not("background failure two");
    r.sees("▌ background failure one");
    r.sees("ctrl+g dismiss");

    // Clicking the strip dismisses the remaining toast; clicking Save still works even while a toast is up.
    r.click("background failure one");
    r.sees_not("background failure one");
    r.engine(notice("another background notice", false));
    r.sees("▌ another background notice");
    r.click("Save");
    r.sees_not("Changes are saved to config.toml.");
}

#[test]
fn a_long_notification_can_be_read_over_a_modal_at_80x24() {
    let words: Vec<String> = (0..30).map(|i| format!("word{i:02}")).collect(); // 209 characters
    let long = words.join(" ");
    // The settings scroll to their buttons; the speakers' buttons are always there.
    for (keys, box_text, button) in [
        (&["s", "backtab"][..], "Changes are saved to config.toml.", "Save"),
        (&["h", "enter", "s"], "Who is who?", "Save"),
        (&["h", "x"], "Delete this meeting?", "y Delete"),
    ] {
        let mut r = Setup::default().start(|c, _| {
            super::meetings::tests::meeting(c, "Budget", 0, None);
        });
        r.size = (80, 24);
        r.press(keys);
        r.sees(box_text);
        let before = r.lines();
        r.engine(notice(&long, false));
        let lines = r.lines();
        let strip: Vec<&String> = lines.iter().filter(|l| l.starts_with("▌ ")).collect();
        assert!((2..=4).contains(&strip.len()), "{lines:#?}");
        for word in &words {
            assert!(strip.iter().any(|l| l.contains(word)), "{word}: {lines:#?}");
        }
        assert_eq!(lines[23], before[23], "the footer stays");
        // The whole box, with its buttons, is above the strip.
        let bottom = lines.iter().rposition(|l| l.contains('╯') && !l.starts_with('▌')).unwrap();
        let at = lines.iter().position(|l| l.contains(button)).unwrap();
        assert!(at < bottom && bottom < 23 - strip.len(), "{lines:#?}");

        // A click anywhere on it dismisses it, and everything is back where it was.
        r.click("word29");
        assert_eq!(r.lines(), before);
        r.engine(notice(&long, false));
        r.press(&["ctrl+g"]);
        assert_eq!(r.lines(), before);
        r.engine(notice(&long, false));
        r.click(button);
        r.wait(|r| !r.screen().contains(box_text));
    }
}

// ---------------------------------------------------------------- history

#[test]
fn saved_dictations_are_there_at_the_start() {
    let mut r = with_history(&["from yesterday", "earlier today"]);
    r.sees("History · 2 shown · keeping the last 200");
    let lines = r.lines();
    let row = |text| lines.iter().position(|l| l.contains(text)).unwrap();
    assert_eq!(row("from yesterday") + 1, row("earlier today"), "oldest first");
}

#[test]
fn the_history_is_trimmed_to_its_size() {
    let mut r = Setup::default().start(|_, s| s.history_size = 2);
    for text in ["one", "two", "three"] {
        r.engine(dictated(text));
    }
    assert_eq!(saved_texts(&r), ["two", "three"]);
    r.sees("History · 2 shown");
    assert!(!r.lines().iter().any(|l| l.contains(" one ")));
}

#[test]
fn with_saving_off_dictations_are_shown_but_not_saved() {
    let mut r = Setup::default().start(|_, s| s.history_size = 0);
    r.engine(dictated("secret"));
    r.sees("secret");
    r.sees("not saved (history_size = 0)");
    r.sees_not("today $");
    assert!(!r.config.paths.history_file().exists());
}

#[test]
fn a_smaller_history_size_forgets_at_once() {
    let mut r = with_history(&["aaa", "bbb", "ccc", "ddd"]);
    for (size, left) in [(2, vec!["ccc", "ddd"]), (0, vec![])] {
        let s = Settings { history_size: size, ..r.settings() };
        r.app.outcome(Outcome::Settings(Box::new(s)));
        assert_eq!(saved_texts(&r), left);
        assert_eq!(r.saved("history_size"), Some(size.to_string()));
        r.sees(&format!("History · {} shown", left.len()));
        r.sees_not("aaa");
    }
    assert!(!r.config.paths.history_file().exists());
}

#[test]
fn unreadable_history_keeps_the_row_and_reports_the_delete_failure() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let mut r = with_history(&["Keep this entry"]);
    let path = r.config.paths.history_file();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    r.press(&["x"]);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    r.sees("could not delete it from the history");
    r.sees_not("Deleted from history");
    r.sees("Keep this entry");
    assert_eq!(saved_texts(&r), ["Keep this entry"]);
    r.press(&["x"]);
    assert!(!path.exists());
}

#[test]
fn the_selected_dictation_is_copied_or_deleted() {
    let mut r = with_history(&["First.", "Second.", "Third."]);
    r.press(&["y", "r", "up", "enter"]);
    assert_eq!(copied(&r), ["Third.", "um Third.", "Second."]);
    r.sees("Copied");
    r.press(&["x"]);
    assert_eq!(saved_texts(&r), ["First.", "Third."]);
    r.sees_not("Second.");
    r.press(&["y"]); // the one that took its place
    assert_eq!(copied(&r).last().unwrap(), "Third.");
    r.click("First.");
    assert_eq!(copied(&r)[4..], ["First."], "a click copies too");
    r.press(&["x", "x", "x", "y", "r", "v"]); // more than there are
    assert_eq!(copied(&r).len(), 5);
    assert!(saved_texts(&r).is_empty());
}

#[test]
fn long_texts_take_one_line_and_leave_the_cost_visible() {
    let long = "Okay so the plan for the release is that we first freeze the branch, then run the full \
                regression suite overnight, and if it passes we tag it.\nSecond paragraph, äänetön 漢字.";
    for width in [60, 100, 160] {
        let mut r = dashboard();
        r.size = (width, 30);
        r.engine(dictated(&long.repeat(2)));
        let line = r.lines().into_iter().find(|l| l.contains("Okay so")).unwrap();
        assert!(line.contains("…  ✦") && line.contains("$0.00120"), "{line}");
        r.sees_not("\nSecond");
    }
}

#[test]
fn the_filter_narrows_the_list_while_typing() {
    let mut r = with_history(&["Apple pie.", "Banana bread.", "Äppelpaj."]);
    r.press(&["/"]);
    r.type_text("ÄPP");
    r.sees("1/3 matching");
    r.sees_not("Banana");
    r.press(&["ctrl+u"]);
    r.type_text("um a"); // the raw text counts too
    r.sees("1/3 matching");
    r.press(&["enter", "y"]);
    assert_eq!(copied(&r), ["Apple pie."]);
    r.press(&["esc"]);
    r.sees("3 shown");
    r.sees_not("matching");
    r.press(&["y"]);
    assert_eq!(copied(&r).len(), 2);
    assert_eq!(copied(&r)[1], "Apple pie.", "still selected");
}

#[test]
fn a_new_dictation_the_filter_hides_does_not_move_the_selection() {
    let mut r = with_history(&["Apple pie.", "Apple tart.", "Banana bread."]);
    r.press(&["/"]);
    r.type_text("apple");
    r.press(&["enter", "up"]);
    r.engine(Event::Dictation(Box::new(dictation("Cherry cake.", "Cherry cake."))));
    r.sees("2/4 matching");
    r.press(&["y"]);
    r.engine(Event::Dictation(Box::new(dictation("Apple juice.", "Apple juice."))));
    r.press(&["y"]);
    assert_eq!(copied(&r), ["Apple pie.", "Apple juice."]);
}

#[test]
fn key_terms_are_reloaded_although_the_config_is_broken() {
    let mut r = dashboard();
    std::fs::create_dir_all(&r.config.paths.config_dir).unwrap();
    std::fs::write(r.config.paths.config_file(), "model = \n").unwrap();
    std::fs::write(r.config.paths.keyterms_file(), "Zulu\nYankee\n").unwrap();
    r.press(&["k"]);
    r.type_text("Xray");
    r.press(&["enter", "ctrl+s"]);
    r.sees("3 key terms in use");
    assert_eq!(r.settings().keyterms, ["Xray", "Zulu", "Yankee"]);
}

#[test]
fn esc_discards_what_is_going_on_before_it_closes_the_filter() {
    let mut r = with_history(&["Apple pie."]);
    r.engine(phase(Phase::Transcribing, "stt/model", 0));
    r.press(&["/"]);
    r.type_text("nothing");
    r.press(&["esc"]);
    r.sees("0/1 matching");
    r.engine(idle());
    r.press(&["esc"]);
    r.sees("1 shown");
}

#[test]
fn esc_discards_a_recording() {
    let mut r = dashboard();
    lock(&r.world.hotkey).as_ref().unwrap().1();
    r.wait_for("recording");
    r.press(&["esc"]);
    r.wait_for("in any app to dictate");
    r.wait(|r| r.mic.stops.load(SeqCst) == 1);
    assert!(lock(&r.world.requests).is_empty());
}

// ---------------------------------------------------------------- full text

#[test]
fn v_shows_the_whole_text_and_copies_it() {
    let long = "The plan. ".repeat(60) + "\nSecond paragraph.";
    let mut r = with_history(&[&long]);
    r.sees_not("Second paragraph.");
    r.press(&["v"]);
    for text in ["Cleaned", "Second paragraph.", "Raw", "um The plan.", "stt/model + chat/model · $0.00120"] {
        r.sees(text);
    }
    r.press(&["r", "enter"]);
    assert_eq!(copied(&r), [format!("um {long}"), long]);
    r.sees_not("Second paragraph.");
    // Its keys are its own: x there deletes nothing.
    r.press(&["v", "x", "esc"]);
    assert_eq!(saved_texts(&r).len(), 1);
}

#[test]
fn a_new_cleanup_is_saved_and_its_cost_counted() {
    let mut r = dashboard();
    let raw = Dictation { cleanup_model: None, cleanup_cost: None, ..dictation("um raw text", "um raw text") };
    r.engine(Event::Dictation(Box::new(raw)));
    r.press(&["v"]);
    r.sees_not("Raw");
    r.press(&["c"]);
    r.wait_for("Re-cleaned  ");
    r.sees("Hello world.");
    r.sees("um raw text");
    r.press(&["enter"]);
    assert_eq!(copied(&r), ["Hello world."]);
    r.sees("session $0.0012 (1 dictation) · today $0.0012");
    assert_eq!(saved_texts(&r), ["Hello world."]);
    r.press(&["v"]);
    r.sees("cleaned by DeepInfra · cleanup changed");
}

#[test]
fn a_failed_new_cleanup_changes_only_the_cost() {
    let world = FakeWorld {
        cleanup: Box::new(|raw| CleanupResult {
            text: raw.into(),
            usage: usage(0.0002),
            problem: Some("output length changed 2.0x".into()),
            ..CleanupResult::default()
        }),
        ..FakeWorld::default()
    };
    let mut r = Setup { world, ..Setup::default() }.start(|_, _| {});
    let raw = Dictation { cleanup_model: None, cleanup_cost: None, ..dictation("raw text", "raw text") };
    r.engine(Event::Dictation(Box::new(raw)));
    r.press(&["v", "c"]);
    r.wait_for("Re-clean fallback: output length changed 2.0x");
    r.press(&["esc"]);
    r.sees("session $0.0012 (1 dictation) · today $0.0012");
    assert_eq!(saved_texts(&r), ["raw text"]);
}

#[test]
fn a_new_cleanup_that_comes_late_does_not_show_up_in_another_entry() {
    let mut r = with_history(&["Another one."]);
    let old = History::new(r.config.paths.history_file(), 200).load().remove(0);
    r.engine(dictated("The open one."));
    r.press(&["v", "c"]);
    let result = Recleaned {
        text: "Late.".into(),
        error: None,
        model: "chat/model".into(),
        cost: None,
        provider: None,
        seconds: 0.1,
    };
    r.app.send(Message::Recleaned(Box::new(old), result));
    r.wait_for("Hello world.");
    r.press(&["esc"]);
    r.sees("Late."); // but it is in the list
}

// ---------------------------------------------------------------- permissions

#[test]
fn missing_permissions_are_shown_until_they_are_granted() {
    let system = super::testing::FakeSystem::default();
    lock(&system.granted).clear();
    lock(&system.granted).insert(Permission::Microphone);
    let mut r = Setup { system, ..Setup::default() }.start(|_, _| {});
    r.sees("⚠ TestTerm needs Input Monitoring (hotkey) and Accessibility (pasting)");
    r.press(&["p"]);
    assert_eq!(*lock(&r.system.requested), [Permission::InputMonitoring]);
    r.sees("Turn on TestTerm under Input Monitoring");
    assert!(r.app.next_wake().unwrap() <= Duration::from_secs(2), "looks again");
    *lock(&r.world.hotkey) = None;
    lock(&r.system.granted).extend([Permission::InputMonitoring, Permission::Accessibility]);
    r.wait_for("Permissions granted");
    r.sees_not("⚠");
    assert!(lock(&r.world.hotkey).is_some(), "a new listener picks up the grant");
    r.press(&["p"]);
    assert_eq!(lock(&r.system.requested).len(), 1);
}

// ---------------------------------------------------------------- meetings

#[test]
fn a_meeting_is_recorded_with_the_dictation_microphone_and_shows_its_transcript() {
    let mut r = Setup::default().start(|_, s| s.device = Some("AirPods".into()));
    r.sees_not("meeting recorder");
    r.press(&["M"]);
    assert_eq!(*lock(&r.system.meeting.calls), ["start AirPods"]);
    r.sees("starting the meeting recorder…");
    r.meeting(State::Recording, SessionEvent::Started);
    r.sees("meeting 00:00");
    r.wait_for("▆");
    let excerpt = "and then we talked about ".repeat(9) + "the warehouse rent";
    r.meeting(State::Recording, SessionEvent::Status { excerpt: Some(excerpt), warning: None });
    r.sees("the warehouse rent  shift+m stops");
}

#[test]
fn dictation_goes_on_during_a_meeting() {
    let mut r = meeting_started();
    r.engine(Event::RecordingStarted);
    r.sees("recording  0.0s");
    r.sees("meeting 00:00");
    r.press(&["esc"]);
    assert_eq!(*lock(&r.system.meeting.calls), ["start default"], "esc is for the dictation");
}

#[test]
fn stopping_a_meeting_takes_a_second_press() {
    let mut r = meeting_started();
    r.press(&["M"]);
    r.sees("Press shift+m again to stop the meeting");
    assert_eq!(lock(&r.system.meeting.calls).len(), 1);
    r.press(&["M"]);
    assert_eq!(*lock(&r.system.meeting.calls), ["start default", "stop"]);
    r.sees("writing the meeting's transcript and summary…");
    r.meeting(State::Finishing, SessionEvent::Started); // late: it was stopped while starting
    r.meeting(State::Finishing, SessionEvent::Finishing);
    r.sees("writing the meeting's transcript");
    r.press(&["M"]);
    r.sees("The last meeting is still being written");
    r.meeting(State::Finishing, SessionEvent::Finished { name: "Budget".into(), you_open: true, ok: true });
    r.meeting(State::Idle, SessionEvent::Exited { code: Some(0), finished: true, detail: String::new() });
    r.sees_not("writing the meeting's transcript");
    r.sees("Budget is saved; h shows the meetings.");
    r.sees("h, enter, s.");
}

#[test]
fn discarding_a_meeting_takes_a_second_press() {
    let mut r = meeting_started();
    r.sees("shift+x discards");
    r.press(&["X"]);
    r.sees("Press shift+x again to discard the meeting");
    r.press(&["M"]); // something else: starts asking anew
    r.press(&["X"]);
    assert_eq!(lock(&r.system.meeting.calls).len(), 1);
    r.press(&["h", "X"]); // the list has the key too
    assert_eq!(*lock(&r.system.meeting.calls), ["start default", "discard"]);
    r.press(&["esc"]);
    r.sees("discarding the meeting…");
    r.meeting(State::Finishing, SessionEvent::Discarded);
    r.meeting(State::Idle, SessionEvent::Exited { code: Some(0), finished: true, detail: String::new() });
    r.sees("Discarded, nothing was kept");
    r.sees_not("discarding the meeting…");
    r.press(&["X"]);
    r.sees("No meeting is being recorded");
}

#[test]
fn meeting_messages_keep_their_severity_and_only_errors_replace_the_exit_error() {
    for (level, severity) in [
        (MessageLevel::Info, Severity::Info),
        (MessageLevel::Warning, Severity::Warning),
        (MessageLevel::Error, Severity::Error),
    ] {
        let mut r = meeting_started();
        let detail = "missing audio";
        r.meeting(State::Recording, SessionEvent::Message { text: detail.into(), level });
        r.sees(detail);
        let toast = r.app.toasts().last().unwrap();
        assert_eq!(toast.title.as_deref(), Some("Meeting"));
        assert_eq!(toast.severity, severity);

        r.meeting(State::Idle, SessionEvent::Exited { code: Some(1), finished: false, detail: detail.into() });
        let levels: Vec<_> = r.app.toasts().iter().filter(|t| t.text == detail).map(|t| t.severity).collect();
        if severity == Severity::Error {
            assert_eq!(levels, [Severity::Error]);
        } else {
            assert_eq!(levels, [severity, Severity::Error]);
        }
    }
}

#[test]
fn a_meeting_that_fails_says_why_once() {
    let mut r = dashboard();
    r.press(&["M"]);
    let detail = "another meeting is already running";
    r.meeting(State::Idle, SessionEvent::Exited { code: Some(1), finished: false, detail: detail.into() });
    r.sees(detail);
    r.sees_not("starting the meeting recorder");
    r.click(detail);

    r.press(&["M"]);
    r.meeting(State::Starting, SessionEvent::Message { text: detail.into(), level: MessageLevel::Error });
    r.meeting(State::Starting, SessionEvent::Message { text: "late warning".into(), level: MessageLevel::Warning });
    r.meeting(State::Idle, SessionEvent::Exited { code: Some(1), finished: false, detail: detail.into() });
    assert_eq!(r.screen().matches(detail).count(), 1);
    r.click(detail);
    r.press(&["M"]);
    r.meeting(State::Idle, SessionEvent::Exited { code: Some(1), finished: false, detail: detail.into() });
    r.sees(detail); // an earlier recording's error cannot suppress this one
    r.press(&["M"]);
    r.meeting(State::Idle, SessionEvent::Exited { code: None, finished: false, detail: String::new() });
    r.sees("the recorder stopped (exit a signal)");
}

#[test]
fn cancelling_a_starting_meeting_does_not_look_like_an_error() {
    let mut r = dashboard();
    r.press(&["M"]);
    r.sees("starting the meeting recorder…");
    r.sees("shift+m cancels");
    r.press(&["M"]);
    r.sees("Press shift+m again to cancel starting the meeting");
    r.press(&["M"]);
    r.sees("stopping the meeting recorder…");
    r.sees_not("writing the meeting's transcript");
    r.meeting(State::Finishing, SessionEvent::Cancelled);
    r.meeting(State::Idle, SessionEvent::Exited { code: Some(1), finished: true, detail: String::new() });
    r.sees("Stopped before recording started");
    let toast = r.app.toasts().iter().find(|t| t.text == "Stopped before recording started").unwrap();
    assert_eq!(toast.severity, Severity::Info);
    assert!(!r.app.toasts().iter().any(|t| t.severity == Severity::Error));
}

#[test]
fn a_meeting_finished_with_errors_warns_and_shows_the_error_once() {
    let mut r = meeting_started();
    let error = "could not save meta.json: disk full";
    r.meeting(State::Finishing, SessionEvent::Message { text: error.into(), level: MessageLevel::Error });
    let err = r.app.toasts().last().unwrap();
    assert_eq!(err.severity, Severity::Error);
    assert_eq!(err.text, error);
    r.meeting(State::Finishing, SessionEvent::Finished { name: "Sync".into(), you_open: false, ok: false });
    r.meeting(State::Idle, SessionEvent::Exited { code: Some(1), finished: true, detail: error.into() });
    let fin = r.app.toasts().last().unwrap();
    assert_eq!(fin.severity, Severity::Warning);
    assert!(fin.text.contains("Sync is saved with errors; h shows details."));
    assert_eq!(r.app.toasts().iter().filter(|t| t.severity == Severity::Error).count(), 1);
}

#[test]
fn changing_mic_or_settings_during_a_meeting_says_the_meeting_keeps_its_own() {
    let mut r = meeting_started();
    r.press(&["d", "down", "down", "enter"]);
    assert_eq!(r.app.toasts().last().unwrap().text, "Microphone: AirPods (current meeting keeps its microphone)");
    r.sees("current meeting keeps its");
    r.press(&["s"]);
    r.type_text("fi");
    r.press(&["ctrl+s"]);
    assert_eq!(r.app.toasts().last().unwrap().text, "Settings saved (active meeting keeps its settings)");
    r.sees("Settings saved (active meeting keeps its settings)");
}

#[test]
fn quitting_takes_a_second_press_only_while_a_meeting_is_recorded() {
    let mut r = dashboard();
    r.press(&["q"]);
    assert!(r.app.quit);

    for key in ["q", "ctrl+c"] {
        let mut r = meeting_started();
        r.press(&[key]);
        assert!(!r.app.quit);
        r.sees("finished in the");
        r.press(&[key]);
        assert!(r.app.quit);
        r.app.shutdown();
        assert_eq!(lock(&r.system.meeting.calls).last().unwrap(), "close");
    }
}

// ---------------------------------------------------------------- the whole screen

#[test]
fn every_window_size_can_be_drawn() {
    let mut r = meeting_started();
    lock(&r.system.granted).clear();
    r.engine(dictated("Something said. 漢字"));
    r.engine(notice("something went wrong", true));
    r.press(&["/"]);
    for screen in ["", "v"] {
        if !screen.is_empty() {
            r.press(&["enter", screen]);
        }
        for width in [1, 2, 3, 7, 20, 41, 80, 200] {
            for height in [1, 2, 3, 5, 9, 16, 24, 70] {
                r.size = (width, height);
                r.draw();
            }
        }
    }
}

#[test]
fn a_small_terminal_still_shows_the_history_and_the_keys() {
    let mut r = with_history(&["Apple pie."]);
    r.size = (80, 24);
    for text in ["Apple pie.", "Press ctrl+alt+space", "q Quit", "session $"] {
        r.sees(text);
    }
}

#[test]
fn the_footer_can_be_clicked() {
    let mut r = dashboard();
    r.click("c Cleanup");
    assert!(r.settings().cleanup);
    r.click("Quit");
    assert!(r.app.quit);
}

#[test]
fn clicking_footer_buttons_while_filter_is_focused_runs_their_actions() {
    let mut r = with_history(&["Apple pie.", "Banana bread."]);
    r.press(&["/"]);
    r.type_text("app");
    r.sees("1/2 matching");

    // Clicking "s Settings" must open Settings instead of typing 's' into the filter.
    r.click("s Settings");
    r.sees("Changes are saved to config.toml.");
    r.press(&["esc"]);
    r.sees("1/2 matching");

    // Refocus the filter, verify it still accepts typing, then click "q Quit".
    r.press(&["tab"]);
    r.type_text("le");
    r.sees("1/2 matching");
    r.click("q Quit");
    assert!(r.app.quit);
}

#[test]
fn nothing_is_redrawn_while_nothing_happens() {
    let mut r = dashboard();
    assert_eq!(r.app.next_wake(), None);
    r.engine(Event::RecordingStarted);
    assert!(r.app.next_wake().unwrap() <= super::FRAME);
}

#[test]
fn keys_open_the_screens_they_name() {
    let system = super::testing::FakeSystem::default();
    *lock(&system.models) = (vec![model("acme/one", "$1.00/M")], Source::Live);
    let mic = FakeMic::default();
    let mut r = Setup { system, mic, ..Setup::default() }.start(|_: &Config, _| {});
    for (key, title) in [
        ("m", "acme/one"),
        ("C", "acme/one"),
        ("d", "AirPods"),
        ("k", "Key terms"),
        ("h", "Meetings"),
        ("s", "Settings"),
    ] {
        let before = r.screen();
        assert!(!before.contains(&format!("{title}\n")));
        r.press(&[key]);
        r.wait_for(title);
        assert_ne!(r.screen(), before, "{key}");
        r.press(&["esc"]);
        assert_eq!(r.screen(), before, "{key}: closed again");
    }
}

#[test]
fn a_scroll_that_began_in_settings_does_not_move_the_history() {
    let mut r = with_history(&["First.", "Second.", "Third."]);
    let row = r.lines().iter().position(|l| l.contains("Third.")).unwrap() as u16;
    let up =
        Input::Mouse(MouseEvent { kind: MouseEventKind::ScrollUp, column: 20, row, modifiers: KeyModifiers::NONE });
    let selected = |r: &mut Rig, text: &str| r.lines().iter().any(|l| l.contains('▸') && l.contains(text));
    r.press(&["s"]);
    r.app.input(&up);
    r.press(&["esc"]);
    r.draw();
    for _ in 0..5 {
        r.app.input(&up); // the trackpad's momentum, or what the terminal held back
    }
    assert!(selected(&mut r, "Third."), "{}", r.screen());
    r.press(&["up"]);
    assert!(selected(&mut r, "Second."), "keys work at once");
    std::thread::sleep(Duration::from_millis(250));
    r.app.input(&up);
    assert!(selected(&mut r, "First."), "a new scroll works");
}
