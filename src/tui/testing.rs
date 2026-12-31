//! Running the dashboard in tests: no terminal, network, microphone or macOS, and files in a
//! temporary directory. `press` and `click` act like a user; `screen` is what they would see.

use std::any::Any;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

use super::Message;
use super::app::App;
use super::system::{MeetingControl, System};
use super::ui::{Canvas, Input, parse_key};
use crate::catalog::{self, ModelInfo, Source};
use crate::config::Config;
use crate::credentials::{KeyCheck, KeyOrigin};
use crate::devices::InputDevice;
use crate::engine::tests::{FakeMic, FakeWorld};
use crate::engine::{Event, Settings};
use crate::meeting::session::{SessionEvent, State};
use crate::permissions::{DICTATION, Permission};
use crate::update::{Check, UpdateError};
use crate::util::lock;

const PATIENCE: Duration = Duration::from_secs(5);

type OnMeeting = Box<dyn Fn(SessionEvent) + Send + Sync>;

/// A meeting recorder that does what the test says.
pub struct FakeMeeting {
    pub state: Mutex<State>,
    /// "start DEVICE", "stop", "close"
    pub calls: Mutex<Vec<String>>,
    pub on_event: Mutex<Option<OnMeeting>>,
}

impl MeetingControl for Arc<FakeMeeting> {
    fn start(&self, device: Option<&str>) -> bool {
        lock(&self.calls).push(format!("start {}", device.unwrap_or("default")));
        *lock(&self.state) = State::Starting;
        true
    }
    fn stop(&self) {
        lock(&self.calls).push("stop".into());
        *lock(&self.state) = State::Finishing;
    }
    fn discard(&self) {
        lock(&self.calls).push("discard".into());
        *lock(&self.state) = State::Finishing;
    }
    fn close(&self) {
        lock(&self.calls).push("close".into());
    }
    fn state(&self) -> State {
        *lock(&self.state)
    }
    fn level(&self) -> f32 {
        0.1
    }
}

type OnCheckKey = Box<dyn FnOnce(&str) -> KeyCheck + Send>;
type OnCheckUpdate = Box<dyn FnOnce() -> Result<Check, UpdateError> + Send>;
/// Gets the meeting's id. Runs once, in place of the canned result, and may block or panic.
type OnMeetingJob = Box<dyn FnOnce(&str) -> (bool, String) + Send>;

/// Everything is granted and works unless a test changes a field.
pub struct FakeSystem {
    pub granted: Mutex<HashSet<Permission>>,
    pub requested: Mutex<Vec<Permission>>,
    pub inputs: Mutex<Vec<InputDevice>>,
    pub on_devices: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    pub key: Mutex<Option<(String, KeyOrigin)>>,
    pub key_check: Mutex<KeyCheck>,
    pub on_check_key: Mutex<Option<OnCheckKey>>,
    pub save_error: Mutex<Option<String>>,
    pub saved_keys: Mutex<Vec<String>>,
    pub models: Mutex<(Vec<ModelInfo>, Source)>,
    pub fetched: Mutex<Vec<catalog::Kind>>,
    /// (file, whether it was shown in Finder)
    pub opened: Mutex<Vec<(PathBuf, bool)>>,
    pub open_error: Mutex<Option<String>>,
    pub update: Mutex<Result<Check, UpdateError>>,
    pub on_check_update: Mutex<Option<OnCheckUpdate>>,
    pub installed: Mutex<Result<String, UpdateError>>,
    pub meeting: Arc<FakeMeeting>,
    pub summary: Mutex<(bool, String)>,
    pub on_summarize: Mutex<Option<OnMeetingJob>>,
    pub summarized: Mutex<Vec<String>>,
    pub finalize_result: Mutex<(bool, String)>,
    pub on_finalize: Mutex<Option<OnMeetingJob>>,
    pub finalized: Mutex<Vec<String>>,
}

pub fn input_device(name: &str, is_default: bool) -> InputDevice {
    InputDevice { id: name.len() as u32, name: name.into(), channels: 1, is_default, uid: format!("uid-{name}") }
}

pub fn model(id: &str, price: &str) -> ModelInfo {
    ModelInfo {
        id: id.into(),
        name: String::new(),
        price: price.into(),
        sort_price: 1.0,
        note: String::new(),
        curated: false,
        default: false,
    }
}

