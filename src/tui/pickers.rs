//! Pickers for models and microphones.

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span, Text};

use super::ui::{
    Binding, Canvas, Input, Reply, Severity, Toast, Widget, binding, bold, dim, draw_wrapped, is_key, modal, percent,
    styled, wrapped_height,
};
use super::widgets::{List, TextInput};
use super::{Cx, Mailbox, Message, Outcome, Pick, Screen};
use crate::catalog::{self, Kind, ModelInfo, Source};
use crate::devices::{self, InputDevice};

/// Rows a long list shows besides the curated models and the one in use.
const OTHERS: usize = 30;
/// Rows a search shows at most.
const MOST: usize = 200;

/// The box both pickers are in: the title and the hint; returns what is left under them.
fn frame(c: &mut Canvas, area: Rect, title: &str, hint: &str) -> Rect {
    let height = percent(area.height, 80).max(14);
    let inside = modal(c, area, 96, height, Line::from(title));
    let hint = Text::styled(hint, dim());
    let lines = wrapped_height(&hint, inside.width).min(inside.height.saturating_sub(4));
    draw_wrapped(c, Rect { height: lines, ..inside }, &hint);
    let used = lines + u16::from(lines > 0 && inside.height >= 10);
    Rect { y: inside.y + used, height: inside.height - used, ..inside }
}

fn close_binding() -> Vec<Binding> {
    vec![binding("esc", "Cancel")]
}

/// The shortlist alone, for when no list could be loaded.
fn offline_models(kind: Kind) -> Message {
    let default = match kind {
        Kind::Stt => crate::DEFAULT_MODEL,
        Kind::Cleanup => crate::cleanup::DEFAULT_CLEANUP_MODEL,
    };
    let info = |&(id, note): &(&str, &str)| ModelInfo {
        id: id.into(),
        name: String::new(),
        price: "?".into(),
        sort_price: f64::INFINITY,
        note: note.into(),
        curated: true,
        default: id == default,
    };
    Message::Models(kind, catalog::curated(kind).iter().map(info).collect(), Source::Offline)
}

/// Sends the shortlist if loading stopped unexpectedly (a panic), so the picker isn't stuck loading.
struct Unfinished<'a>(Option<(Kind, &'a Mailbox)>);

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if let Some((kind, mailbox)) = self.0.take() {
            let said = "could not load the models: stopped unexpectedly";
            mailbox.send(Message::Notify(Toast::new(Severity::Error, said, 8.0)));
            mailbox.send(offline_models(kind));
        }
    }
}

fn load_models(mailbox: &Mailbox, kind: Kind, fetch: impl FnOnce() -> (Vec<ModelInfo>, Source)) {
    let mut guard = Unfinished(Some((kind, mailbox)));
    let (models, source) = fetch();
    guard.0 = None;
    mailbox.send(Message::Models(kind, models, source));
}

/// Curated models first, then every OpenRouter model; type to search. Dismissed with
/// `Outcome::Model`.
pub struct ModelPicker {
    pick: Pick,
    current: Option<String>,
    /// The text of the first choice that stands for no model of its own.
    follow: Option<String>,
    models: Vec<ModelInfo>,
    /// Where the list came from; None while it loads.
    source: Option<Source>,
    /// The model of each row, None for the follow entry.
    rows: Vec<Option<String>>,
    search: TextInput,
    list: List,
}

impl ModelPicker {
    /// With `follow` (a text), the first choice is no model of its own: `Outcome::Model(pick, None)`.
    pub fn new(cx: &Cx, pick: Pick, current: Option<&str>, follow: Option<String>) -> Self {
        let kind = kind_of(pick);
        let system = cx.system.clone();
        if !cx.spawn("models", move |mailbox| load_models(mailbox, kind, || system.fetch_models(kind))) {
            cx.mailbox.send(offline_models(kind));
        }
        ModelPicker {
            pick,
            current: current.map(String::from),
            follow,
            models: Vec::new(),
            source: None,
            rows: Vec::new(),
            search: TextInput::new("", "type to search every model…"),
            list: List::default(),
        }
    }

