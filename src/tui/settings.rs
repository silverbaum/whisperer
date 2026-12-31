//! The less frequent options. Dismissed with `Outcome::Settings`.

use std::num::IntErrorKind;

use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Text};

use super::guide::GuideScreen;
use super::keyterms::KeytermsScreen;
use super::meeting_settings::MeetingSettingsScreen;
use super::system::System;
use super::ui::{
    Binding, Canvas, Form, Input, Reply, Row, Severity, Toast, binding, dim, field, is_key, modal, row, text,
    text_cell, widget_cell,
};
use super::widgets::{Button, Select, Switch, TextInput};
use super::{Cx, Mailbox, Message, Outcome, Screen, UpdateState};
use crate::VERSION;
use crate::engine::Settings;
use crate::hotkey::Combo;
use crate::update::Check;
use crate::util::plural;

const REASONING: [(&str, &str); 6] =
    [("auto", "auto"), ("off", "off"), ("minimal", "minimal"), ("low", "low"), ("medium", "medium"), ("high", "high")];
const ROUTING: [(&str, &str); 4] = [
    ("auto: OpenRouter decides", "auto"),
    ("quickest reply", "latency"),
    ("cheapest", "price"),
    ("balanced: cheapest of the quick", "balanced"),
];
const DATA_POLICY: [(&str, &str); 3] = [
    ("request ZDR (OpenRouter policy applies)", "zdr"),
    ("no data collection (more models)", "deny"),
    ("any provider", "any"),
];
const HELP: &str = "Hotkey syntax: <ctrl>, <alt>, <cmd>, <shift>, <space>, <f13>, letters. \
    Transcripts are kept in ~/.local/share/whisperer/history.jsonl; 0 deletes it. \
    Changes are saved to config.toml.\n\
    To exclude Safety Retention, select ZDR only in OpenRouter privacy settings.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Language,
    Hotkey,
    Mode,
    Reasoning,
    Routing,
    Instructions,
    Keyterms,
    Guide,
    DataPolicy,
    Insert,
    TrailingSpace,
    Sounds,
    MaxRecord,
    History,
    Meetings,
    Update,
    Cancel,
    Save,
}

struct Widgets {
    language: TextInput,
    hotkey: TextInput,
    mode: Select,
    reasoning: Select,
    routing: Select,
    instructions: TextInput,
    keyterms: Button,
    guide: Button,
    data_policy: Select,
    insert: Select,
    trailing_space: Switch,
    sounds: Switch,
    max_record: TextInput,
    history: TextInput,
    meetings: Button,
    update: Button,
    cancel: Button,
    save: Button,
}

#[derive(Default)]
struct Errors {
    hotkey: Option<String>,
    max_record: Option<String>,
    history: Option<String>,
}

fn error_row<'a, Id>(message: &'a str) -> Row<'a, Id> {
    row(vec![
        text_cell(Constraint::Length(24), ""),
        text_cell(Constraint::Fill(1), Text::styled(message, Style::new().fg(Color::Red))),
    ])
}

impl Widgets {
    fn rows<'a>(&'a mut self, errors: &'a Errors) -> Vec<Row<'a, Id>> {
        let cancel = widget_cell(Constraint::Length(self.cancel.width()), Id::Cancel, &mut self.cancel);
        let save = widget_cell(Constraint::Length(self.save.width()), Id::Save, &mut self.save);
        let mut rows =
            vec![field("Language", Id::Language, &mut self.language), field("Hotkey", Id::Hotkey, &mut self.hotkey)];
        if let Some(msg) = &errors.hotkey {
            rows.push(error_row(msg));
        }
        rows.extend([
            field("Hotkey mode", Id::Mode, &mut self.mode),
            field("Cleanup thinking", Id::Reasoning, &mut self.reasoning),
            field("Cleanup provider", Id::Routing, &mut self.routing),
            field("Cleanup instructions", Id::Instructions, &mut self.instructions),
            field("Key terms", Id::Keyterms, &mut self.keyterms),
            field("Cleanup guide", Id::Guide, &mut self.guide),
            field("Data policy", Id::DataPolicy, &mut self.data_policy),
            field("Insert text by", Id::Insert, &mut self.insert),
            field("Trailing space", Id::TrailingSpace, &mut self.trailing_space),
            field("Sounds", Id::Sounds, &mut self.sounds),
            field("Max recording (s)", Id::MaxRecord, &mut self.max_record),
        ]);
        if let Some(msg) = &errors.max_record {
            rows.push(error_row(msg));
        }
        rows.push(field("Transcripts to keep", Id::History, &mut self.history));
        if let Some(msg) = &errors.history {
            rows.push(error_row(msg));
        }
        rows.extend([
            field("Meetings", Id::Meetings, &mut self.meetings).gap(1),
            field("Version", Id::Update, &mut self.update),
            text(Text::styled(HELP, dim())).gap(1),
            row(vec![cancel, save]).right().gap(1),
        ]);
        rows
    }
}