impl Default for FakeSystem {
    fn default() -> Self {
        FakeSystem {
            granted: Mutex::new(DICTATION.into_iter().collect()),
            requested: Mutex::default(),
            inputs: Mutex::new(vec![input_device("MacBook Microphone", true), input_device("AirPods", false)]),
            on_devices: Mutex::default(),
            key: Mutex::new(Some(("sk-or-v1-0123456789abcdef".into(), KeyOrigin::Keychain))),
            key_check: Mutex::new(KeyCheck { ok: true, ..KeyCheck::default() }),
            on_check_key: Mutex::default(),
            save_error: Mutex::default(),
            saved_keys: Mutex::default(),
            models: Mutex::new((vec![model("acme/one", "$1.00/M"), model("acme/two", "$2.00/M")], Source::Live)),
            fetched: Mutex::default(),
            opened: Mutex::default(),
            open_error: Mutex::default(),
            update: Mutex::new(Err(UpdateError("this is a test".into()))),
            on_check_update: Mutex::default(),
            installed: Mutex::new(Ok("9.9.9".into())),
            meeting: Arc::new(FakeMeeting {
                state: Mutex::new(State::Idle),
                calls: Mutex::default(),
                on_event: Mutex::default(),
            }),
            summary: Mutex::new((true, String::new())),
            on_summarize: Mutex::default(),
            summarized: Mutex::default(),
            finalize_result: Mutex::new((true, String::new())),
            on_finalize: Mutex::default(),
            finalized: Mutex::default(),
        }
    }
}

impl System for FakeSystem {
    fn granted(&self, p: Permission) -> bool {
        lock(&self.granted).contains(&p)
    }
    fn request(&self, p: Permission) {
        lock(&self.requested).push(p);
    }
    fn host_app(&self) -> String {
        "TestTerm".into()
    }
    fn list_inputs(&self) -> Vec<InputDevice> {
        lock(&self.inputs).clone()
    }
    fn watch_inputs(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Box<dyn Any> {
        *lock(&self.on_devices) = Some(on_change);
        Box::new(())
    }
    fn api_key(&self) -> Option<(String, KeyOrigin)> {
        lock(&self.key).clone()
    }
    fn check_key(&self, key: &str) -> KeyCheck {
        let hook = lock(&self.on_check_key).take();
        if let Some(f) = hook {
            return f(key);
        }
        lock(&self.key_check).clone()
    }
    fn save_key(&self, key: &str) -> Result<(), String> {
        if let Some(e) = lock(&self.save_error).clone() {
            return Err(e);
        }
        lock(&self.saved_keys).push(key.into());
        Ok(())
    }
    fn fetch_models(&self, kind: catalog::Kind) -> (Vec<ModelInfo>, Source) {
        lock(&self.fetched).push(kind);
        lock(&self.models).clone()
    }
    fn open(&self, path: &Path, reveal: bool) -> Result<(), String> {
        lock(&self.opened).push((path.into(), reveal));
        lock(&self.open_error).clone().map_or(Ok(()), Err)
    }
    fn check_update(&self) -> Result<Check, UpdateError> {
        let hook = lock(&self.on_check_update).take();
        if let Some(f) = hook {
            return f();
        }
        lock(&self.update).clone()
    }
    fn install_update(&self, _found: &Check) -> Result<String, UpdateError> {
        lock(&self.installed).clone()
    }
    fn meeting(&self, on_event: OnMeeting) -> Box<dyn MeetingControl> {
        *lock(&self.meeting.on_event) = Some(on_event);
        Box::new(self.meeting.clone())
    }
    fn summarize(&self, meeting_id: &str) -> (bool, String) {
        lock(&self.summarized).push(meeting_id.into());
        let hook = lock(&self.on_summarize).take();
        if let Some(f) = hook {
            return f(meeting_id);
        }
        lock(&self.summary).clone()
    }
    fn finalize(&self, meeting_id: &str) -> (bool, String) {
        lock(&self.finalized).push(meeting_id.into());
        let hook = lock(&self.on_finalize).take();
        if let Some(f) = hook {
            return f(meeting_id);
        }
        lock(&self.finalize_result).clone()
    }
}

pub struct Rig {
    pub app: App,
    pub config: Config,
    pub world: Arc<FakeWorld>,
    pub mic: Arc<FakeMic>,
    pub system: Arc<FakeSystem>,
    pub size: (u16, u16),
    _dir: tempfile::TempDir,
}

/// What to start the dashboard with.
#[derive(Default)]
pub struct Setup {
    pub world: FakeWorld,
    pub mic: FakeMic,
    pub system: FakeSystem,
    pub onboarding: bool,
    /// Environment variables.
    pub env: Vec<(&'static str, &'static str)>,
}

impl Setup {
    /// Start it, after `prepare` could put files in place and change the settings.
    pub fn start(self, prepare: impl FnOnce(&Config, &mut Settings)) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test_env(dir.path(), &self.env);
        let mut settings = Settings::load(&config).unwrap();
        settings.model = "stt/model".into();
        settings.cleanup_model = "chat/model".into();
        settings.sounds = false;
        prepare(&config, &mut settings);
        let (world, mic, system) = (Arc::new(self.world), Arc::new(self.mic), Arc::new(self.system));
        let mut app = App::new(config.clone(), settings, world.clone(), system.clone(), mic.clone(), || {});
        app.start(self.onboarding);
        Rig { app, config, world, mic, system, size: (120, 40), _dir: dir }
    }
}

