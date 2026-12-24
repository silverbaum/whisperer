//! The small toolkit under the screens: a canvas, widgets that keep their own state, and forms
//! that lay widgets out in rows, scroll, and move the focus.
//!
//! Colours are the terminal's own (or indexed ones that work on light and dark), and no background
//! is painted except for fields and the selected row, so whisperer looks at home in any theme.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};

pub const ACCENT: Color = Color::Indexed(214);
/// Behind input fields, buttons and the like.
pub const FIELD: Color = Color::Indexed(238);

pub fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}
pub fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

/// What the user did. Mouse positions are in the coordinates of the canvas a widget was drawn on.
#[derive(Clone, Debug)]
pub enum Input {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
}

/// Whether a key event is this key: "esc", "enter", "tab", "backtab", "up", "f1", "ctrl+s", "M" (shift+m), "/".
pub fn is_key(key: &KeyEvent, name: &str) -> bool {
    parse_key(name).is_some_and(|k| {
        let modifiers = key.modifiers - KeyModifiers::SHIFT; // the character says it already
        k.code == key.code && k.modifiers - KeyModifiers::SHIFT == modifiers
    })
}

/// The event for a key name as in `is_key`; the footer and the tests use it to press keys.
pub fn parse_key(name: &str) -> Option<KeyEvent> {
    let (modifiers, name) = match name.strip_prefix("ctrl+") {
        Some(rest) => (KeyModifiers::CONTROL, rest),
        None => (KeyModifiers::NONE, name),
    };
    let mut chars = name.chars();
    let code = match name {
        "esc" => KeyCode::Esc,
        "enter" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        "backspace" => KeyCode::Backspace,
        "delete" => KeyCode::Delete,
        "space" => KeyCode::Char(' '),
        _ => match (chars.next(), chars.next()) {
            (Some(c), None) => KeyCode::Char(c),
            _ => return None,
        },
    };
    Some(KeyEvent::new(code, modifiers))
}

// ---------------------------------------------------------------- canvas

/// Something to draw on: the terminal, or the taller inside of a scrolling area.
pub struct Canvas {
    pub buf: Buffer,
    /// Where the terminal's cursor goes (a focused text field sets it).
    pub cursor: Option<Position>,
}

impl Canvas {
    pub fn new(area: Rect) -> Self {
        Canvas { buf: Buffer::empty(area), cursor: None }
    }
    pub fn area(&self) -> Rect {
        self.buf.area
    }
    /// Draw a ratatui widget.
    pub fn render(&mut self, w: impl ratatui::widgets::Widget, area: Rect) {
        w.render(area.intersection(self.buf.area), &mut self.buf);
    }
    /// One line of text, cut off at the area's right edge.
    pub fn line<'a>(&mut self, area: Rect, line: impl Into<Line<'a>>) {
        self.render(line.into(), Rect { height: area.height.min(1), ..area });
    }
}

/// How many lines `text` takes when wrapped at words (long words broken) to `width` columns, the
/// way `draw_wrapped` draws it.
pub fn wrapped_height(_text: &Text, _width: u16) -> u16 {
    todo!()
}

/// Draw text wrapped at words; leading spaces are kept.
pub fn draw_wrapped(_c: &mut Canvas, _area: Rect, _text: &Text) {
    todo!()
}

/// `text` cut to `width` columns, with "…" at the end if anything was cut. Newlines count as spaces.
pub fn ellipsis(_text: &str, _width: usize) -> String {
    todo!()
}

// ---------------------------------------------------------------- widgets

/// What a widget did with an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// Not for this widget: the form or the screen may use it.
    Ignored,
    Used,
    /// The value changed.
    Changed,
    /// Enter in a text field, a pressed button, a chosen list row.
    Activated,
}

pub trait Widget {
    /// Rows needed at this width. Widgets that fill whatever they get return their minimum.
    fn height(&self, _width: u16) -> u16 {
        1
    }
    /// Remembers the area for later mouse events.
    fn draw(&mut self, c: &mut Canvas, area: Rect, focused: bool);
    fn input(&mut self, input: &Input) -> Reply;
    /// False for disabled widgets.
    fn focusable(&self) -> bool {
        true
    }
    /// Whether a mouse position hits the widget where it was last drawn.
    fn hit(&self, at: Position) -> bool;
}

// ---------------------------------------------------------------- forms

pub enum Content<'a, Id> {
    Text(Text<'a>),
    Widget(Id, &'a mut dyn Widget),
}

pub struct Cell<'a, Id> {
    pub width: Constraint,
    pub content: Content<'a, Id>,
}

/// Cells side by side, one column apart. Text cells wrap; a row is as tall as its tallest cell.
pub struct Row<'a, Id> {
    pub cells: Vec<Cell<'a, Id>>,
    /// Empty lines above.
    pub gap: u16,
    /// Takes all the height the other rows leave (at least its own height).
    pub fill: bool,
    /// Push the cells to the right edge.
    pub right: bool,
}

