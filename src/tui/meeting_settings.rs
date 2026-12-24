//! Settings for meetings, opened from the settings screen. Dismissed with `Outcome::MeetingSettings`.

use ratatui::layout::Rect;

use super::ui::{Binding, Canvas, Input};
use super::{Cx, Screen};

pub struct MeetingSettingsScreen {}

impl MeetingSettingsScreen {
    pub fn new(_cx: &Cx) -> Self {
        todo!()
    }
}

impl Screen for MeetingSettingsScreen {
    fn draw(&mut self, _c: &mut Canvas, _area: Rect, _cx: &Cx) {
        todo!()
    }
    fn input(&mut self, _input: &Input, _cx: &mut Cx) {
        todo!()
    }
    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        todo!()
    }
}
