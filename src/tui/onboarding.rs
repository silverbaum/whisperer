//! First-run setup: API key, microphone and (only if missing) permissions. Dismissed with
//! `Outcome::Onboarded`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::system::System;
use super::ui::{
    ACCENT, Binding, Canvas, Form, Input, Reply, Row, bold, dim, row, styled, text, text_cell, widget, widget_cell,
};
use super::views::{Meter, pretty_hotkey};
use super::widgets::{Button, List, TextInput};
use super::{Cx, FRAME, Mailbox, Message, Outcome, Screen};
use crate::credentials::{self, KeyCheck, KeyOrigin};
use crate::devices::{self, InputDevice};
use crate::engine::Engine;
use crate::permissions::{DICTATION, Permission};

/// Shorter in tests, which wait for them.
const MIC_TEST: Duration = Duration::from_millis(if cfg!(test) { 1500 } else { 4000 });
const PERMISSION_POLL: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 2000 });
const METER_WIDTH: usize = 24;
const WIDTH: u16 = 90;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Key,
    Save,
    Mics,
    Test,
    Permission(usize),
    Start,
}

#[derive(Clone, Copy, PartialEq)]
enum MicTest {
    Idle,
    Starting,
    Running {
        until: Instant,
    },
    /// `clear`: nothing is to be said about it.
    Stopping {
        clear: bool,
    },
}

struct Widgets {
    /// The field and its button; None when there was a key already.
    key: Option<(TextInput, Button)>,
    key_status: Span<'static>,
    mics: List,
    test: Button,
    meter: Meter,
    mic: MicTest,
    /// What the last mic test said.
    heard: Span<'static>,
    host: String,
    missing: Vec<(Permission, Button)>,
    start: Button,
}

fn coloured(text: impl Into<String>, color: Color) -> Span<'static> {
    styled(text, Style::new().fg(color))
}

impl Widgets {
    fn rows(&mut self, hotkey: &str) -> Vec<Row<'_, Id>> {
        let heading = |title: &str| text(Line::from(styled(title, bold()))).gap(1);
        let muted = |words: String| text(Line::from(styled(words, dim())));
        let mut rows = vec![
            text(Line::from(styled("Welcome to whisperer", bold().fg(ACCENT)))),
            muted(
                "Dictate into any app: press a hotkey, speak, press it again, and the text is typed where your \
                 cursor is."
                    .into(),
            ),
            heading("1. OpenRouter API key"),
        ];
        if let Some((input, save)) = &mut self.key {
            rows.push(muted(format!(
                "whisperer sends audio to OpenRouter. Create a key at {} and paste it here; it's stored in your \
                 macOS Keychain.",
                credentials::KEYS_URL
            )));
            let width = save.width();
            rows.push(row(vec![
                widget_cell(Constraint::Fill(1), Id::Key, input),
                widget_cell(Constraint::Length(width), Id::Save, save),
            ]));
        }
        rows.push(text(Line::from(self.key_status.clone())));

        rows.push(heading("2. Microphone"));
        rows.push(muted("The built-in mic usually beats a Bluetooth headset, which drops to call quality.".into()));
        rows.push(widget(Id::Mics, &mut self.mics));
        let meter = match self.mic {
            MicTest::Running { until } => {
                let left = until.saturating_duration_since(Instant::now()).as_secs_f64();
                let mut spans = self.meter.spans(Style::new().fg(Color::Green)).to_vec();
                spans.push(styled(format!(" speak now… {left:.0}s"), dim()));
                Line::from(spans)
            }
            _ => Line::from(self.heard.clone()),
        };
        let width = self.test.width();
        rows.push(
            row(vec![
                widget_cell(Constraint::Length(width), Id::Test, &mut self.test),
                text_cell(Constraint::Fill(1), meter),
            ])
            .gap(1),
        );

        if !self.missing.is_empty() {
            let needs = format!("macOS needs to allow {} (the app running whisperer):", self.host);
            rows.push(text(Line::from(coloured(needs, Color::Yellow))).gap(1));
            for (i, (p, button)) in self.missing.iter_mut().enumerate() {
                let width = button.width();
                rows.push(row(vec![
                    text_cell(Constraint::Fill(1), format!("{}, for {}", p.name(), p.why())),
                    widget_cell(Constraint::Length(width), Id::Permission(i), button),
                ]));
            }
        }

