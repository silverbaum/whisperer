//! Settings for meetings, opened from the settings screen. Dismissed with `Outcome::MeetingSettings`.
//! Not part of the dictation engine's Settings: the meeting process reads config.toml itself.

use ratatui::layout::{Constraint, Rect};
use ratatui::text::{Line, Text};

use super::pickers::ModelPicker;
use super::settings::typed;
use super::ui::{
    Binding, Canvas, Form, Input, Reply, Row, Severity, Toast, binding, dim, field, is_key, modal, row, text,
    widget_cell,
};
use super::widgets::{Button, Switch, TextInput};
use super::{Cx, Message, Outcome, Pick, Screen};
use crate::config::{DEFAULT_MEETING_SUMMARY_MODEL, Value};

const CLEANUP: &str = "meeting_cleanup";
const MODELS: [&str; 2] = ["meeting_cleanup_model", "meeting_summary_model"];
const PICKS: [Pick; 2] = [Pick::MeetingCleanup, Pick::MeetingSummary];
const INSTRUCTIONS: &str = "meeting_summary_instructions";
const HELP: &str = "To name speakers: h, open a meeting, then s.\nChanges apply from the next meeting.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Cleanup,
    /// An index into `MODELS`.
    Model(usize),
    Instructions,
    Cancel,
    Save,
}

struct Widgets {
    cleanup: Switch,
    buttons: [Button; 2],
    instructions: TextInput,
    cancel: Button,
    save: Button,
}

impl Widgets {
    fn rows(&mut self) -> Vec<Row<'_, Id>> {
        let cancel = widget_cell(Constraint::Length(self.cancel.width()), Id::Cancel, &mut self.cancel);
        let save = widget_cell(Constraint::Length(self.save.width()), Id::Save, &mut self.save);
        let [cleanup_model, summary_model] = &mut self.buttons;
        vec![
            field("Clean up transcript", Id::Cleanup, &mut self.cleanup),
            field("Cleanup model", Id::Model(0), cleanup_model),
            field("Summary model", Id::Model(1), summary_model),
            field("Summary instructions", Id::Instructions, &mut self.instructions),
            text(Text::styled(HELP, dim())).gap(1),
            row(vec![cancel, save]).right().gap(1),
        ]
    }
}

pub struct MeetingSettingsScreen {
    form: Form<Id>,
    w: Widgets,
    /// What was in effect when this was opened.
    cleanup: bool,
    old_models: [Option<String>; 2],
    instructions: Option<String>,
    models: [Option<String>; 2],
}

impl MeetingSettingsScreen {
    pub fn new(cx: &Cx) -> Self {
        let mut problem = None;
        let cleanup = cx.config.bool(CLEANUP).unwrap_or_else(|e| {
            problem = Some(e);
            true
        });
        let mut read = |key| {
            cx.config.str(key).unwrap_or_else(|e| {
                problem = Some(e);
                None
            })
        };
        let mut models = MODELS.map(&mut read);
        // The default is no setting of its own.
        models[1] = models[1].take().filter(|m| m != DEFAULT_MEETING_SUMMARY_MODEL);
        let instructions = read(INSTRUCTIONS);
        if let Some(e) = problem {
            cx.mailbox.send(Message::Notify(Toast::new(Severity::Error, e.0, 10.0)));
        }
        let w = Widgets {
            cleanup: Switch::new(cleanup),
            buttons: Default::default(),
            instructions: TextInput::new(
                instructions.as_deref().unwrap_or_default(),
                "extra rule, e.g. list decisions first",
            ),
            cancel: Button::new("Cancel"),
            save: Button::primary("Save"),
        };
        let old_models = models.clone();
        MeetingSettingsScreen { form: Form::new(Id::Cleanup), w, cleanup, old_models, instructions, models }
    }

    /// What each model falls back to when it has no setting of its own.
    fn follow(i: usize, cx: &Cx) -> String {
        match i {
            0 => format!("same as dictation ({})", cx.settings().cleanup_model),
            _ => format!("default ({DEFAULT_MEETING_SUMMARY_MODEL})"),
        }
    }

    fn sync(&mut self, cx: &Cx) {
        for (i, button) in self.w.buttons.iter_mut().enumerate() {
            button.label = self.models[i].clone().unwrap_or_else(|| Self::follow(i, cx));
        }
    }

    fn pick(&self, i: usize, cx: &mut Cx) {
        let mut follow = Self::follow(i, cx);
        if let Some(first) = follow.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        let picker = ModelPicker::new(cx, PICKS[i], self.models[i].as_deref(), Some(follow));
        cx.push(picker);
    }

    fn save(&self, cx: &mut Cx) {
        let mut changes = Vec::new();
        if self.w.cleanup.on != self.cleanup {
            changes.push((CLEANUP, Some(Value::Bool(self.w.cleanup.on))));
        }
        for ((key, new), old) in MODELS.into_iter().zip(&self.models).zip(&self.old_models) {
            if new != old {
                changes.push((key, new.clone().map(Value::Str)));
            }
        }
        let instructions = typed(&self.w.instructions, self.instructions.as_deref());
        if instructions != self.instructions {
            changes.push((INSTRUCTIONS, instructions.map(Value::Str)));
        }
        if changes.is_empty() {
            cx.close();
        } else {
            cx.dismiss(Outcome::MeetingSettings(changes));
        }
    }
}