/// The dashboard with defaults.
pub fn dashboard() -> Rig {
    Setup::default().start(|_, _| {})
}

impl Rig {
    /// Press keys by name (see `ui::is_key`), one after the other.
    pub fn press(&mut self, keys: &[&str]) {
        for name in keys {
            let key = parse_key(name).unwrap_or_else(|| panic!("no key called {name}"));
            self.draw(); // as before every key in a terminal
            self.app.input(&Input::Key(key));
            self.app.pump();
        }
    }
    pub fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.press(&[&c.to_string()]);
        }
    }
    pub fn paste(&mut self, text: &str) {
        self.app.input(&Input::Paste(text.into()));
    }

    pub fn draw(&mut self) -> Canvas {
        let mut c = Canvas::new(Rect::new(0, 0, self.size.0, self.size.1));
        self.app.draw(&mut c);
        c
    }
    /// The screen's lines, without trailing spaces.
    pub fn lines(&mut self) -> Vec<String> {
        let c = self.draw();
        let area = c.area();
        let line = |y| {
            let (mut out, mut x) = (String::new(), 0);
            while x < area.width {
                let symbol = c.buf[(x, y)].symbol();
                out.push_str(symbol);
                x += (symbol.width() as u16).max(1);
            }
            out.trim_end().to_string()
        };
        (0..area.height).map(line).collect()
    }
    pub fn screen(&mut self) -> String {
        self.lines().join("\n")
    }
    #[track_caller]
    pub fn sees(&mut self, text: &str) {
        let screen = self.screen();
        assert!(screen.contains(text), "{text:?} is not on the screen:\n{screen}");
    }
    #[track_caller]
    pub fn sees_not(&mut self, text: &str) {
        let screen = self.screen();
        assert!(!screen.contains(text), "{text:?} is on the screen:\n{screen}");
    }

    /// Click the first place on the screen that shows `text`.
    #[track_caller]
    pub fn click(&mut self, text: &str) {
        let lines = self.lines();
        let found = lines.iter().enumerate().find_map(|(y, l)| Some((l[..l.find(text)?].width(), y)));
        let Some((x, y)) = found else { panic!("{text:?} is not on the screen:\n{}", lines.join("\n")) };
        for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
            let mouse = MouseEvent { kind, column: x as u16, row: y as u16, modifiers: KeyModifiers::NONE };
            self.app.input(&Input::Mouse(mouse));
        }
        self.app.pump();
    }

    /// As if the engine had reported this.
    pub fn engine(&mut self, event: Event) {
        self.app.send(Message::Engine(event));
        self.app.pump();
    }
    /// As if the meeting recorder had reported this, being in that state then.
    pub fn meeting(&mut self, state: State, event: SessionEvent) {
        *lock(&self.system.meeting.state) = state;
        self.app.send(Message::Meeting(event));
        self.app.pump();
    }

    /// Handle messages from other threads until `done`.
    #[track_caller]
    pub fn wait(&mut self, done: impl Fn(&mut Rig) -> bool) {
        let until = Instant::now() + PATIENCE;
        loop {
            self.app.pump();
            self.app.next_wake(); // plans the next frame, as in a terminal
            self.app.tick();
            if done(self) {
                return;
            }
            assert!(Instant::now() < until, "waited in vain; the screen:\n{}", self.screen());
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    #[track_caller]
    pub fn wait_for(&mut self, text: &str) {
        self.wait(|r| r.screen().contains(text));
    }

    /// The config file's own value of a key, as TOML.
    pub fn saved(&self, key: &str) -> Option<String> {
        self.config.load().unwrap().get(key).map(|v| v.to_string())
    }
    /// The settings in use.
    pub fn settings(&self) -> Settings {
        self.app.settings()
    }
}