        rows.push(heading(&format!("3. Then press {hotkey} in any app, speak, and press it again.")));
        rows.push(widget(Id::Start, &mut self.start).gap(1));
        rows
    }

    /// The chosen microphone; None: the system default.
    fn device(&self, names: &[String]) -> Option<String> {
        names.get(self.mics.selected.checked_sub(1)?).cloned()
    }
}

pub struct Onboarding {
    /// To stop a mic test when the screen goes away.
    engine: Arc<Engine>,
    form: Form<Id>,
    w: Widgets,
    inputs: Vec<InputDevice>,
    /// The microphones' names, as listed after "System default".
    devices: Vec<String>,
    checking: bool,
    /// Counts the mic tests' starts and stops, so that late answers are ignored.
    test: u64,
    /// When to look at the permissions again; None while nothing is missing.
    permission_check: Option<Instant>,
}

/// Reports a key check that ends unexpectedly (a panic), so onboarding isn't locked for good.
struct UnfinishedKey<'a>(Option<&'a Mailbox>);

impl Drop for UnfinishedKey<'_> {
    fn drop(&mut self) {
        if let Some(mailbox) = self.0 {
            let check = KeyCheck { error: Some("the check stopped unexpectedly".into()), ..KeyCheck::default() };
            mailbox.send(Message::KeyChecked(check, Ok(())));
        }
    }
}

fn run_key_check(system: &dyn System, key: &str, mailbox: &Mailbox) {
    let mut guard = UnfinishedKey(Some(mailbox));
    let check = system.check_key(key);
    let saved = if check.ok { system.save_key(key) } else { Ok(()) };
    guard.0 = None;
    mailbox.send(Message::KeyChecked(check, saved));
}

impl Onboarding {
    pub fn new(cx: &Cx) -> Self {
        let mut mics = List::default();
        mics.max_rows = 6;

        let (key, key_status) = match cx.system.api_key() {
            Some((key, origin)) => {
                let place = if origin == KeyOrigin::Env { "environment variable" } else { "Keychain" };
                let found = format!("✓ Found {} in the {place}.", credentials::mask(&key));
                (None, coloured(found, Color::Green))
            }
            None => {
                let mut input = TextInput::new("", "sk-or-v1-…");
                input.password = true;
                (Some((input, Button::primary("Check & save"))), Span::default())
            }
        };
        let mut start = Button::primary("Start dictating");
        start.disabled = key.is_some();
        let focus = if key.is_some() { Id::Key } else { Id::Mics };
        let w = Widgets {
            key,
            key_status,
            mics,
            test: Button::new("Test mic"),
            meter: Meter::new(METER_WIDTH),
            mic: MicTest::Idle,
            heard: Span::default(),
            host: cx.system.host_app(),
            missing: vec![],
            start,
        };
        let mut screen = Onboarding {
            engine: cx.engine.clone(),
            form: Form::new(focus),
            w,
            inputs: vec![],
            devices: vec![],
            checking: false,
            test: 0,
            permission_check: None,
        };
        let wanted = cx.settings().device.filter(|s| !devices::is_default_spec(s));
        screen.set_inputs(&cx.inputs, wanted.as_deref());
        screen.check_permissions(cx);
        screen
    }

    fn set_inputs(&mut self, inputs: &[InputDevice], select_spec: Option<&str>) {
        let prev = self.w.device(&self.devices);
        let system = inputs.iter().find(|d| d.is_default).map_or("none", |d| &d.name);
        let mut rows = vec![vec![Line::from(vec!["System default ".into(), styled(format!("({system})"), dim())])]];
        rows.extend(inputs.iter().map(|d| vec![Line::from(d.name.clone())]));
        self.inputs = inputs.to_vec();
        self.devices = inputs.iter().map(|d| d.name.clone()).collect();
        self.w.mics.set(rows);
        let target = select_spec.and_then(|spec| devices::find(spec, inputs).map(|d| d.name.clone())).or(prev);
        self.w.mics.selected =
            target.and_then(|name| self.devices.iter().position(|n| *n == name).map(|i| i + 1)).unwrap_or(0);
    }