impl Screen for MeetingSettingsScreen {
    fn draw(&mut self, c: &mut Canvas, area: Rect, cx: &Cx) {
        self.sync(cx);
        let width = area.width.min(78);
        let height = self.form.height(width.saturating_sub(4), &self.w.rows()).saturating_add(2);
        let inside = modal(c, area, width, height, Line::from("Meeting settings"));
        self.form.draw(c, inside, self.w.rows());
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
        match self.form.input(input, self.w.rows()) {
            Some((Id::Instructions, Reply::Activated)) => self.form.focus_next(self.w.rows()),
            Some((Id::Model(i), Reply::Activated)) => self.pick(i, cx),
            Some((Id::Cancel, Reply::Activated)) => cx.close(),
            Some((Id::Save, Reply::Activated)) => self.save(cx),
            _ => {}
        }
    }

    fn outcome(&mut self, outcome: &Outcome, _cx: &mut Cx) {
        let Outcome::Model(pick, model) = outcome else { return };
        if let Some(i) = PICKS.iter().position(|p| p == pick) {
            self.models[i].clone_from(model);
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![binding("esc", "Cancel"), binding("ctrl+s", "Save")]
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeSystem, Rig, Setup, model};
    use super::*;
    use crate::catalog::Source;

    const HYDROGEN: &str = "google/gemini-4-hydrogen";

    fn open(prepare: impl FnOnce(&crate::config::Config)) -> Rig {
        let models = vec![model("openai/gpt-6-luna", "$1/M"), model(HYDROGEN, "$2/M")];
        let system = FakeSystem { models: (models, Source::Live).into(), ..FakeSystem::default() };
        let mut rig = Setup { system, ..Setup::default() }.start(|config, _| prepare(config));
        rig.press(&["s"]);
        rig.size = (120, 60);
        rig.click("cleanup and summary");
        rig.sees("Meeting settings");
        rig
    }

    #[test]
    fn only_changed_keys_are_saved() {
        let mut rig = open(|_| {});
        rig.sees("● on");
        rig.sees("same as dictation (chat/model)");
        rig.sees("default (anthropic/claude-sonnet-5.6)");
        rig.press(&["space", "ctrl+s"]);
        assert_eq!(rig.saved("meeting_cleanup").unwrap(), "false");
        assert_eq!(rig.saved("meeting_summary_model"), None);
        rig.sees("Meeting settings saved");
        rig.sees("Changes are saved to config.toml."); // back on Settings
    }

    #[test]
    fn nothing_changed_just_closes() {
        let mut rig = open(|c| {
            c.set_value("meeting_summary_model", Some(&Value::Str(DEFAULT_MEETING_SUMMARY_MODEL.into()))).unwrap();
            c.set_value(INSTRUCTIONS, Some(&Value::Str("lyhyesti ".into()))).unwrap();
        });
        rig.press(&["ctrl+s"]);
        rig.sees_not("Meeting settings");
        assert_eq!(rig.saved(INSTRUCTIONS).unwrap(), "\"lyhyesti \"");
    }

    #[test]
    fn models_are_picked_and_saved_with_the_instructions() {
        let mut rig = open(|_| {});
        rig.click("default (anthropic");
        rig.wait_for("in use");
        rig.sees("Choose the summary model");
        rig.sees("tested by us for cleanup, not for the summary");
        rig.sees("● Default (anthropic/claude-sonnet-5.6)");
        rig.type_text("hydrogen");
        rig.press(&["enter"]);
        rig.sees(HYDROGEN);
        assert_eq!(rig.saved("meeting_summary_model"), None, "not before Save");
        rig.press(&["tab"]);
        rig.type_text("päätökset ensin");
        rig.press(&["enter"]);
        rig.click("Save");
        assert_eq!(rig.saved("meeting_summary_model").unwrap(), format!("\"{HYDROGEN}\""));
        assert_eq!(rig.saved(INSTRUCTIONS).unwrap(), "\"päätökset ensin\"");
        assert_eq!(rig.saved("meeting_cleanup_model"), None);
    }

    #[test]
    fn the_cleanup_model_can_follow_dictation_again() {
        let mut rig = open(|c| c.set_value("meeting_cleanup_model", Some(&Value::Str(HYDROGEN.into()))).unwrap());
        rig.press(&["tab", "enter"]);
        rig.wait_for("in use");
        rig.sees("Choose the cleanup model");
        rig.sees("Same as dictation (chat/model)");
        rig.sees(&format!("▸ ● {HYDROGEN}"));
        rig.press(&["up", "up", "up", "enter"]);
        rig.sees("same as dictation (chat/model)");
        rig.press(&["ctrl+s"]);
        assert_eq!(rig.saved("meeting_cleanup_model"), None);
    }

    #[test]
    fn a_broken_config_shows_the_defaults() {
        let mut rig = open(|c| {
            std::fs::create_dir_all(&c.paths.config_dir).unwrap();
            std::fs::write(c.paths.config_file(), "meeting_cleanup = [").unwrap();
        });
        rig.sees("● on");
        rig.sees("config.toml");
        rig.press(&["esc"]);
        for size in [(30, 8), (1, 1)] {
            rig.size = size;
            rig.draw();
        }
    }
}
