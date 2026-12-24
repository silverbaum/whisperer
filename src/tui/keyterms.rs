//! Editor for keyterms.txt, with the on/off switch. Edits the file itself, so it stays editable in vim
//! too. Dismissed with `Outcome::Keyterms`.

use ratatui::layout::Rect;

use super::ui::{Binding, Canvas, Input};
use super::{Cx, Screen};

pub struct KeytermsScreen {}

impl KeytermsScreen {
    pub fn new(_cx: &Cx) -> Self {
        todo!()
    }
}

impl Screen for KeytermsScreen {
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