    /// Only missing permissions are listed; they vanish when granted.
    fn check_permissions(&mut self, cx: &Cx) {
        let missing: Vec<Permission> = DICTATION.into_iter().filter(|p| !cx.system.granted(*p)).collect();
        if !missing.iter().eq(self.w.missing.iter().map(|(p, _)| p)) {
            self.w.missing = missing.iter().map(|&p| (p, Button::new("Open settings"))).collect();
        }
        self.permission_check = (!missing.is_empty()).then(|| Instant::now() + PERMISSION_POLL);
    }

    fn check_key(&mut self, cx: &mut Cx) {
        let Some((input, save)) = &mut self.w.key else { return };
        if self.checking {
            return;
        }
        let key = input.value.trim().to_string();
        if key.is_empty() {
            self.w.key_status = coloured("Paste your key first.", Color::Red);
            return;
        }
        self.w.key_status = styled("Checking with OpenRouter…", dim());
        (self.checking, save.disabled) = (true, true);
        let system = cx.system.clone();
        if !cx.spawn("key", move |mailbox| run_key_check(&*system, &key, mailbox)) {
            (self.checking, save.disabled) = (false, false);
            self.w.key_status = coloured("✗ Could not start the check.", Color::Red);
        }
    }

    fn start_mic_test(&mut self, cx: &mut Cx) {
        self.test += 1;
        self.w.mic = MicTest::Starting;
        self.w.test.label = "Stop test".into();
        self.w.heard = styled("Opening mic…", dim());
        let (mailbox, test) = (cx.mailbox.clone(), self.test);
        self.engine.start_mic_test(self.w.device(&self.devices), move |error| {
            mailbox.send(Message::MicStarted(test, error));
        });
    }

    fn testing(&self) -> bool {
        matches!(self.w.mic, MicTest::Starting | MicTest::Running { .. })
    }

    /// Stop the test, if one runs. `clear`: and say nothing about it.
    fn stop_mic_test(&mut self, clear: bool, cx: &mut Cx) {
        if !self.testing() {
            return;
        }
        self.test += 1;
        self.w.mic = MicTest::Stopping { clear };
        self.w.test.label = "Test mic".into();
        if clear {
            self.w.heard = Span::default();
        }
        let (mailbox, test) = (cx.mailbox.clone(), self.test);
        self.engine.stop_mic_test(move |peak, error| mailbox.send(Message::MicStopped { test, peak, error }));
    }

    fn mic_started(&mut self, error: Option<&str>) {
        match error {
            Some(e) => {
                self.w.mic = MicTest::Idle;
                self.w.test.label = "Test mic".into();
                self.w.heard = coloured(format!("Could not open mic: {e}"), Color::Red);
            }
            None => {
                self.w.mic = MicTest::Running { until: Instant::now() + MIC_TEST };
                self.w.meter = Meter::new(METER_WIDTH);
                self.w.meter.push(self.engine.level());
            }
        }
    }

    fn mic_stopped(&mut self, peak: Option<u32>, error: Option<&str>) {
        let clear = self.w.mic == MicTest::Stopping { clear: true };
        self.w.mic = MicTest::Idle;
        self.w.test.label = "Test mic".into();
        self.w.heard = match (error, peak) {
            (Some(e), _) => coloured(format!("Mic test failed: {e}"), Color::Red),
            _ if clear => Span::default(),
            (None, Some(0)) => {
                coloured("No audio heard — check the mic or macOS Microphone permission.", Color::Yellow)
            }
            (None, Some(_)) => coloured("✓ Mic heard audio.", Color::Green),
            // It never opened.
            (None, None) => Span::default(),
        };
    }
}

impl Drop for Onboarding {
    fn drop(&mut self) {
        if self.testing() {
            self.engine.stop_mic_test(|_, _| {});
        }
    }
}