    fn title(&self) -> &'static str {
        match self.pick {
            Pick::Transcription => "Choose the transcription model",
            Pick::MeetingTranscription => "Choose the meeting transcription model",
            Pick::Cleanup | Pick::MeetingCleanup => "Choose the cleanup model",
            Pick::MeetingSummary => "Choose the summary model",
        }
    }

    fn hint(&self) -> String {
        let Some(source) = self.source else { return "loading models from OpenRouter…".into() };
        let tested = match self.pick {
            Pick::MeetingSummary => "tested by us for cleanup, not for the summary",
            _ => "tested by us",
        };
        let price = match self.pick {
            Pick::MeetingTranscription => "prices per hour · meetings need a diarizing model",
            _ => "prices per hour of audio or per million tokens",
        };
        let note = match source {
            Source::Live => "",
            Source::Cache => " (cached list)",
            Source::StaleCache => " (offline: last saved list)",
            Source::Offline => " (offline: shortlist only)",
        };
        format!("★ = {tested} · ● = in use · {price}{note}")
    }

    fn in_use(&self, m: &ModelInfo) -> bool {
        self.current.as_deref() == Some(&m.id)
    }

    fn label(&self, m: &ModelInfo) -> Line<'static> {
        let in_use = bold().fg(Color::Green);
        let mark = if self.in_use(m) {
            styled("● ", in_use)
        } else if m.curated {
            styled("★ ", Style::new().fg(Color::Yellow))
        } else {
            Span::raw("  ")
        };
        let note = [if m.default { "default" } else { "" }, &m.note];
        let note = note.into_iter().filter(|n| !n.is_empty()).collect::<Vec<_>>().join(", ");
        let id = styled(m.id.clone(), if m.curated { bold() } else { Style::new() });
        let price = styled(m.price.clone(), Style::new().fg(Color::Cyan));
        let mut spans = vec![mark, id, "  ".into(), price];
        if !note.is_empty() {
            spans.push(styled(format!("  {note}"), dim()));
        }
        Line::from(spans)
    }

    /// Fill the list with what matches the search.
    fn show(&mut self) {
        if self.models.is_empty() {
            return;
        }
        let query = self.search.value.trim();
        let shown: Vec<ModelInfo> = if query.is_empty() {
            let first = |m: &&ModelInfo| m.curated || self.in_use(m);
            let others = self.models.iter().filter(|m| !first(m)).take(OTHERS);
            self.models.iter().filter(first).chain(others).cloned().collect()
        } else {
            catalog::search(&self.models, query)
        };
        let shown = &shown[..shown.len().min(MOST)];
        let mut ids: Vec<Option<String>> = shown.iter().map(|m| Some(m.id.clone())).collect();
        let mut rows: Vec<Vec<Line>> = shown.iter().map(|m| vec![self.label(m)]).collect();
        if let Some(follow) = self.follow.as_ref().filter(|_| query.is_empty()) {
            let mark = if self.current.is_some() { "  " } else { "● " };
            ids.insert(0, None);
            rows.insert(0, vec![Line::from(vec![styled(mark, bold().fg(Color::Green)), follow.clone().into()])]);
        }
        // Start on the model in use, so Enter keeps it instead of picking row 0.
        let current = self.current.as_ref().filter(|_| query.is_empty());
        let selected = current.and_then(|c| ids.iter().position(|id| id.as_ref() == Some(c)));
        self.rows = ids;
        self.list.set(rows);
        self.list.selected = selected.unwrap_or(0);
    }

    fn choose(&self, cx: &mut Cx) {
        if let Some(model) = self.rows.get(self.list.selected) {
            cx.dismiss(Outcome::Model(self.pick, model.clone()));
        }
    }
}

fn kind_of(pick: Pick) -> Kind {
    match pick {
        Pick::Transcription | Pick::MeetingTranscription => Kind::Stt,
        Pick::Cleanup | Pick::MeetingCleanup | Pick::MeetingSummary => Kind::Cleanup,
    }
}

