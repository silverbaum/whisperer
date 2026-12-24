//! The widgets. Each keeps its own state and remembers where it was drawn.

use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Text};

use super::ui::{Canvas, Input, Reply, Widget};

/// One line of text on a field background. Keys as in Textual and most shells: arrows, Home/End and ctrl+a/ctrl+e,
/// ctrl+left/right and alt+b/alt+f by word, Backspace/Delete, ctrl+w and alt+backspace delete a word, ctrl+u and ctrl+k
/// to the start and the end. Pasted newlines become spaces. A click moves the cursor.
/// Enter replies Activated. Up, Down, Tab, Esc and unknown ctrl combinations are Ignored.
#[derive(Default)]
pub struct TextInput {
    pub value: String,
    pub placeholder: String,
    /// Show dots.
    pub password: bool,
    /// Characters; 0 = no limit.
    pub max_len: usize,
    /// Only digits can be typed.
    pub digits: bool,
    pub disabled: bool,
    // TODO(widgets)
}

impl TextInput {
    pub fn new(_value: &str, _placeholder: &str) -> Self {
        todo!()
    }
    /// Replace the text; the cursor goes to its end.
    pub fn set(&mut self, _value: &str) {
        todo!()
    }
}

impl Widget for TextInput {
    fn draw(&mut self, _c: &mut Canvas, _area: Rect, _focused: bool) {
        todo!()
    }
    fn input(&mut self, _input: &Input) -> Reply {
        todo!()
    }
    fn focusable(&self) -> bool {
        !self.disabled
    }
    fn hit(&self, _at: Position) -> bool {
        todo!()
    }
}

/// Several lines, wrapped at words to the width it gets, scrolling with the cursor and the wheel.
/// Keys as in TextInput, plus Up/Down by displayed line, PageUp/PageDown, Enter for a new line,
/// ctrl+home/ctrl+end, ctrl+z/ctrl+y undo and redo, and a selection made with shift+movement or by
/// dragging, which typing and deleting replace; ctrl+x cuts the selection (or the line) and
/// ctrl+v pastes what was cut here. Tab and Esc are Ignored.
#[derive(Default)]
pub struct TextArea {
    /// Drawn dimmed (still editable).
    pub dimmed: bool,
    // TODO(widgets)
}

impl TextArea {
    pub fn new(_text: &str) -> Self {
        todo!()
    }
    pub fn text(&self) -> String {
        todo!()
    }
    /// Replace everything (can be undone); the cursor goes to the start.
    pub fn set(&mut self, _text: &str) {
        todo!()
    }
}

impl Widget for TextArea {
    /// A few lines at least; it fills what it gets.
    fn height(&self, _width: u16) -> u16 {
        4
    }
    fn draw(&mut self, _c: &mut Canvas, _area: Rect, _focused: bool) {
        todo!()
    }
    fn input(&mut self, _input: &Input) -> Reply {
        todo!()
    }
    fn hit(&self, _at: Position) -> bool {
        todo!()
    }
}

/// A list or table with one selected row, scrolling to keep it in view, with a scrollbar when there
/// is more than fits. Up/Down (also k/j when `letters`), PageUp/PageDown, Home/End and the wheel move the selection; Enter and
/// a click on a row reply Activated (a click selects the row first). Moving replies Changed.
#[derive(Default)]
pub struct List {
    pub selected: usize,
    /// Fixed column widths; None takes the rest. Empty: one column. Cells don't wrap.
    pub columns: Vec<Option<u16>>,
    /// Column titles, drawn above the rows if there are any.
    pub header: Vec<&'static str>,
    /// Rows to ask for in `height`, 0 = as many as there are.
    pub max_rows: u16,
    /// A click only selects the row, Enter activates it.
    pub click_selects: bool,
    // TODO(widgets)
}

