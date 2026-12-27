//! Pickers for models and microphones.

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span, Text};

use super::ui::{
    Binding, Canvas, Input, Reply, Widget, binding, bold, dim, draw_wrapped, is_key, modal, percent, styled,
    wrapped_height,
};
use super::widgets::{List, TextInput};
use super::{Cx, Message, Outcome, Pick, Screen};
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
        cx.spawn("models", move |mailbox| {
            let (models, source) = system.fetch_models(kind);
            mailbox.send(Message::Models(kind, models, source));
        });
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
        let note = match source {
            Source::Live => "",
            Source::Cache => " (cached list)",
            Source::StaleCache => " (offline: last saved list)",
            Source::Offline => " (offline: shortlist only)",
        };
        format!("★ = {tested} · ● = in use · prices per hour of audio or per million tokens{note}")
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
        Pick::Transcription => Kind::Stt,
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

/// Dismissed with `Outcome::Mic`.
pub struct MicPicker {
    configured: Option<String>,
    inputs: Vec<InputDevice>,
    /// Device names; the list has the system default before them.
    names: Vec<String>,
    list: List,
    /// True once the user moves the selection, so a late refresh keeps their cursor.
    moved: bool,
}

impl MicPicker {
    pub fn new(cx: &Cx) -> Self {
        let configured = cx.settings().device.filter(|s| !devices::is_default_spec(s));
        let mut picker =
            MicPicker { configured, inputs: Vec::new(), names: Vec::new(), list: List::default(), moved: false };
        picker.set_inputs(&cx.inputs, true);
        cx.refresh_inputs();
        picker
    }

    fn set_inputs(&mut self, inputs: &[InputDevice], select_configured: bool) {
        let prev = self.list.selected.checked_sub(1).and_then(|i| self.names.get(i).cloned());
        let chosen = self.configured.as_deref().and_then(|spec| devices::find(spec, inputs)).map(|d| d.id);
        let mark = |mine: bool| styled(if mine { "● " } else { "  " }, bold().fg(Color::Green));
        let system = inputs.iter().find(|d| d.is_default).map_or("none", |d| &d.name);
        let first = vec![Line::from(vec![
            mark(self.configured.is_none()),
            "System default ".into(),
            styled(format!("({system})"), dim()),
        ])];
        let devices = inputs.iter().map(|d| vec![Line::from(vec![mark(chosen == Some(d.id)), d.name.clone().into()])]);
        self.inputs = inputs.to_vec();
        self.names = inputs.iter().map(|d| d.name.clone()).collect();
        self.list.set(std::iter::once(first).chain(devices).collect());
        self.list.selected = if select_configured {
            inputs.iter().position(|d| chosen == Some(d.id)).map_or(0, |i| i + 1)
        } else {
            prev.and_then(|name| self.names.iter().position(|n| *n == name).map(|i| i + 1)).unwrap_or(0)
        };
    }
}

impl Screen for MicPicker {
    fn draw(&mut self, c: &mut Canvas, area: Rect, _cx: &Cx) {
        let hint = "Bluetooth headset mics often drop to low quality; the built-in mic is usually better.";
        let body = frame(c, area, "Choose the microphone", hint);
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
                    let name = self.list.selected.checked_sub(1).and_then(|i| self.names.get(i));
                    cx.dismiss(Outcome::Mic(name.cloned()));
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
    fn a_microphone_that_is_away_is_not_marked() {
        let mut rig = mic(Some("AirPods"));
        rig.press(&["d"]);
        rig.sees("▸   System default");
        rig.sees_not("● ");
        rig.press(&["esc"]);
        assert_eq!(rig.settings().device.as_deref(), Some("AirPods"));
        rig.press(&["d"]);
        rig.click("USB Mic");
        assert_eq!(rig.settings().device.as_deref(), Some("USB Mic"));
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