impl Screen for ModelPicker {
    fn draw(&mut self, c: &mut Canvas, area: Rect, _cx: &Cx) {
        let body = frame(c, area, self.title(), &self.hint());
        let search = Rect { height: body.height.min(1), ..body };
        let used = (search.height + u16::from(body.height >= 6)).min(body.height);
        let list = Rect { y: body.y + used, height: body.height - used, ..body };
        self.list.draw(c, list, true);
        self.search.draw(c, search, true);
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        match input {
            Input::Key(key) if is_key(key, "esc") => cx.close(),
            Input::Key(key) if is_key(key, "enter") => self.choose(cx),
            Input::Key(key) if ["up", "down", "pageup", "pagedown"].iter().any(|k| is_key(key, k)) => {
                self.list.input(input);
            }
            Input::Mouse(_) => {
                if self.list.input(input) == Reply::Activated {
                    self.choose(cx);
                } else {
                    self.search.input(input);
                }
            }
            _ => {
                if self.search.input(input) == Reply::Changed {
                    self.show();
                }
            }
        }
    }

    fn message(&mut self, message: &Message, _cx: &mut Cx) {
        // Lists of the other kind, and late ones from a picker closed before, are not for us.
        let Message::Models(kind, models, source) = message else { return };
        if *kind != kind_of(self.pick) || self.source.is_some() {
            return;
        }
        self.source = Some(*source);
        self.models = catalog::shortlist_first(*kind, models.clone(), self.current.as_deref());
        self.show();
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        close_binding()
    }
}

#[derive(Clone, PartialEq, Eq)]
enum MicChoice {
    /// Configured device that isn't currently connected; activating it keeps the saved setting.
    Missing(String),
    /// System default input (`Outcome::Mic(None)`).
    Default,
    /// A connected input device (`Outcome::Mic(Some(name))`).
    Device(String),
}

/// The row to select when the devices have changed.
///
/// - `configured`: the choice the saved setting stands for now.
/// - `selected`: the choice the user's cursor was on; None if they haven't moved it.
/// - `was_configured`: whether that was the configured microphone, connected until now.
fn next_selection(
    choices: &[MicChoice],
    configured: &MicChoice,
    selected: Option<&MicChoice>,
    was_configured: bool,
) -> usize {
    let row = |wanted: &MicChoice| choices.iter().position(|c| c == wanted);
    let kept = match selected {
        // Follow the setting, also when its microphone is connected again.
        None | Some(MicChoice::Missing(_)) => row(configured),
        Some(MicChoice::Default) => None,
        Some(device) => row(device).or_else(|| {
            // Unplugged. The configured one still has a row, as "not connected".
            let missing = was_configured && matches!(configured, MicChoice::Missing(_));
            row(configured).filter(|_| missing)
        }),
    };
    kept.or_else(|| row(&MicChoice::Default)).unwrap_or(0)
}

/// Dismissed with `Outcome::Mic`.
pub struct MicPicker {
    configured: Option<String>,
    inputs: Vec<InputDevice>,
    choices: Vec<MicChoice>,
    list: List,
    /// True once the user moves the selection, so a late refresh keeps their cursor.
    moved: bool,
}

impl MicPicker {
    pub fn new(cx: &Cx) -> Self {
        let configured = cx.settings().device.filter(|s| !devices::is_default_spec(s));
        let mut picker =
            MicPicker { configured, inputs: Vec::new(), choices: Vec::new(), list: List::default(), moved: false };
        picker.set_inputs(&cx.inputs, true);
        cx.refresh_inputs();
        picker
    }

    fn disconnected(&self) -> Option<&str> {
        match self.choices.first() {
            Some(MicChoice::Missing(spec)) => Some(spec),
            _ => None,
        }
    }

