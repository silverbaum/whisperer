//! Name a meeting's speakers: one card per voice with things it said. Dismissed with
//! `Outcome::Speakers`.

use ratatui::layout::Rect;

use super::ui::{Binding, Canvas, Input};
use super::{Cx, Screen};
use crate::meeting::store::Meeting;

pub struct SpeakersScreen {}

impl SpeakersScreen {
    pub fn new(_meeting: Meeting) -> Self {
        todo!()
    }
}

impl Screen for SpeakersScreen {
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