impl Screen for Onboarding {
    fn draw(&mut self, c: &mut Canvas, area: Rect, cx: &Cx) {
        let width = area.width.min(WIDTH);
        let margin = if width > 8 { 2 } else { 0 };
        let top = u16::from(area.height > 1);
        let column = Rect {
            x: area.x + (area.width - width) / 2 + margin,
            y: area.y + top,
            width: width - 2 * margin,
            height: area.height - top,
        };
        self.form.draw(c, column, self.w.rows(&pretty_hotkey(&cx.settings().hotkey)));
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        let before = self.w.mics.selected;
        let hotkey = pretty_hotkey(&cx.settings().hotkey);
        let Some((id, reply)) = self.form.input(input, self.w.rows(&hotkey)) else { return };
        // Another microphone: the test was not of that one.
        if self.w.mics.selected != before {
            self.stop_mic_test(true, cx);
        }
        if reply != Reply::Activated {
            return;
        }
        match id {
            Id::Key | Id::Save => self.check_key(cx),
            Id::Mics if !self.w.start.disabled => self.form.focus = Some(Id::Start),
            Id::Mics => {}
            Id::Test if self.testing() => self.stop_mic_test(false, cx),
            Id::Test => self.start_mic_test(cx),
            Id::Permission(i) => {
                if let Some((p, _)) = self.w.missing.get(i) {
                    cx.system.request(*p);
                }
            }
            Id::Start => {
                self.stop_mic_test(true, cx);
                cx.dismiss(Outcome::Onboarded(self.w.device(&self.devices)));
            }
        }
    }

    fn message(&mut self, message: &Message, _cx: &mut Cx) {
        match message {
            Message::KeyChecked(check, saved) if self.checking => {
                self.checking = false;
                let Some((input, save)) = &mut self.w.key else { return };
                save.disabled = false;
                self.w.key_status = match saved {
                    _ if !check.ok => {
                        let why = check.error.as_deref().unwrap_or("None");
                        coloured(format!("✗ That key didn't work: {why}"), Color::Red)
                    }
                    Err(e) => coloured(format!("✗ The key works, but {e}"), Color::Red),
                    Ok(()) => {
                        input.set("");
                        self.w.start.disabled = false;
                        self.form.focus = Some(Id::Mics);
                        coloured(format!("✓ Saved to the Keychain ({}).", check.summary()), Color::Green)
                    }
                };
            }
            Message::Inputs(_, inputs) if *inputs != self.inputs => self.set_inputs(inputs, None),
            Message::MicStarted(test, error) if *test == self.test => self.mic_started(error.as_deref()),
            Message::MicStopped { test, peak, error } if *test == self.test => {
                self.mic_stopped(*peak, error.as_deref());
            }
            _ => {}
        }
    }

    fn wants_tick(&self) -> Option<Duration> {
        let frame = matches!(self.w.mic, MicTest::Running { .. }).then_some(FRAME);
        let permissions = self.permission_check.map(|at| at.saturating_duration_since(Instant::now()));
        frame.into_iter().chain(permissions).min()
    }

