//! Pickers for models and microphones.

use ratatui::layout::Rect;

use super::ui::{Binding, Canvas, Input};
use super::{Cx, Pick, Screen};

/// Curated models first, then every OpenRouter model; type to search. Dismissed with
/// `Outcome::Model`.
pub struct ModelPicker {}

impl ModelPicker {
    /// With `follow` (a text), the first choice is no model of its own: `Outcome::Model(pick, None)`.
    pub fn new(_cx: &Cx, _pick: Pick, _current: Option<&str>, _follow: Option<String>) -> Self {
        todo!()
    }
}

impl Screen for ModelPicker {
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

/// Dismissed with `Outcome::Mic`.
pub struct MicPicker {}

impl MicPicker {
    pub fn new(_cx: &Cx) -> Self {
        todo!()
    }
}

impl Screen for MicPicker {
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
