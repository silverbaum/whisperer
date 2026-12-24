//! Editor for the cleanup guide (the rule and examples added to the cleanup prompt). Dismissed with
//! `Outcome::Guide`.

use ratatui::layout::Rect;

use super::ui::{Binding, Canvas, Input};
use super::{Cx, Screen};

pub struct GuideScreen {}

impl GuideScreen {
    pub fn new(_cx: &Cx) -> Self {
        todo!()
    }
}

impl Screen for GuideScreen {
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