/// Text over the whole width.
pub fn text<'a, Id>(text: impl Into<Text<'a>>) -> Row<'a, Id> {
    Row { cells: vec![text_cell(Constraint::Fill(1), text)], gap: 0, fill: false, right: false }
}
/// A widget over the whole width.
pub fn widget<Id>(id: Id, w: &mut dyn Widget) -> Row<'_, Id> {
    Row { cells: vec![widget_cell(Constraint::Fill(1), id, w)], gap: 0, fill: false, right: false }
}
/// "Label      [widget]", labels aligned over the rows.
pub fn field<'a, Id>(label: &'a str, id: Id, w: &'a mut dyn Widget) -> Row<'a, Id> {
    let cells = vec![text_cell(Constraint::Length(24), label), widget_cell(Constraint::Fill(1), id, w)];
    Row { cells, gap: 0, fill: false, right: false }
}
pub fn row<Id>(cells: Vec<Cell<'_, Id>>) -> Row<'_, Id> {
    Row { cells, gap: 0, fill: false, right: false }
}
pub fn text_cell<'a, Id>(width: Constraint, text: impl Into<Text<'a>>) -> Cell<'a, Id> {
    Cell { width, content: Content::Text(text.into()) }
}
pub fn widget_cell<Id>(width: Constraint, id: Id, w: &mut dyn Widget) -> Cell<'_, Id> {
    Cell { width, content: Content::Widget(id, w) }
}

impl<Id> Row<'_, Id> {
    pub fn gap(mut self, lines: u16) -> Self {
        self.gap = lines;
        self
    }
    pub fn fill(mut self) -> Self {
        self.fill = true;
        self
    }
    pub fn right(mut self) -> Self {
        self.right = true;
        self
    }
}

/// Focus and scroll position of a column of rows. The rows are built anew for every call, from
/// widgets the screen owns, so what they show is always current:
///
/// ```ignore
/// struct MyScreen { form: Form<Id>, w: Widgets }
/// impl Widgets { fn rows(&mut self) -> Vec<Row<'_, Id>> { vec![field("Name", Id::Name, &mut self.name)] } }
/// self.form.draw(c, area, self.w.rows());
/// match self.form.input(&input, self.w.rows()) { Some((Id::Save, Reply::Activated)) => …, _ => … }
/// ```
pub struct Form<Id> {
    /// The focused widget. If it isn't focusable or not there, the first focusable one is used.
    pub focus: Option<Id>,
    // TODO(widgets): scroll offset, last drawn area…
}

impl<Id: Copy + PartialEq> Form<Id> {
    pub fn new(focus: Id) -> Self {
        Form { focus: Some(focus) }
    }

    /// Rows needed at this width, for boxes that are only as tall as their content.
    pub fn height(&self, _width: u16, _rows: &[Row<'_, Id>]) -> u16 {
        todo!()
    }

    /// Scrolls when the rows don't fit, keeping the focused widget in view after the focus moved,
    /// and shows a scrollbar then.
    pub fn draw(&mut self, _c: &mut Canvas, _area: Rect, _rows: Vec<Row<'_, Id>>) {
        todo!()
    }

    /// Tab and Shift+Tab move the focus, and so do Up and Down where the focused widget has no use
    /// for them. A click focuses the widget under it and is passed on to it; the wheel scrolls
    /// (a widget that scrolls itself first). Everything else goes to the focused widget. Returns
    /// that widget and its reply, or None when nobody used the input.
    pub fn input(&mut self, _input: &Input, _rows: Vec<Row<'_, Id>>) -> Option<(Id, Reply)> {
        todo!()
    }

    pub fn focus_next(&mut self, _rows: Vec<Row<'_, Id>>) {
        todo!()
    }
}

// ---------------------------------------------------------------- boxes and footer

/// A box in the middle of `area`, at most `width` × `height` with its border: clears what is
/// behind it, draws a rounded accent border with the title, and returns the inside (one column of
/// padding left and right).
pub fn modal(_c: &mut Canvas, _area: Rect, _width: u16, _height: u16, _title: Line) -> Rect {
    todo!()
}

/// `percent` of `total`.
pub fn percent(total: u16, percent: u16) -> u16 {
    (u32::from(total) * u32::from(percent) / 100) as u16
}

/// A key the current screen answers to, as the footer shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    /// A name `parse_key` understands; clicking the footer presses it.
    pub key: &'static str,
    /// What the footer calls the key, e.g. "shift+m".
    pub shown: &'static str,
    pub what: &'static str,
}

pub fn binding(key: &'static str, what: &'static str) -> Binding {
    Binding { key, shown: key, what }
}

/// One line of " key what  key what"; returns where each binding was drawn, for clicks.
pub fn draw_footer(_c: &mut Canvas, _area: Rect, _bindings: &[Binding]) -> Vec<(Rect, &'static str)> {
    todo!()
}

// ---------------------------------------------------------------- toasts

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub title: Option<String>,
    pub text: String,
    pub severity: Severity,
    pub until: std::time::Instant,
}

impl Toast {
    pub fn new(severity: Severity, text: impl Into<String>, seconds: f64) -> Self {
        let until = std::time::Instant::now() + Duration::from_secs_f64(seconds);
        Toast { title: None, text: text.into(), severity, until }
    }
}

/// Stacked in the bottom right corner of `area`, the newest at the bottom, each with a coloured
/// edge and at most 60 columns wide. Returns where each one was drawn (None if there was no room).
pub fn draw_toasts(_c: &mut Canvas, _area: Rect, _toasts: &[Toast]) -> Vec<Option<Rect>> {
    todo!()
}

// ---------------------------------------------------------------- markdown

/// Markdown as styled text: headings, paragraphs, emphasis, inline code, code blocks, nested bullet
/// and numbered lists, quotes, tables (as aligned columns), rules, and links as their text with the
/// address after it if it differs. Raw HTML is shown as it is written.
pub fn markdown(_source: &str) -> Text<'static> {
    todo!()
}

/// Joined with " · ", leaving out empty parts.
pub fn dotted<S: AsRef<str>>(parts: &[S]) -> String {
    parts.iter().map(AsRef::as_ref).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ")
}

pub fn styled(text: impl Into<String>, style: impl Into<Style>) -> Span<'static> {
    Span::styled(text.into(), style)
}