    fn tick(&mut self, cx: &mut Cx) {
        let now = Instant::now();
        if let MicTest::Running { until } = self.w.mic {
            if now >= until {
                self.stop_mic_test(false, cx);
            } else {
                self.w.meter.push(self.engine.level());
            }
        }
        if self.permission_check.is_some_and(|at| at <= now) {
            self.check_permissions(cx);
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![]
    }

    fn full(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::Ordering::SeqCst;

    use super::super::testing::{Rig, Setup};
    use super::*;
    use crate::credentials::KeyCheck;
    use crate::engine::tests::FakeMic;
    use crate::util::lock;

    const KEY: &str = "sk-or-v1-good-key-1234";

    fn start(setup: Setup) -> Rig {
        Setup { onboarding: true, ..setup }.start(|_, _| {})
    }

    fn without_key() -> Setup {
        let setup = Setup::default();
        *lock(&setup.system.key) = None;
        setup
    }

    /// Wait, ticking the way the runner would.
    #[track_caller]
    fn wait(r: &mut Rig, done: impl Fn(&mut Rig) -> bool) {
        r.wait(|r| {
            r.app.next_wake();
            done(r)
        });
    }

    #[track_caller]
    fn wait_for(r: &mut Rig, text: &str) {
        wait(r, |r| r.screen().contains(text));
    }

    #[test]
    fn requires_a_working_key_then_saves_the_microphone() {
        let mut r = start(without_key());
        r.sees("Create a key at https://openrouter.ai/keys");
        r.click("Start dictating");
        r.sees("Welcome to whisperer");
        r.press(&["enter"]);
        r.sees("Paste your key first.");

        *lock(&r.system.key_check) =
            KeyCheck { error: Some("HTTP 401: User not found.".into()), ..KeyCheck::default() };
        r.paste("sk-or-v1-wrong");
        r.sees_not("wrong");
        r.click("Check & save");
        r.wait_for("✗ That key didn't work: HTTP 401: User not found.");
        assert!(lock(&r.system.saved_keys).is_empty());
        r.click("Start dictating");
        r.sees("Welcome to whisperer");

        *lock(&r.system.key_check) =
            KeyCheck { ok: true, usage: Some(0.0), limit_remaining: Some(5.0), ..KeyCheck::default() };
        *lock(&r.system.save_error) = Some("could not save to the Keychain: locked".into());
        r.click("•"); // back to the field
        r.press(&["end", "ctrl+u"]);
        r.paste(&format!("  {KEY} "));
        r.press(&["enter"]);
        r.wait_for("✗ The key works, but could not save to the Keychain: locked");

        *lock(&r.system.save_error) = None;
        r.click("Check & save");
        r.wait_for("✓ Saved to the Keychain (valid, $0.00 used, $5.00 left of its limit).");
        assert_eq!(*lock(&r.system.saved_keys), [KEY]);
        r.sees_not("•");

        // The focus is on the microphones now.
        r.press(&["down", "down"]);
        r.click("Start dictating");
        r.sees_not("Welcome to whisperer");
        assert_eq!(r.settings().device.as_deref(), Some("AirPods"));
        assert_eq!(r.saved("device").as_deref(), Some("\"AirPods\""));
    }

    #[test]
    fn an_existing_key_and_the_default_microphone() {
        let mut r = start(Setup::default());
        r.sees("✓ Found sk-or-v1-…cdef in the Keychain.");
        r.sees("System default (MacBook Microphone)");
        r.sees_not("Check & save");
        r.sees_not("macOS needs to allow");
        r.sees("3. Then press ");
        // Enter on a microphone goes to Start.
        r.press(&["enter", "enter"]);
        r.sees_not("Welcome to whisperer");
        assert_eq!(r.settings().device, None);
        assert_eq!(r.saved("device").as_deref(), Some("\"default\""));
    }

    #[test]
    fn the_configured_microphone_is_selected() {
        let mut r = Setup { onboarding: true, ..Setup::default() }
            .start(|_, settings| settings.device = Some("airpods".into()));
        r.click("Start dictating");
        assert_eq!(r.settings().device.as_deref(), Some("AirPods"));
    }

    #[test]
    fn lists_only_missing_permissions_until_granted() {
        let setup = Setup::default();
        lock(&setup.system.granted).remove(&Permission::Accessibility);
        let mut r = start(setup);
        r.sees("macOS needs to allow TestTerm (the app running whisperer):");
        r.sees("Accessibility, for pasting");
        r.sees_not("Microphone, for recording");
        r.click("Open settings");
        assert_eq!(*lock(&r.system.requested), [Permission::Accessibility]);
        lock(&r.system.granted).insert(Permission::Accessibility);
        wait(&mut r, |r| !r.screen().contains("macOS needs"));
        // Nothing left to look for.
        assert_eq!(r.app.next_wake(), None);
    }

    #[test]
    fn the_engine_and_device_watcher_start_when_setup_is_done() {
        let mut r = start(Setup::default());
        assert!(lock(&r.world.hotkey).is_none());
        assert!(lock(&r.system.on_devices).is_none());
        r.click("Start dictating");
        assert!(lock(&r.world.hotkey).is_some());
        assert!(lock(&r.system.on_devices).is_some());
    }

    fn with_mic(mic: FakeMic) -> Rig {
        start(Setup { mic, ..Setup::default() })
    }

    #[test]
    fn the_mic_test_runs_on_the_audio_thread_and_stops() {
        let threads = Arc::new(Mutex::new(Vec::new()));
        let seen = threads.clone();
        let on_start = Box::new(move || {
            lock(&seen).push(std::thread::current().name().unwrap_or_default().to_string());
            Ok(())
        });
        let mut r = with_mic(FakeMic { on_start, peak: 5000, ..FakeMic::default() });
        r.click("Test mic");
        wait_for(&mut r, "speak now…");
        r.sees("Stop test");
        assert_eq!(*lock(&threads), ["whisperer-audio"]);
        r.click("Stop test");
        wait_for(&mut r, "✓ Mic heard audio.");
        r.sees("Test mic");
        assert_eq!(r.mic.stops.load(SeqCst), 1);

        // Left alone it stops by itself, after showing the level.
        r.click("Test mic");
        wait_for(&mut r, "speak now…");
        wait(&mut r, |r| r.screen().contains("▆▆"));
        wait_for(&mut r, "✓ Mic heard audio.");
        assert_eq!(r.mic.stops.load(SeqCst), 2);

        // Another microphone: the test ends and says nothing.
        r.click("Test mic");
        wait_for(&mut r, "speak now…");
        r.click("AirPods");
        wait(&mut r, |r| r.mic.stops.load(SeqCst) == 3);
        r.sees_not("speak now");
        r.sees_not("Mic heard");

        r.click("Test mic");
        wait_for(&mut r, "speak now…");
        r.click("Start dictating");
        wait(&mut r, |r| r.mic.stops.load(SeqCst) == 4);
    }

    #[test]
    fn a_silent_or_broken_microphone_is_reported() {
        let mut r = with_mic(FakeMic { peak: 0, ..FakeMic::default() });
        r.click("Test mic");
        wait_for(&mut r, "speak now…");
        r.click("Stop test");
        wait_for(&mut r, "No audio heard — check the mic or macOS Microphone permission.");

        let mut r = with_mic(FakeMic { on_start: Box::new(|| Err("no such device".into())), ..FakeMic::default() });
        r.click("Test mic");
        wait_for(&mut r, "Could not open mic: no such device");
        r.sees("Test mic");
    }

    #[test]
    fn quitting_stops_the_mic_test() {
        let mut r = with_mic(FakeMic::default());
        r.click("Test mic");
        wait_for(&mut r, "speak now…");
        let mic = r.mic.clone();
        r.app.shutdown();
        wait(&mut r, |_| !mic.recording.load(SeqCst));
    }

    #[test]
    fn a_panic_in_check_key_re_enables_the_button() {
        let mut r = start(without_key());
        *lock(&r.system.on_check_key) = Some(Box::new(|_| panic!("boom")));
        r.paste(KEY);
        r.click("Check & save");
        r.wait_for("stopped unexpectedly");
        assert!(lock(&r.system.saved_keys).is_empty());

        // The button is enabled again and a retry succeeds.
        *lock(&r.system.key_check) =
            KeyCheck { ok: true, usage: Some(0.0), limit_remaining: Some(5.0), ..KeyCheck::default() };
        r.click("Check & save");
        r.wait_for("✓ Saved to the Keychain");
        assert_eq!(*lock(&r.system.saved_keys), [KEY]);
    }

    #[test]
    fn works_in_small_terminals() {
        let setup = without_key();
        lock(&setup.system.granted).clear();
        lock(&setup.system.inputs)[0].name = "Mikrofoni 漢字 👨\u{200d}👩 a\u{308}".repeat(3);
        let mut r = start(setup);
        for width in [1, 2, 5, 9, 20, 80] {
            for height in [1, 2, 3, 8, 24] {
                r.size = (width, height);
                r.draw();
            }
        }
        // Everything can be reached: the form scrolls to the focus.
        r.size = (80, 24);
        r.sees("Check & save");
        r.press(&["tab", "tab", "tab", "tab", "tab", "tab"]);
        r.sees("Open settings");
        r.sees("3. Then press ");
    }
}