/// What a text field means: an untouched one keeps the value it was made from as it is, else
/// what was typed, trimmed, and None if that is nothing.
pub(super) fn typed(input: &TextInput, before: Option<&str>) -> Option<String> {
    if input.value == TextInput::new(before.unwrap_or_default(), "").value {
        return before.map(String::from);
    }
    Some(input.value.trim()).filter(|v| !v.is_empty()).map(String::from)
}

fn validate_hotkey(input: &TextInput, old: &str) -> Result<String, String> {
    let Some(spec) = typed(input, Some(old)) else {
        return Err("Enter a hotkey, e.g. <ctrl>+<alt>+<space>.".into());
    };
    Combo::parse(&spec)?;
    Ok(spec)
}

fn validate_nonneg(input: &TextInput, zero_hint: &str) -> Result<u64, String> {
    let raw = input.value.trim();
    if raw.is_empty() {
        return Err(format!("Enter a whole number ({zero_hint})."));
    }
    match raw.parse::<i64>() {
        Ok(n) => u64::try_from(n).map_err(|_| format!("Must be 0 or greater ({zero_hint}).")),
        Err(e) if *e.kind() == IntErrorKind::PosOverflow => {
            Err("Number too large; enter a smaller whole number.".into())
        }
        Err(_) => Err(format!("Enter a whole number ({zero_hint}).")),
    }
}

fn validate_history(input: &TextInput) -> Result<usize, String> {
    let n = validate_nonneg(input, "0 deletes saved history")?;
    usize::try_from(n).map_err(|_| "Number too large; enter a smaller whole number.".into())
}

pub struct SettingsScreen {
    form: Form<Id>,
    w: Widgets,
    errors: Errors,
    /// The settings the form was filled from.
    opened: Settings,
    /// Nothing to show about updates yet: what an earlier visit left in `Cx` is old news.
    fresh: bool,
}

impl SettingsScreen {
    pub fn new(cx: &Cx) -> Self {
        let s = cx.settings();
        let digits = |value: String, placeholder| {
            let mut input = TextInput::new(&value, placeholder);
            input.digits = true;
            input
        };
        let w = Widgets {
            language: TextInput::new(s.language.as_deref().unwrap_or_default(), "auto-detect, or fi / en / sv …"),
            hotkey: TextInput::new(&s.hotkey, "<ctrl>+<alt>+<space>"),
            mode: Select::new(&[("press to start/stop", "toggle"), ("hold while speaking", "hold")], &s.mode),
            reasoning: Select::new(&REASONING, &s.cleanup_reasoning),
            routing: Select::new(&ROUTING, &s.cleanup_routing),
            instructions: TextInput::new(
                s.cleanup_instructions.as_deref().unwrap_or_default(),
                "extra rule, e.g. use British spelling",
            ),
            keyterms: Button::default(),
            guide: Button::default(),
            data_policy: Select::new(&DATA_POLICY, &s.data_policy),
            insert: Select::new(&[("pasting (fast)", "paste"), ("typing keystrokes", "type")], &s.insert),
            trailing_space: Switch::new(s.trailing_space),
            sounds: Switch::new(s.sounds),
            max_record: digits(s.max_record_seconds.to_string(), "0 = no limit"),
            history: digits(s.history_size.to_string(), "0 = don't save any"),
            meetings: Button::new("models, cleanup and summary · edit…"),
            update: Button::default(),
            cancel: Button::new("Cancel"),
            save: Button::primary("Save"),
        };
        SettingsScreen {
            form: Form::new(Id::Language),
            w,
            errors: Errors::default(),
            opened: s,
            fresh: !cx.update.locked,
        }
    }