    /// Show these devices. The cursor goes to the configured one with `select_configured`, else it
    /// stays on what it was on, if that is still there.
    fn set_inputs(&mut self, inputs: &[InputDevice], select_configured: bool) {
        let spec = self.configured.as_deref();
        let find = |inputs| spec.and_then(|spec| devices::find(spec, inputs));
        let chosen = find(inputs);
        let configured = match (spec, chosen) {
            (None, _) => MicChoice::Default,
            (Some(_), Some(d)) => MicChoice::Device(d.name.clone()),
            (Some(spec), None) => MicChoice::Missing(spec.to_string()),
        };
        let selected = self.choices.get(self.list.selected).filter(|_| !select_configured).cloned();
        let was_configured = find(&self.inputs).is_some_and(|d| selected == Some(MicChoice::Device(d.name.clone())));
        let missing = spec.filter(|_| chosen.is_none());

        let mark = |mine: bool| styled(if mine { "● " } else { "  " }, bold().fg(Color::Green));
        let system = inputs.iter().find(|d| d.is_default).map_or("none", |d| &d.name);

        let mut choices = Vec::with_capacity(inputs.len() + 1 + usize::from(missing.is_some()));
        let mut rows = Vec::with_capacity(choices.capacity());

        if let Some(spec) = missing {
            choices.push(MicChoice::Missing(spec.to_string()));
            rows.push(vec![Line::from(vec![
                styled("● ", bold().fg(Color::Yellow)),
                spec.to_string().into(),
                styled("  (not connected)", dim()),
            ])]);
        }

        let mut default_spans =
            vec![mark(self.configured.is_none()), "System default ".into(), styled(format!("({system})"), dim())];
        if missing.is_some() {
            default_spans.push(styled("  · in use", dim()));
        }
        choices.push(MicChoice::Default);
        rows.push(vec![Line::from(default_spans)]);

        for d in inputs {
            choices.push(MicChoice::Device(d.name.clone()));
            rows.push(vec![Line::from(vec![mark(chosen.is_some_and(|c| c.id == d.id)), d.name.clone().into()])]);
        }

        self.list.set(rows);
        self.list.selected = next_selection(&choices, &configured, selected.as_ref(), was_configured);
        self.inputs = inputs.to_vec();
        self.choices = choices;
    }
}

impl Screen for MicPicker {
    fn draw(&mut self, c: &mut Canvas, area: Rect, _cx: &Cx) {
        let hint = match self.disconnected() {
            Some(spec) => {
                format!("Using system default while '{spec}' is disconnected; it switches back when reconnected.")
            }
            None => "Bluetooth headset mics often drop to low quality; the built-in mic is usually better.".into(),
        };
        let body = frame(c, area, "Choose the microphone", &hint);
        self.list.draw(c, body, true);
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        match input {
            Input::Key(key) if is_key(key, "esc") => cx.close(),
            _ => {
                let before = self.list.selected;
                let reply = self.list.input(input);
                if self.list.selected != before {
                    self.moved = true;
                }
                if reply == Reply::Activated {
                    match self.choices.get(self.list.selected) {
                        Some(MicChoice::Missing(_)) => cx.close(),
                        Some(MicChoice::Default) => cx.dismiss(Outcome::Mic(None)),
                        Some(MicChoice::Device(name)) => cx.dismiss(Outcome::Mic(Some(name.clone()))),
                        None => {}
                    }
                }
            }
        }
    }

