//! First-run setup: API key, microphone and (only if missing) permissions. Dismissed with
//! `Outcome::Onboarded`.

use ratatui::layout::Rect;

use super::ui::{Binding, Canvas, Input};
use super::{Cx, Screen};

pub struct Onboarding {}

impl Onboarding {
    pub fn new(_cx: &Cx) -> Self {
        todo!()
    }
}

impl Screen for Onboarding {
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