    /// The labels that follow the settings in use and the update check.
    fn sync(&mut self, cx: &Cx) {
        let s = cx.settings();
        let n = s.keyterms.len();
        let off = if s.use_keyterms { "" } else { "off, " };
        self.w.keyterms.label = format!("{off}{n} term{} · edit…", plural(n));
        let guide = if s.cleanup_guide_text.is_some() { "your own text" } else { "built-in text" };
        self.w.guide.label =
            if s.cleanup_guide { format!("on, {guide} · edit…") } else { format!("off ({guide} kept) · edit…") };
        self.w.update.label = if self.fresh || cx.update.text.is_empty() {
            format!("{VERSION} · check for updates")
        } else {
            cx.update.text.clone()
        };
        self.w.update.disabled = cx.update.locked;
    }

    fn save(&mut self, cx: &mut Cx) {
        let hotkey = validate_hotkey(&self.w.hotkey, &self.opened.hotkey);
        let max_record = validate_nonneg(&self.w.max_record, "0 = no limit");
        let history = validate_history(&self.w.history);
        let (hotkey, max_record, history) = match (hotkey, max_record, history) {
            (Ok(hotkey), Ok(max_record), Ok(history)) => (hotkey, max_record, history),
            (hotkey, max_record, history) => {
                self.errors = Errors { hotkey: hotkey.err(), max_record: max_record.err(), history: history.err() };
                let first_invalid = if self.errors.hotkey.is_some() {
                    Id::Hotkey
                } else if self.errors.max_record.is_some() {
                    Id::MaxRecord
                } else {
                    Id::History
                };
                self.form.focus = Some(first_invalid);
                self.form.reveal();
                return;
            }
        };

        let (w, old) = (&self.w, &self.opened);
        let mut new = cx.settings();
        new.language = typed(&w.language, old.language.as_deref());
        new.hotkey = hotkey;
        new.mode = w.mode.value().into();
        new.cleanup_reasoning = w.reasoning.value().into();
        new.cleanup_routing = w.routing.value().into();
        new.cleanup_instructions = typed(&w.instructions, old.cleanup_instructions.as_deref());
        new.data_policy = w.data_policy.value().into();
        new.insert = w.insert.value().into();
        new.trailing_space = w.trailing_space.on;
        new.sounds = w.sounds.on;
        new.max_record_seconds = max_record;
        new.history_size = history;
        cx.dismiss(Outcome::Settings(Box::new(new)));
    }

    fn check_update(&mut self, cx: &mut Cx) {
        if cx.update.locked {
            return;
        }
        self.fresh = false;
        // At once, so that a second press can't start a second check.
        cx.update = UpdateState { text: "checking GitHub…".into(), locked: true };
        let system = cx.system.clone();
        if !cx.spawn("update", move |mailbox| update(&*system, Check::available, mailbox)) {
            cx.update = UpdateState { text: format!("{VERSION} · update failed, try again"), locked: false };
        }
    }
}

/// Reports a check that ends without an outcome (a panic), so the button isn't locked for good.
struct Unfinished<'a>(Option<&'a Mailbox>);

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if let Some(mailbox) = self.0 {
            failed(mailbox, "update failed: the check stopped unexpectedly");
        }
    }
}

fn show(mailbox: &Mailbox, text: String, busy: bool) {
    let locked = busy || text.starts_with("installed");
    mailbox.send(Message::Update(UpdateState { text, locked }));
}

/// Also a notification, so it isn't lost if Settings closes meanwhile.
fn tell(mailbox: &Mailbox, severity: Severity, said: String) {
    let toast = Toast { title: Some("Update".into()), ..Toast::new(severity, said, 15.0) };
    mailbox.send(Message::Notify(toast));
}