    fn message(&mut self, message: &Message, _cx: &mut Cx) {
        if let Message::Inputs(_, inputs) = message
            && *inputs != self.inputs
        {
            self.set_inputs(inputs, !self.moved);
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        close_binding()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};

    use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

    use super::super::testing::{FakeSystem, Rig, Setup, dashboard, input_device, model};
    use super::*;
    use crate::util::lock;

    fn curated(id: &str) -> ModelInfo {
        ModelInfo { curated: true, ..model(id, "$0.10/h") }
    }

    fn with_models(models: Vec<ModelInfo>, source: Source) -> Rig {
        let system = FakeSystem { models: (models, source).into(), ..FakeSystem::default() };
        Setup { system, ..Setup::default() }.start(|_, _| {})
    }

    fn stt() -> Vec<ModelInfo> {
        vec![
            ModelInfo { default: true, ..curated("microsoft/mai-transcribe-2.5") },
            curated("elevenlabs/scribe-v3"),
            ModelInfo { note: "small".into(), ..model("qwen/qwen3-asr-0.6b", "$0.01/h") },
        ]
    }

    fn open(rig: &mut Rig, key: &str) {
        rig.press(&[key]);
        rig.wait_for("in use");
    }

    #[test]
    fn shortlist_notes_fit_in_80_columns() {
        for (kind, key, price) in [(Kind::Stt, "m", "$0.10/h"), (Kind::Cleanup, "C", "$0.10 in / $0.50 out per M")] {
            let models = catalog::curated(kind)
                .iter()
                .enumerate()
                .map(|(i, &(id, note))| ModelInfo {
                    curated: true,
                    default: i == 0,
                    note: note.into(),
                    ..model(id, price)
                })
                .collect();
            let mut rig = with_models(models, Source::Live);
            rig.size = (80, 24);
            open(&mut rig, key);
            for &(_, note) in catalog::curated(kind) {
                rig.sees(note);
            }
        }
    }

    #[test]
    fn typing_searches_and_enter_chooses() {
        let mut rig = with_models(stt(), Source::Live);
        open(&mut rig, "m");
        rig.sees("Choose the transcription model");
        rig.sees("★ = tested by us · ● = in use");
        rig.sees_not("(cached list)");
        rig.sees("★ microsoft/mai-transcribe-2.5  $0.10/h  default");
        rig.type_text("qwen");
        rig.sees_not("scribe-v3");
        rig.press(&["enter"]);
        rig.sees_not("Choose the transcription model");
        assert_eq!(rig.settings().model, "qwen/qwen3-asr-0.6b");
        assert_eq!(rig.saved("model").unwrap(), "\"qwen/qwen3-asr-0.6b\"");
        assert_eq!(lock(&rig.system.fetched).as_slice(), [Kind::Stt]);
    }

    #[test]
    fn arrows_move_esc_cancels_and_enter_keeps_the_model_in_use() {
        let mut rig = with_models(stt(), Source::Cache);
        rig.press(&["m", "esc"]);
        rig.sees_not("Choose the");
        assert_eq!(rig.saved("model"), None);
        open(&mut rig, "m");
        rig.sees("(cached list)");
        rig.press(&["down", "enter"]);
        assert_eq!(rig.settings().model, "elevenlabs/scribe-v3");
        // It starts on the one in use now.
        open(&mut rig, "m");
        rig.sees("▸ ● elevenlabs/scribe-v3");
        rig.press(&["enter"]);
        assert_eq!(rig.settings().model, "elevenlabs/scribe-v3");
    }

    #[test]
    fn enter_on_no_match_does_nothing_and_clicks_choose() {
        let mut rig = with_models(stt(), Source::Offline);
        open(&mut rig, "m");
        rig.sees("(offline:");
        rig.type_text("zzz");
        rig.press(&["enter"]);
        rig.sees("Choose the transcription model");
        rig.press(&["backspace", "backspace", "backspace"]);
        rig.click("scribe-v3");
        assert_eq!(rig.settings().model, "elevenlabs/scribe-v3");
    }

    #[test]
    fn a_panic_while_loading_leaves_the_shortlist() {
        for (kind, key) in [(Kind::Stt, "m"), (Kind::Cleanup, "C")] {
            let mut rig = with_models(stt(), Source::Live);
            let system = rig.system.clone();
            let _hangs = lock(&system.models); // so that only the panicking load answers
            rig.press(&[key]);
            rig.sees("loading models from OpenRouter…");

            let (tx, rx) = mpsc::channel();
            let mailbox = Mailbox { tx, wake: Arc::new(|| {}) };
            let load = std::panic::AssertUnwindSafe(|| load_models(&mailbox, kind, || panic!("on purpose")));
            assert!(std::panic::catch_unwind(load).is_err());
            rx.try_iter().for_each(|message| rig.app.send(message));
            rig.app.pump();
            rig.sees_not("loading models");
            rig.sees("(offline:");
            rig.sees("could not load the models: stopped unexpectedly");
            let models = catalog::curated(kind);
            rig.sees(&format!("★ {}  ?  default, {}", models[0].0, models[0].1));
            rig.press(&["down", "enter"]);
            let s = rig.settings();
            assert_eq!(if kind == Kind::Stt { s.model } else { s.cleanup_model }, models[1].0);
        }
    }

    #[test]
    fn a_load_that_works_says_nothing_else() {
        let (tx, rx) = mpsc::channel();
        let mailbox = Mailbox { tx, wake: Arc::new(|| {}) };
        load_models(&mailbox, Kind::Stt, || (stt(), Source::Live));
        let sent: Vec<Message> = rx.try_iter().collect();
        assert!(matches!(&sent[..], [Message::Models(Kind::Stt, models, Source::Live)] if *models == stt()));
    }

    #[test]
    fn cleanup_models_and_the_note_when_cleanup_is_off() {
        let mut rig = with_models(vec![curated("google/gemini-4-hydrogen")], Source::StaleCache);
        rig.press(&["C"]);
        rig.wait_for("(offline:");
        rig.sees("Choose the cleanup model");
        rig.type_text("hydrogen");
        rig.press(&["enter"]);
        assert_eq!(rig.settings().cleanup_model, "google/gemini-4-hydrogen");
        rig.sees("(cleanup is off —"); // the toast wraps after this
        assert_eq!(lock(&rig.system.fetched).as_slice(), [Kind::Cleanup]);
    }

    #[test]
    fn shows_a_limited_list_until_searched_and_scrolls_with_the_wheel() {
        let many = (0..300).map(|i| model(&format!("acme/m{i:03}"), "$1/M")).collect();
        let mut rig = with_models(many, Source::Live);
        open(&mut rig, "m");
        rig.press(&["pagedown", "pagedown", "pagedown"]);
        rig.sees("acme/m029");
        rig.sees_not("acme/m030");
        let wheel = MouseEvent { kind: MouseEventKind::ScrollUp, column: 40, row: 20, modifiers: KeyModifiers::NONE };
        rig.app.input(&Input::Mouse(wheel));
        rig.sees("▸   acme/m028");
        rig.type_text("m299");
        rig.press(&["enter"]);
        assert_eq!(rig.settings().model, "acme/m299");
    }

    #[test]
    fn any_size_and_unicode() {
        let mut rig = with_models(vec![curated("ääni/漢字漢字漢字漢字漢字-👨‍👩‍👧")], Source::Live);
        open(&mut rig, "m");
        rig.type_text("ää");
        for size in [(80, 24), (30, 8), (7, 3), (1, 1)] {
            rig.size = size;
            rig.draw();
        }
        rig.size = (80, 24);
        rig.sees("ääni/漢字");
    }

    fn mic(configured: Option<&str>) -> Rig {
        let inputs = vec![input_device("MacBook Air Microphone", true), input_device("USB Mic", false)];
        let system = FakeSystem { inputs: inputs.into(), ..FakeSystem::default() };
        let device = configured.map(String::from);
        Setup { system, ..Setup::default() }.start(|_, s| s.device = device)
    }

    #[test]
    fn a_named_microphone_then_the_system_default() {
        let mut rig = mic(None);
        rig.press(&["d"]);
        rig.sees("Choose the microphone");
        rig.sees("▸ ● System default (MacBook Air Microphone)");
        rig.press(&["down", "down", "enter"]);
        assert_eq!(rig.settings().device.as_deref(), Some("USB Mic"));
        assert_eq!(rig.saved("device").unwrap(), "\"USB Mic\"");
        rig.press(&["d"]);
        rig.sees("▸ ● USB Mic");
        rig.press(&["up", "up", "enter"]);
        assert_eq!(rig.settings().device, None);
        assert_eq!(rig.saved("device").unwrap(), "\"default\"");
    }

    #[test]
    fn a_microphone_that_is_away_is_kept_on_enter_and_tracks_reconnection() {
        let mut rig = mic(Some("AirPods"));
        rig.size = (80, 24);
        rig.press(&["d"]);
        rig.sees("▸ ● AirPods  (not connected)");
        rig.sees("    System default (MacBook Air Microphone)  · in use");
        rig.sees("Using system default while 'AirPods' is disconnected");

        // Enter on the disconnected row keeps the configured mic without overwriting config.
        rig.press(&["enter"]);
        rig.sees_not("Choose the microphone");
        assert_eq!(rig.settings().device.as_deref(), Some("AirPods"));
        assert_eq!(rig.saved("device"), None);

        // Re-open, move to System default, then hot-plug AirPods: focus stays on System default.
        rig.press(&["d", "down"]);
        rig.sees("▸   System default (MacBook Air Microphone)  · in use");
        let with_airpods = vec![
            input_device("MacBook Air Microphone", true),
            input_device("USB Mic", false),
            input_device("AirPods", false),
        ];
        *lock(&rig.system.inputs) = with_airpods.clone();
        rig.app.send(Message::Inputs(99, with_airpods));
        rig.app.pump();
        rig.sees("▸   System default (MacBook Air Microphone)");
        rig.sees("  ● AirPods");
        rig.sees_not("(not connected)");

        // Choosing System default explicitly switches away from AirPods.
        rig.press(&["enter"]);
        assert_eq!(rig.settings().device, None);
        assert_eq!(rig.saved("device").as_deref(), Some("\"default\""));

        // Re-test with AirPods disconnected: clicking USB Mic switches cleanly, and reconnecting
        // before moving keeps AirPods focused.
        let mut rig = mic(Some("AirPods"));
        rig.press(&["d"]);
        let with_airpods = vec![
            input_device("MacBook Air Microphone", true),
            input_device("USB Mic", false),
            input_device("AirPods", false),
        ];
        rig.app.send(Message::Inputs(99, with_airpods));
        rig.app.pump();
        rig.sees("▸ ● AirPods");
        rig.click("USB Mic");
        assert_eq!(rig.settings().device.as_deref(), Some("USB Mic"));
    }

    #[test]
    fn the_cursor_keeps_its_microphone_when_devices_change() {
        let device = |name: &str| MicChoice::Device(name.into());
        let missing = || MicChoice::Missing("AirPods".into());
        let here = [MicChoice::Default, device("Built-in"), device("AirPods")];
        let away = [missing(), MicChoice::Default, device("Built-in")];
        for (choices, configured, selected, was_configured, row, why) in [
            (&here, device("AirPods"), None, false, 2, "not moved: the configured one"),
            (&away, missing(), None, false, 0, "not moved: the configured one, though away"),
            (&here, MicChoice::Default, None, false, 0, "not moved: nothing configured"),
            (&here, device("AirPods"), Some(missing()), false, 2, "connected again"),
            (&away, missing(), Some(missing()), false, 0, "still away"),
            (&away, missing(), Some(MicChoice::Default), false, 1, "the default stays"),
            (&away, missing(), Some(device("Built-in")), false, 2, "a device that is still there"),
            (&away, missing(), Some(device("AirPods")), true, 0, "the configured one went away"),
            (&away, missing(), Some(device("USB Mic")), false, 1, "another one went away"),
            (&here, device("Built-in"), Some(device("USB Mic")), true, 0, "the setting now means another device"),
        ] {
            assert_eq!(next_selection(choices, &configured, selected.as_ref(), was_configured), row, "{why}");
        }
    }

    #[test]
    fn unplugging_the_selected_microphone_keeps_the_cursor_only_on_the_configured_one() {
        let builtin = input_device("MacBook Air Microphone", true);
        for (keys, row) in [
            (["up", "down"], "▸ ● USB Mic  (not connected)"), // moved, and back on it
            (["up", "up"], "▸   System default"),
        ] {
            let mut rig = mic(Some("USB Mic"));
            rig.press(&["d"]);
            rig.press(&keys);
            rig.app.send(Message::Inputs(99, vec![builtin.clone()]));
            rig.app.pump();
            rig.sees(row);
        }
    }

    #[test]
    fn no_microphone_while_recording() {
        let mut rig = dashboard();
        let hotkey = lock(&rig.world.hotkey).as_ref().map(|h| h.1.clone()).unwrap();
        hotkey();
        rig.wait_for("esc discards");
        rig.press(&["d"]);
        rig.sees("Stop recording before changing the microphone");
        rig.sees_not("Choose the microphone");
    }
}