impl List {
    /// Replace the rows, each with one line per column. The selection stays on its row number, or
    /// the last row if there are fewer now.
    pub fn set(&mut self, _rows: Vec<Vec<Line<'static>>>) {
        todo!()
    }
    pub fn len(&self) -> usize {
        todo!()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Move the selection by this many rows, stopping at the ends.
    pub fn step(&mut self, _by: isize) {
        todo!()
    }
}

impl Widget for List {
    fn height(&self, _width: u16) -> u16 {
        todo!()
    }
    fn draw(&mut self, _c: &mut Canvas, _area: Rect, _focused: bool) {
        todo!()
    }
    fn input(&mut self, _input: &Input) -> Reply {
        todo!()
    }
    fn hit(&self, _at: Position) -> bool {
        todo!()
    }
}

/// "◂ value ▸": Left/Right (or h/l) step through the choices without wrapping around, Space, Enter and a click go to the
/// next one and from the last to the first. Replies Changed.
pub struct Select {
    /// (label, value)
    pub choices: Vec<(String, String)>,
    pub selected: usize,
    // TODO(widgets)
}

impl Select {
    /// An unknown value selects the first choice.
    pub fn new(_choices: &[(&str, &str)], _value: &str) -> Self {
        todo!()
    }
    pub fn value(&self) -> &str {
        &self.choices[self.selected].1
    }
}

impl Widget for Select {
    fn draw(&mut self, _c: &mut Canvas, _area: Rect, _focused: bool) {
        todo!()
    }
    fn input(&mut self, _input: &Input) -> Reply {
        todo!()
    }
    fn hit(&self, _at: Position) -> bool {
        todo!()
    }
}

/// An on/off switch with an optional text after it; Space, Enter and a click flip it (Changed).
#[derive(Default)]
pub struct Switch {
    pub on: bool,
    pub label: String,
    // TODO(widgets)
}

impl Switch {
    pub fn new(_on: bool) -> Self {
        todo!()
    }
}

impl Widget for Switch {
    fn draw(&mut self, _c: &mut Canvas, _area: Rect, _focused: bool) {
        todo!()
    }
    fn input(&mut self, _input: &Input) -> Reply {
        todo!()
    }
    fn hit(&self, _at: Position) -> bool {
        todo!()
    }
}

/// Space, Enter and a click reply Activated.
#[derive(Default)]
pub struct Button {
    pub label: String,
    /// The main button of a form, drawn in the accent colour.
    pub primary: bool,
    pub disabled: bool,
    // TODO(widgets)
}

impl Button {
    pub fn new(_label: &str) -> Self {
        todo!()
    }
    pub fn primary(_label: &str) -> Self {
        todo!()
    }
    /// The columns it wants.
    pub fn width(&self) -> u16 {
        todo!()
    }
}

impl Widget for Button {
    fn draw(&mut self, _c: &mut Canvas, _area: Rect, _focused: bool) {
        todo!()
    }
    fn input(&mut self, _input: &Input) -> Reply {
        todo!()
    }
    fn focusable(&self) -> bool {
        !self.disabled
    }
    fn hit(&self, _at: Position) -> bool {
        todo!()
    }
}

/// Wrapped text that scrolls when there is more than fits (Up/Down, j/k, PageUp/PageDown,
/// Home/End, Space, the wheel), with a scrollbar then.
#[derive(Default)]
pub struct ScrollText {
    // TODO(widgets)
}

impl ScrollText {
    /// Keeps the scroll position.
    pub fn set(&mut self, _text: Text<'static>) {
        todo!()
    }
}

impl Widget for ScrollText {
    /// As tall as the wrapped text.
    fn height(&self, _width: u16) -> u16 {
        todo!()
    }
    fn draw(&mut self, _c: &mut Canvas, _area: Rect, _focused: bool) {
        todo!()
    }
    fn input(&mut self, _input: &Input) -> Reply {
        todo!()
    }
    fn hit(&self, _at: Position) -> bool {
        todo!()
    }
}