fn failed(mailbox: &Mailbox, why: &str) {
    show(mailbox, format!("{VERSION} · update failed, try again"), false);
    tell(mailbox, Severity::Error, why.into());
}

/// Check for a newer release and install it (on a thread of its own).
fn update(system: &dyn System, available: fn(&Check) -> bool, mailbox: &Mailbox) {
    let mut unfinished = Unfinished(Some(mailbox));
    let found = system.check_update();
    match found {
        Err(e) => failed(mailbox, &e.0),
        Ok(found) if !available(&found) => {
            let state = if found.latest.is_some() { "up to date" } else { "no releases yet" };
            show(mailbox, format!("{VERSION} · {state}"), false);
        }
        Ok(found) => {
            let latest = found.latest.as_deref().unwrap_or_default();
            show(mailbox, format!("installing {latest}…"), true);
            match system.install_update(&found) {
                Err(e) => failed(mailbox, &e.0),
                Ok(version) => {
                    show(mailbox, format!("installed {version} · used from the next start"), false);
                    let said = format!("whisperer {version} is installed and starts next time you open whisperer.");
                    tell(mailbox, Severity::Info, said);
                }
            }
        }
    }
    unfinished.0 = None;
}

impl Screen for SettingsScreen {
    fn draw(&mut self, c: &mut Canvas, area: Rect, cx: &Cx) {
        self.sync(cx);
        let width = area.width.min(78);
        let height = self.form.height(width.saturating_sub(4), &self.w.rows(&self.errors)).saturating_add(2);
        let inside = modal(c, area, width, height, Line::from("Settings"));
        self.form.draw(c, inside, self.w.rows(&self.errors));
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        if let Input::Key(key) = input {
            if is_key(key, "esc") {
                return cx.close();
            }
            if is_key(key, "ctrl+s") {
                return self.save(cx);
            }
        }
        self.sync(cx);
        match self.form.input(input, self.w.rows(&self.errors)) {
            Some((Id::Hotkey, Reply::Changed)) if self.errors.hotkey.is_some() => {
                self.errors.hotkey = validate_hotkey(&self.w.hotkey, &self.opened.hotkey).err();
            }
            Some((Id::MaxRecord, Reply::Changed)) if self.errors.max_record.is_some() => {
                self.errors.max_record = validate_nonneg(&self.w.max_record, "0 = no limit").err();
            }
            Some((Id::History, Reply::Changed)) if self.errors.history.is_some() => {
                self.errors.history = validate_history(&self.w.history).err();
            }
            Some((Id::Language | Id::Hotkey | Id::Instructions | Id::MaxRecord | Id::History, Reply::Activated)) => {
                self.form.focus_next(self.w.rows(&self.errors));
            }
            Some((id, Reply::Activated)) => match id {
                Id::Keyterms => {
                    let screen = KeytermsScreen::new(cx);
                    cx.push(screen);
                }
                Id::Guide => {
                    let screen = GuideScreen::new(cx);
                    cx.push(screen);
                }
                Id::Meetings => {
                    let screen = MeetingSettingsScreen::new(cx);
                    cx.push(screen);
                }
                Id::Update => self.check_update(cx),
                Id::Cancel => cx.close(),
                Id::Save => self.save(cx),
                _ => {}
            },
            _ => {}
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![binding("esc", "Cancel"), binding("ctrl+s", "Save")]
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};

    use super::super::testing::{FakeSystem, Rig, Setup, dashboard};
    use super::*;
    use crate::engine::{Dictation, Event};
    use crate::update::UpdateError;
    use crate::util::lock;

    fn open() -> Rig {
        let mut rig = dashboard();
        rig.press(&["s"]);
        rig
    }

    /// Put the focus on the field `tabs` after the first, and replace its text.
    fn fill(rig: &mut Rig, tabs: usize, text: &str) {
        rig.press(&vec!["tab"; tabs]);
        rig.press(&["ctrl+e", "ctrl+u"]);
        rig.type_text(text);
        rig.press(&vec!["backtab"; tabs]);
    }

    #[test]
    fn saves_what_changed_and_restarts_the_hotkey() {
        let mut rig = open();
        rig.sees("Changes are saved to config.toml.");
        fill(&mut rig, 0, "fi");
        fill(&mut rig, 1, "<f13>");
        rig.press(&["tab", "tab", "tab", "tab", "right", "right", "right"]);
        rig.sees("balanced: cheapest of the quick");
        rig.press(&["tab", "tab", "tab", "tab", "right", "ctrl+s"]);
        let s = rig.settings();
        assert_eq!((s.language.as_deref(), s.hotkey.as_str()), (Some("fi"), "<f13>"));
        assert_eq!((s.cleanup_routing.as_str(), s.data_policy.as_str()), ("balanced", "deny"));
        for key in ["language", "hotkey", "cleanup_routing", "data_policy"] {
            assert!(rig.saved(key).is_some(), "{key}");
        }
        assert_eq!(rig.saved("sounds"), None);
        assert_eq!(lock(&rig.world.hotkey).as_ref().unwrap().0, "<f13>");
        rig.sees("Settings saved");
        rig.sees("Press f13 in any app");
    }

    #[test]
    fn nothing_changed_saves_nothing_and_cancel_drops_changes() {
        let mut rig = Setup::default().start(|_, s| s.cleanup_instructions = Some(" two\nlines ".into()));
        rig.press(&["s", "ctrl+s"]);
        rig.sees_not("Settings saved");
        assert_eq!(rig.settings().cleanup_instructions.as_deref(), Some(" two\nlines "));
        for cancel in ["esc", "click"] {
            rig.press(&["s"]);
            fill(&mut rig, 0, "sv");
            if cancel == "esc" {
                rig.press(&["esc"])
            } else {
                rig.click("Cancel")
            }
            rig.sees_not("Changes are saved to");
            assert_eq!(rig.settings().language, None);
        }
    }

    #[test]
    fn an_invalid_hotkey_stays_open_with_an_inline_error_and_keeps_other_edits() {
        let mut rig = open();
        let old_hotkey = rig.settings().hotkey;
        fill(&mut rig, 1, "bad");
        fill(&mut rig, 0, "en");
        rig.press(&["ctrl+s"]);

        // Modal stays open, draft edits stay intact, and focus moves to Hotkey with its error.
        rig.sees("Changes are saved to config.toml.");
        rig.sees("invalid hotkey 'bad': don't know the key 'bad'");
        assert_eq!(rig.settings().hotkey, old_hotkey);
        assert_eq!(rig.saved("language"), None);
        assert_eq!(rig.saved("hotkey"), None);

        // Correcting the focused Hotkey field clears the inline error and saves both edits.
        rig.press(&["ctrl+u"]);
        rig.type_text("<f13>");
        rig.sees_not("invalid hotkey");
        rig.press(&["ctrl+s"]);
        rig.sees_not("Changes are saved to config.toml.");
        assert_eq!(rig.saved("language").as_deref(), Some("\"en\""));
        assert_eq!(rig.saved("hotkey").as_deref(), Some("\"<f13>\""));
    }

    #[test]
    fn empty_and_overflowing_fields_show_inline_errors_and_reveal_them_at_80_by_24() {
        let mut rig = open();
        rig.size = (80, 24);
        let old = rig.settings();

        // Enter moves from Language to Hotkey without closing; empty Hotkey, overflow MaxRecord, empty History.
        rig.type_text("fi");
        rig.press(&["enter", "ctrl+u"]);
        fill(&mut rig, 11, "99999999999999999999");
        fill(&mut rig, 12, "");
        // Scroll to the bottom and click Save: validation focuses & reveals Hotkey at the top.
        rig.press(&["backtab"]);
        rig.click("Save");
        rig.sees("Enter a hotkey, e.g. <ctrl>+<alt>+<space>.");
        assert_eq!((rig.settings().hotkey, rig.settings().max_record_seconds), (old.hotkey, old.max_record_seconds));
        assert_eq!(rig.saved("language"), None);

        // Fix Hotkey (error clears live); Save now focuses & reveals MaxRecord with its inline error.
        rig.type_text("<f13>");
        rig.sees_not("Enter a hotkey");
        rig.press(&["ctrl+s"]);
        rig.sees("Max recording (s)");
        rig.sees("Number too large; enter a smaller whole number.");

        // Fix MaxRecord; Save now focuses & reveals History (blank is not mistaken for 0).
        rig.press(&["ctrl+u"]);
        rig.type_text("300");
        rig.sees_not("Number too large");
        rig.press(&["ctrl+s"]);
        rig.sees("Transcripts to keep");
        rig.sees("Enter a whole number (0 deletes saved history).");

        // Fix History and save everything together.
        rig.type_text("50");
        rig.sees_not("Enter a whole number");
        rig.press(&["ctrl+s"]);
        rig.sees("Settings saved");
        let s = rig.settings();
        assert_eq!(
            (s.language.as_deref(), s.hotkey.as_str(), s.max_record_seconds, s.history_size),
            (Some("fi"), "<f13>", 300, 50)
        );
    }

    #[test]
    fn switches_numbers_and_the_save_button() {
        let mut rig = open();
        rig.click("○ off"); // the first one: trailing space
        rig.press(&["tab", "tab", "ctrl+u", "a", "0"]);
        rig.click("Save");
        let s = rig.settings();
        assert_eq!((s.trailing_space, s.sounds, s.max_record_seconds), (true, false, 0));
        assert_eq!(rig.saved("trailing_space").unwrap(), "true");
        assert_eq!(rig.saved("max_record_seconds").unwrap(), "0");
    }

    #[test]
    fn keeping_no_history_clears_it() {
        let mut rig = dashboard();
        let said = Dictation { raw: "salaisuus".into(), text: "salaisuus".into(), ..Dictation::default() };
        rig.engine(Event::Dictation(Box::new(said)));
        rig.sees("salaisuus");
        rig.press(&["s"]);
        fill(&mut rig, 13, "0");
        rig.press(&["ctrl+s"]);
        rig.sees_not("salaisuus");
        assert!(!rig.config.paths.history_file().exists());
    }

    #[test]
    fn the_guide_and_key_terms_apply_at_once_and_their_labels_follow() {
        let mut rig = open();
        rig.sees("on, built-in text · edit…");
        rig.sees("0 terms · edit…");
        rig.click("on, built-in text");
        rig.sees("Added to the cleanup prompt");
        // Off, and a text of one's own.
        rig.press(&["space", "tab", "x", "ctrl+s"]);
        rig.sees("off (your own text kept) · edit…");
        rig.click("0 terms");
        rig.press(&["ctrl+end", "K", "v", "ctrl+s"]);
        // Cancelling Settings keeps what the sub-screens saved.
        rig.press(&["esc"]);
        assert!(!rig.settings().cleanup_guide);
        assert_eq!(rig.saved("cleanup_guide").unwrap(), "false");
        assert_eq!(rig.settings().keyterms.len(), 1);
        rig.press(&["s"]);
        rig.sees("1 term · edit…");
        rig.press(&["ctrl+s"]);
        assert!(!rig.settings().cleanup_guide);
    }

    #[test]
    fn scrolls_in_a_small_window_and_survives_any_size() {
        let mut rig = open();
        rig.size = (80, 24);
        rig.sees("Language");
        rig.sees_not("select ZDR only");
        rig.press(&["backtab"]);
        rig.sees("select ZDR only");
        rig.sees("Save");
        rig.click("cleanup and summary");
        rig.sees("Meeting settings");
        rig.press(&["esc"]);
        for size in [(40, 10), (6, 3), (1, 1)] {
            rig.size = size;
            rig.draw();
            rig.press(&["tab", "down"]);
        }
    }

    #[test]
    fn clicking_check_for_updates_while_scrolled_keeps_version_visible() {
        let mut rig = open();
        rig.size = (80, 24);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *lock(&rig.system.on_check_update) = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Err(UpdateError("offline test".into()))
        }));
        rig.press(&["backtab"]);
        rig.sees("check for updates");
        rig.sees_not("Language");

        rig.click("check for updates");
        entered_rx.recv().unwrap();
        // While the button is disabled ("checking GitHub…"), scroll must stay at Version.
        rig.sees("checking GitHub…");
        rig.sees("Version");
        rig.sees_not("Language");

        // Keys don't go to a widget that is out of view.
        let before = rig.screen();
        rig.press(&["enter", "space", "x"]);
        assert_eq!(rig.screen(), before);

        // Keyboard navigation still steps cleanly around the disabled button.
        rig.press(&["down"]);
        rig.sees("▸ Cancel ◂");
        rig.sees("checking GitHub…");
        rig.press(&["up"]);
        rig.sees("▸ models, cleanup and summary");

        release_tx.send(()).unwrap();
        rig.wait_for("update failed, try again");
    }

    #[test]
    fn a_failed_check_is_told_and_can_be_tried_again() {
        let mut rig = open();
        rig.click("check for updates");
        rig.wait_for("this is a test"); // sent after the button's new state
        rig.sees("update failed, try again");
        rig.sees("Update");
        // A new visit starts over.
        rig.press(&["esc", "s"]);
        rig.sees("check for updates");
        rig.click("check for updates");
        rig.wait_for("update failed, try again");
    }

    #[test]
    fn a_check_outlives_the_screen() {
        let mut rig = open();
        rig.click("check for updates");
        rig.press(&["esc"]);
        rig.wait_for("this is a test");
        rig.sees_not("Changes are saved to");
    }

    /// The button's states and the notifications of one run of the job.
    fn run(system: FakeSystem, available: fn(&Check) -> bool) -> (Vec<UpdateState>, Vec<(Severity, String)>) {
        let (tx, rx) = mpsc::channel();
        let mailbox = Mailbox { tx, wake: Arc::new(|| {}) };
        let job = std::panic::AssertUnwindSafe(|| update(&system, available, &mailbox));
        let _ = std::panic::catch_unwind(job);
        let (mut states, mut told) = (Vec::new(), Vec::new());
        for message in rx.try_iter() {
            match message {
                Message::Update(state) => states.push(state),
                Message::Notify(toast) => told.push((toast.severity, toast.text)),
                _ => panic!("unexpected message"),
            }
        }
        (states, told)
    }

    fn found(latest: Option<&str>) -> FakeSystem {
        let check = Check { current: VERSION.into(), latest: latest.map(String::from), url: "ssh://x".into() };
        FakeSystem { update: Ok(check).into(), ..FakeSystem::default() }
    }

    fn state(text: &str, locked: bool) -> UpdateState {
        UpdateState { text: text.into(), locked }
    }

    #[test]
    fn a_newer_release_is_installed() {
        let (states, told) = run(found(Some("v9.9.9")), |_| true);
        let installed = state("installed 9.9.9 · used from the next start", true);
        assert_eq!(states, [state("installing v9.9.9…", true), installed]);
        let said = "whisperer 9.9.9 is installed and starts next time you open whisperer.";
        assert_eq!(told, [(Severity::Info, said.to_string())]);
    }

    #[test]
    fn without_a_newer_release_nothing_is_installed() {
        for (latest, shown) in [(Some("v0.0.1"), "up to date"), (None, "no releases yet")] {
            let (states, told) = run(found(latest), |_| false);
            assert_eq!(states, [state(&format!("{VERSION} · {shown}"), false)]);
            assert!(told.is_empty());
        }
    }

    #[test]
    fn a_failed_or_crashed_install_unlocks_the_button() {
        let mut system = found(Some("v9"));
        system.installed = Err(UpdateError("Permission denied (publickey)".into())).into();
        let (states, told) = run(system, |_| true);
        let last = state(&format!("{VERSION} · update failed, try again"), false);
        assert_eq!(states.last(), Some(&last));
        assert_eq!(told, [(Severity::Error, "Permission denied (publickey)".to_string())]);

        let (states, told) = run(found(Some("v9")), |_| panic!("boom"));
        assert_eq!(states, [last]);
        assert_eq!(told.len(), 1);
    }
}
