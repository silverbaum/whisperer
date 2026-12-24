//! Editor for the cleanup guide (the rule and examples added to the cleanup prompt). Dismissed with
//! `Outcome::Guide`.

use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Text};

use super::ui::{
    Binding, Canvas, Form, Input, Reply, Row, binding, bold, dim, is_key, modal, percent, row, text, text_cell, widget,
    widget_cell,
};
use super::widgets::{Button, Switch, TextArea};
use super::{Cx, Outcome, Screen};
use crate::cleanup::DEFAULT_GUIDE;

const HELP: &str = "Added to the cleanup prompt after the built-in rules. Short examples of \
    <transcript> and the <clean> answer you want help small models most. \
    Space or click toggles it.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Enabled,
    Text,
    Reset,
    Cancel,
    Save,
}

/// What a switch's two positions mean, next to it.
pub(super) fn state_text(on: bool, when_on: &'static str, when_off: &'static str) -> Text<'static> {
    let (said, style) = if on { (when_on, Style::new().fg(Color::Green)) } else { (when_off, dim()) };
    Text::styled(said, bold().patch(style))
}

struct Widgets {
    enabled: Switch,
    text: TextArea,
    reset: Button,
    cancel: Button,
    save: Button,
}

impl Widgets {
    /// The text as it would be saved: None for the built-in one.
    fn custom_text(&self) -> Option<String> {
        let text = self.text.text();
        let text = text.trim();
        (!text.is_empty() && text != DEFAULT_GUIDE.trim()).then(|| text.to_string())
    }

    fn rows(&mut self) -> Vec<Row<'_, Id>> {
        let source = match self.custom_text() {
            None => "Text: built-in",
            Some(_) => "Text: your own (Reset to built-in restores the default)",
        };
        let on = self.enabled.on;
        self.text.dimmed = !on; // still editable
        let state =
            state_text(on, "On: added to every cleanup request", "Off: not sent; cleanup uses only the built-in rules");
        let switch = widget_cell(Constraint::Length(7), Id::Enabled, &mut self.enabled);
        let reset = widget_cell(Constraint::Length(self.reset.width()), Id::Reset, &mut self.reset);
        let cancel = widget_cell(Constraint::Length(self.cancel.width()), Id::Cancel, &mut self.cancel);
        let save = widget_cell(Constraint::Length(self.save.width()), Id::Save, &mut self.save);
        vec![
            text(Text::styled(HELP, dim())),
            row(vec![switch, text_cell(Constraint::Fill(1), state)]).gap(1),
            text(Text::styled(source, dim())).gap(1),
            widget(Id::Text, &mut self.text).fill(),
            row(vec![reset, cancel, save]).right().gap(1),
        ]
    }
}

pub struct GuideScreen {
    form: Form<Id>,
    w: Widgets,
}

impl GuideScreen {
    pub fn new(cx: &Cx) -> Self {
        let s = cx.settings();
        let w = Widgets {
            enabled: Switch::new(s.cleanup_guide),
            text: TextArea::new(s.cleanup_guide_text.as_deref().filter(|t| !t.is_empty()).unwrap_or(DEFAULT_GUIDE)),
            reset: Button::new("Reset to built-in"),
            cancel: Button::new("Cancel"),
            save: Button::primary("Save"),
        };
        GuideScreen { form: Form::new(Id::Enabled), w }
    }

    fn save(&self, cx: &mut Cx) {
        cx.dismiss(Outcome::Guide { enabled: self.w.enabled.on, text: self.w.custom_text() });
    }
}

impl Screen for GuideScreen {
    fn draw(&mut self, c: &mut Canvas, area: Rect, _cx: &Cx) {
        let inside = modal(c, area, 100, percent(area.height, 90).max(14), Line::from("Cleanup guide"));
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
        match self.form.input(input, self.w.rows()) {
            Some((Id::Reset, Reply::Activated)) => self.w.text.set(DEFAULT_GUIDE),
            Some((Id::Cancel, Reply::Activated)) => cx.close(),
            Some((Id::Save, Reply::Activated)) => self.save(cx),
            _ => {}
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![binding("esc", "Cancel"), binding("ctrl+s", "Save")]
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{Rig, Setup};

    fn open(text: Option<&str>) -> Rig {
        let text = text.map(String::from);
        let mut rig = Setup::default().start(|_, s| s.cleanup_guide_text = text);
        rig.press(&["s"]);
        guide(&mut rig);
        rig
    }

    /// From Settings.
    fn guide(rig: &mut Rig) {
        rig.click("text · edit…");
        rig.sees("Added to the cleanup prompt");
    }

    #[test]
    fn toggles_edits_and_saves() {
        let mut rig = open(None);
        rig.sees("On: added to every cleanup request");
        rig.sees("Text: built-in");
        rig.sees("A self-correction replaces the earlier word");
        rig.click("● on");
        rig.sees("Off: not sent; cleanup uses only the built-in rules");
        rig.press(&["tab"]);
        rig.paste("Numeroina, aina. ");
        rig.sees("Text: your own (Reset to built-in restores the default)");
        rig.press(&["ctrl+s"]);
        let s = rig.settings();
        assert!(!s.cleanup_guide);
        assert!(s.cleanup_guide_text.unwrap().starts_with("Numeroina, aina. A self-correction"));
        rig.sees("Cleanup guide saved");
    }

    #[test]
    fn reset_stores_no_text_of_ones_own() {
        let mut rig = open(Some("Keep sentences short."));
        rig.sees("Keep sentences short.");
        rig.click("Reset to built-in     Cancel");
        rig.sees("Text: built-in");
        rig.click("Save");
        assert_eq!(rig.settings().cleanup_guide_text, None);
        rig.sees("Cleanup guide saved");
    }

    #[test]
    fn cancel_and_an_emptied_text() {
        let mut rig = open(Some("Omat säännöt"));
        rig.press(&["tab", "ctrl+k"]);
        rig.press(&["esc"]);
        assert_eq!(rig.settings().cleanup_guide_text.as_deref(), Some("Omat säännöt"));
        guide(&mut rig);
        rig.press(&["tab", "ctrl+k", "ctrl+s"]);
        assert_eq!(rig.settings().cleanup_guide_text, None);
    }

    #[test]
    fn fits_80_by_24_and_survives_any_size() {
        let mut rig = open(None);
        rig.size = (80, 24);
        rig.sees("Reset to built-in");
        rig.sees("A self-correction");
        for size in [(30, 10), (5, 3), (1, 1)] {
            rig.size = size;
            rig.draw();
            rig.press(&["tab", "down", "pagedown"]);
        }
    }
}
