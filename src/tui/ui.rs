//! The small toolkit under the screens: a canvas, widgets that keep their own state, and forms
//! that lay widgets out in rows, scroll, and move the focus.
//!
//! Colours are the terminal's own (or indexed ones that work on light and dark), and no background
//! is painted except for fields and the selected row, so whisperer looks at home in any theme.

use std::ops::Range;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use pulldown_cmark::{Alignment as ColumnAlign, Event, Options, Parser, Tag, TagEnd};
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Clear, Padding};
use unicode_width::UnicodeWidthStr;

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

// ---------------------------------------------------------------- text

/// The grapheme clusters of `s`, control characters each on their own; together they are all of `s`.
pub(super) fn clusters(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for piece in s.split_inclusive(char::is_control) {
        let control = piece.chars().next_back().filter(|c| c.is_control());
        let plain = &piece[..piece.len() - control.map_or(0, char::len_utf8)];
        // ratatui's own segmentation, so that cursor and wrapping agree with what it draws.
        let span = Span::raw(plain);
        out.extend(span.styled_graphemes(Style::new()).map(|g| {
            let start = g.symbol.as_ptr() as usize - plain.as_ptr() as usize;
            &plain[start..start + g.symbol.len()]
        }));
        if control.is_some() {
            out.push(&piece[plain.len()..]);
        }
    }
    out
}

/// Columns a cluster takes; a control character is drawn as one space.
pub(super) fn cluster_width(g: &str) -> usize {
    if g.starts_with(char::is_control) {
        return 1;
    }
    // ratatui gives the halfwidth (semi-)voiced sound marks a cell of their own.
    g.width() + g.chars().filter(|c| matches!(c, '\u{ff9e}' | '\u{ff9f}')).count()
}

pub(super) fn width_of(s: &str) -> usize {
    clusters(s).into_iter().map(cluster_width).sum()
}

/// What to put in a cell for a cluster.
pub(super) fn symbol(g: &str) -> &str {
    if g.starts_with(char::is_control) { " " } else { g }
}

/// Which clusters go on which line: words are kept whole where they fit, and spaces at a break
/// stay at the end of the line. The first line is `first` columns wide, the others `rest`.
pub(super) fn wrap(clusters: &[&str], first: usize, rest: usize) -> Vec<Range<usize>> {
    let space = |g: &str| g == " " || g == "\t";
    let mut lines = Vec::new();
    // `after_space` is the last place to break at; it needs a word before it, or indentation
    // would be left on a line of its own.
    let (mut start, mut col, mut after_space, mut word) = (0, 0, None, false);
    let mut limit = first;
    let mut i = 0;
    while i < clusters.len() {
        let (blank, w) = (space(clusters[i]), cluster_width(clusters[i]));
        if !blank && word && i > start && space(clusters[i - 1]) {
            after_space = Some(i);
        }
        if !blank && i > start && col + w > limit {
            let end = after_space.take().unwrap_or(i);
            lines.push(start..end);
            (start, limit) = (end, rest);
            col = clusters[start..i].iter().map(|g| cluster_width(g)).sum();
            word = i > start;
            continue;
        }
        col += w;
        word |= !blank;
        i += 1;
    }
    lines.push(start..clusters.len());
    lines
}

/// One line on the screen, of a wrapped `Text`.
pub(super) struct Visual<'a> {
    pieces: Vec<(&'a str, Style)>,
    style: Style,
    alignment: Option<Alignment>,
}

/// The width of the list marker, quote bar or indentation a line starts with (a first span of
/// only those, as `markdown` writes them), which wrapped lines are indented by.
fn hanging(line: &Line) -> Option<usize> {
    let first = &line.spans.first()?.content;
    let marker = |c: char| matches!(c, ' ' | '•' | '│' | '.') || c.is_ascii_digit();
    (line.spans.len() > 1 && first.ends_with(' ') && first.chars().all(marker)).then(|| width_of(first))
}

pub(super) fn visual_lines<'a>(text: &'a Text, width: u16) -> Vec<Visual<'a>> {
    let width = usize::from(width);
    let mut out = Vec::new();
    if width == 0 {
        return out;
    }
    for line in &text.lines {
        let style = text.style.patch(line.style);
        let alignment = line.alignment.or(text.alignment);
        let hang = hanging(line).filter(|h| h * 2 < width);
        let (prefix, body) = line.spans.split_at(usize::from(hang.is_some()));
        let pieces: Vec<(&str, Style)> =
            body.iter().flat_map(|s| clusters(&s.content).into_iter().map(|g| (g, style.patch(s.style)))).collect();
        let parts: Vec<&str> = pieces.iter().map(|p| p.0).collect();
        let room = width - hang.unwrap_or(0);
        for (n, range) in wrap(&parts, room, room).into_iter().enumerate() {
            let mut shown = Vec::new();
            for span in prefix {
                for g in clusters(&span.content) {
                    // A quote's bar runs down the wrapped lines; a bullet is not repeated.
                    let g = if n == 0 || g == "│" { g } else { " " };
                    shown.push((g, style.patch(span.style)));
                }
            }
            shown.extend_from_slice(&pieces[range]);
            out.push(Visual { pieces: shown, style, alignment });
        }
    }
    out
}

pub(super) fn draw_visual(c: &mut Canvas, area: Rect, line: &Visual) {
    let row = area.intersection(c.area());
    if row.is_empty() {
        return;
    }
    c.buf.set_style(row, line.style);
    let mut pieces = &line.pieces[..];
    // Spaces left over from the break would push right-aligned or centred text off its place.
    let mut total: usize = pieces.iter().map(|p| cluster_width(p.0)).sum();
    while total > usize::from(area.width) && pieces.last().is_some_and(|p| p.0 == " ") {
        pieces = &pieces[..pieces.len() - 1];
        total -= 1;
    }
    let spare = usize::from(area.width).saturating_sub(total) as u16;
    let mut x = area.x.saturating_add(match line.alignment {
        Some(Alignment::Center) => spare / 2,
        Some(Alignment::Right) => spare,
        _ => 0,
    });
    for &(g, style) in pieces {
        let w = cluster_width(g) as u16;
        if x.saturating_add(w) > row.right() {
            break;
        }
        if w > 0 {
            c.buf.set_stringn(x, row.y, symbol(g), usize::from(w), style);
        }
        x += w;
    }
}

/// How many lines `text` takes when wrapped at words (long words broken) to `width` columns, the
/// way `draw_wrapped` draws it.
pub fn wrapped_height(text: &Text, width: u16) -> u16 {
    u16::try_from(visual_lines(text, width).len()).unwrap_or(u16::MAX)
}

/// Draw text wrapped at words; leading spaces are kept.
pub fn draw_wrapped(c: &mut Canvas, area: Rect, text: &Text) {
    for (y, line) in (area.y..area.bottom()).zip(visual_lines(text, area.width)) {
        draw_visual(c, Rect { y, height: 1, ..area }, &line);
    }
}

/// A line cut to `width` columns, with "…" at the end if anything was cut.
pub(super) fn cut(line: &Line, width: usize) -> Line<'static> {
    let pieces: Vec<(&str, Style)> =
        line.spans.iter().flat_map(|s| clusters(&s.content).into_iter().map(|g| (symbol(g), s.style))).collect();
    let fits = pieces.iter().map(|p| cluster_width(p.0)).sum::<usize>() <= width;
    let room = if fits { width } else { width.saturating_sub(1) };
    let (mut spans, mut used, mut last) = (Vec::<Span>::new(), 0, Style::new());
    for (g, style) in pieces {
        used += cluster_width(g);
        if used > room {
            break;
        }
        last = style;
        match spans.last_mut() {
            Some(span) if span.style == style => span.content.to_mut().push_str(g),
            _ => spans.push(styled(g, style)),
        }
    }
    if !fits && width > 0 {
        spans.push(styled("…", last));
    }
    Line { spans, style: line.style, alignment: line.alignment }
}

/// `text` cut to `width` columns, with "…" at the end if anything was cut. Newlines count as spaces.
pub fn ellipsis(text: &str, width: usize) -> String {
    cut(&Line::from(Span::raw(text.replace("\r\n", "\n"))), width).to_string()
}

/// A scrollbar in the one column of `area`, for `view` of `total` lines starting at `offset`.
pub(super) fn scrollbar(c: &mut Canvas, area: Rect, total: usize, offset: usize, focused: bool) {
    let view = usize::from(area.height);
    if total <= view || view == 0 {
        return;
    }
    let thumb = (view * view / total).max(1);
    let top = (offset.min(total - view) * (view - thumb)).div_ceil(total - view);
    for (i, y) in (area.y..area.bottom()).enumerate() {
        let (mark, style) = match (i >= top && i < top + thumb, focused) {
            (true, true) => ("█", Style::new().fg(ACCENT)),
            (true, false) => ("┃", Style::new()),
            (false, _) => ("│", dim()),
        };
        c.line(Rect { y, height: 1, ..area }, styled(mark, style));
    }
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
    /// Rows it can do with in a `fill` row. Widgets that scroll need not show all of `height`.
    fn min_height(&self, width: u16) -> u16 {
        self.height(width)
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
    /// The focused widget. If it isn't in the form, the first focusable one is used; while it is
    /// present but disabled, keys go to no other widget.
    pub focus: Option<Id>,
    scroll: u16,
    /// Where it was last drawn, and how tall the rows were.
    area: Rect,
    total: u16,
    /// The focus that was last scrolled into view; None to do it again.
    revealed: Option<Id>,
    /// The mouse button went down on the focused widget, which gets the drag.
    dragging: bool,
}

/// Cell areas of every row, from the top left of a column `width` wide, and the total height.
/// With `room`, fill rows share what the other rows leave of it.
fn place<Id>(width: u16, rows: &[Row<'_, Id>], room: Option<u16>) -> (Vec<Vec<Rect>>, u16) {
    let mut columns = Vec::new();
    let mut heights = Vec::new();
    for row in rows {
        let flex = if row.right { Flex::End } else { Flex::Start };
        let widths = row.cells.iter().map(|cell| cell.width);
        let cells = Layout::horizontal(widths).flex(flex).spacing(1).split(Rect::new(0, 0, width, 1));
        let height = row.cells.iter().zip(cells.iter()).map(|(cell, at)| match &cell.content {
            Content::Text(text) => wrapped_height(text, at.width),
            Content::Widget(_, w) if row.fill && room.is_some() => w.min_height(at.width),
            Content::Widget(_, w) => w.height(at.width),
        });
        heights.push(height.max().unwrap_or(0));
        columns.push(cells.to_vec());
    }
    let sum = |heights: &[u16]| {
        rows.iter().zip(heights).fold(0u16, |sum, (row, h)| sum.saturating_add(row.gap).saturating_add(*h))
    };
    let mut fills = rows.iter().filter(|r| r.fill).count() as u16;
    let mut spare = room.unwrap_or(0).saturating_sub(sum(&heights));
    for (row, height) in rows.iter().zip(&mut heights) {
        if row.fill {
            let share = spare.div_ceil(fills);
            *height = height.saturating_add(share);
            (spare, fills) = (spare - share, fills - 1);
        }
    }
    let mut y = 0u16;
    for ((row, cells), height) in rows.iter().zip(&mut columns).zip(&heights) {
        y = y.saturating_add(row.gap);
        for cell in cells {
            (cell.y, cell.height) = (y, *height);
        }
        y = y.saturating_add(*height);
    }
    (columns, sum(&heights))
}

fn draw_rows<Id: Copy + PartialEq>(
    c: &mut Canvas,
    origin: Position,
    rows: &mut [Row<'_, Id>],
    placed: &[Vec<Rect>],
    focus: Option<Id>,
) {
    for (row, cells) in rows.iter_mut().zip(placed) {
        for (cell, at) in row.cells.iter_mut().zip(cells) {
            let at = Rect { x: origin.x.saturating_add(at.x), y: origin.y.saturating_add(at.y), ..*at };
            match &mut cell.content {
                Content::Text(text) => draw_wrapped(c, at, text),
                Content::Widget(id, w) => w.draw(c, at, focus == Some(*id)),
            }
        }
    }
}

fn widgets<'r, 'a, Id: Copy>(rows: &'r mut [Row<'a, Id>]) -> Vec<(Id, &'r mut (dyn Widget + 'a))> {
    rows.iter_mut()
        .flat_map(|row| &mut row.cells)
        .filter_map(|cell| match &mut cell.content {
            Content::Widget(id, w) => Some((*id, &mut **w)),
            Content::Text(_) => None,
        })
        .collect()
}

impl<Id: Copy + PartialEq> Form<Id> {
    pub fn new(focus: Id) -> Self {
        Form { focus: Some(focus), scroll: 0, area: Rect::ZERO, total: 0, revealed: None, dragging: false }
    }

    /// Ask the next `draw` to scroll the focused widget into view again.
    pub fn reveal(&mut self) {
        self.revealed = None;
    }

    /// Rows needed at this width, for boxes that are only as tall as their content.
    pub fn height(&self, width: u16, rows: &[Row<'_, Id>]) -> u16 {
        place(width, rows, None).1
    }

    /// The widget that has the focus: `focus`, or the first that can have it if `focus` isn't in
    /// the form. None while `focus` is disabled (a busy button): keys must not go to another
    /// widget then, which may be scrolled out of view.
    fn focused(&self, widgets: &[(Id, &mut (dyn Widget + '_))]) -> Option<usize> {
        match widgets.iter().position(|(id, _)| Some(*id) == self.focus) {
            Some(at) => widgets[at].1.focusable().then_some(at),
            None => widgets.iter().position(|(_, w)| w.focusable()),
        }
    }

    /// Scrolls when the rows don't fit, keeping the focused widget in view after the focus moved,
    /// and shows a scrollbar then.
    pub fn draw(&mut self, c: &mut Canvas, area: Rect, mut rows: Vec<Row<'_, Id>>) {
        if area != self.area {
            self.revealed = None;
        }
        self.area = area;
        if area.is_empty() {
            return;
        }
        let mut width = area.width;
        let (mut placed, mut total) = place(width, &rows, Some(area.height));
        let scrolls = total > area.height;
        if scrolls {
            width -= 1;
            (placed, total) = place(width, &rows, Some(area.height));
        }
        self.total = total;
        let all = widgets(&mut rows);
        let focus = self.focused(&all).map(|i| all[i].0);
        if !scrolls {
            self.scroll = 0;
            self.revealed = focus.or(self.revealed);
            draw_rows(c, area.as_position(), &mut rows, &placed, focus);
            return;
        }

        // Without a focus the scroll stays, also when a busy button gets it back.
        let reveal = focus.is_some() && self.revealed != focus;
        self.revealed = focus.or(self.revealed);
        let max = total.saturating_sub(area.height);
        if reveal {
            let mut mine: Vec<(Id, Rect, u16)> = Vec::new();
            for (r, (row, cells)) in rows.iter().zip(&placed).enumerate() {
                // Keep an attached text row directly beneath a widget (e.g. an inline error) in view.
                let extra = rows
                    .get(r + 1)
                    .filter(|next| next.gap == 0 && next.cells.iter().all(|c| matches!(c.content, Content::Text(_))))
                    .and_then(|_| placed.get(r + 1))
                    .and_then(|next| next.iter().map(|r| r.bottom()).max());
                for (cell, at) in row.cells.iter().zip(cells) {
                    if let Content::Widget(id, w) = &cell.content
                        && w.focusable()
                    {
                        mine.push((*id, *at, extra.unwrap_or(at.bottom())));
                    }
                }
            }
            if let Some(i) = mine.iter().position(|(id, _, _)| Some(*id) == focus) {
                let (_, at, bottom) = mine[i];
                // At either end, show the text around the widget too.
                if i == 0 && bottom <= area.height {
                    self.scroll = 0;
                } else if i + 1 == mine.len() && total - at.y <= area.height {
                    self.scroll = max;
                } else if at.y < self.scroll {
                    self.scroll = at.y;
                } else if bottom > self.scroll.saturating_add(area.height) {
                    self.scroll = at.y.min(bottom - area.height);
                }
            }
        }
        self.scroll = self.scroll.min(max);

        let mut inner = Canvas::new(Rect::new(area.x, area.y, width, total));
        draw_rows(&mut inner, area.as_position(), &mut rows, &placed, focus);
        if let Some(cursor) = inner.cursor {
            let line = cursor.y - area.y;
            if reveal {
                self.scroll = self.scroll.clamp(line.saturating_sub(area.height - 1), line);
            }
            if line >= self.scroll && line - self.scroll < area.height {
                c.cursor = Some(Position::new(cursor.x, cursor.y - self.scroll));
            }
        }
        let visible = Rect { width, ..area }.intersection(c.area());
        for y in visible.top()..visible.bottom() {
            for x in visible.left()..visible.right() {
                if let Some(cell) = inner.buf.cell(Position::new(x, y.saturating_add(self.scroll))) {
                    c.buf[(x, y)] = cell.clone();
                }
            }
        }
        let bar = Rect { x: area.right() - 1, width: 1, ..area };
        scrollbar(c, bar, usize::from(total), usize::from(self.scroll), false);
    }

    /// Scroll by this many lines; false at the end, or when everything fits.
    fn scroll_by(&mut self, lines: i32) -> bool {
        let max = i32::from(self.total.saturating_sub(self.area.height));
        let to = (i32::from(self.scroll) + lines).clamp(0, max) as u16;
        std::mem::replace(&mut self.scroll, to) != to
    }

    /// Move the focus by one focusable widget; None if it stays.
    fn step(&mut self, widgets: &[(Id, &mut (dyn Widget + '_))], by: isize, around: bool) -> Option<Id> {
        let able: Vec<(usize, Id)> =
            widgets.iter().enumerate().filter(|(_, (_, w))| w.focusable()).map(|(i, (id, _))| (i, *id)).collect();
        if able.is_empty() {
            return None;
        }
        let id = if let Some(pos) = widgets.iter().position(|(id, w)| Some(*id) == self.focus && !w.focusable()) {
            let next = able.iter().position(|&(i, _)| i > pos);
            let idx = if by > 0 {
                next.or_else(|| around.then_some(0))?
            } else {
                next.unwrap_or(able.len()).checked_sub(1).or_else(|| around.then_some(able.len() - 1))?
            };
            able[idx].1
        } else {
            let current = self.focused(widgets).map(|i| widgets[i].0)?;
            let at = able.iter().position(|&(_, id)| id == current)? as isize;
            let to = if around {
                (at + by).rem_euclid(able.len() as isize)
            } else {
                (at + by).clamp(0, able.len() as isize - 1)
            };
            if to == at {
                return None;
            }
            able[to as usize].1
        };
        (self.focus, self.revealed) = (Some(id), None);
        Some(id)
    }

    /// Tab and Shift+Tab move the focus, and so do Up and Down where the focused widget has no use
    /// for them. A click focuses the widget under it and is passed on to it; the wheel scrolls
    /// (a widget that scrolls itself first). Everything else goes to the focused widget. Returns
    /// that widget and its reply, or None when nobody used the input.
    pub fn input(&mut self, input: &Input, mut rows: Vec<Row<'_, Id>>) -> Option<(Id, Reply)> {
        let mut all = widgets(&mut rows);
        match input {
            Input::Mouse(mouse) => self.mouse(mouse, &mut all),
            Input::Key(key) if key.kind == KeyEventKind::Release => None,
            Input::Key(key) => {
                let shift_tab = key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT);
                if is_key(key, "backtab") || shift_tab {
                    self.step(&all, -1, true);
                } else if is_key(key, "tab") {
                    self.step(&all, 1, true);
                } else {
                    return self.key(input, key, &mut all);
                }
                Some((self.focus?, Reply::Used))
            }
            Input::Paste(_) => {
                let i = self.focused(&all)?;
                self.deliver(input, &mut all[i])
            }
        }
    }

    fn deliver(&mut self, input: &Input, (id, w): &mut (Id, &mut (dyn Widget + '_))) -> Option<(Id, Reply)> {
        let reply = w.input(input);
        if reply == Reply::Ignored {
            return None;
        }
        self.focus = Some(*id);
        self.revealed = None; // back to what is being typed in, if the wheel had left it
        Some((*id, reply))
    }

    fn key(&mut self, input: &Input, key: &KeyEvent, all: &mut [(Id, &mut (dyn Widget + '_))]) -> Option<(Id, Reply)> {
        let focused = self.focused(all);
        if let Some(i) = focused
            && let Some(used) = self.deliver(input, &mut all[i])
        {
            return Some(used);
        }
        let arrow = if is_key(key, "up") {
            -1
        } else if is_key(key, "down") {
            1
        } else {
            0
        };
        if arrow != 0
            && let Some(id) = self.step(all, arrow, false)
        {
            return Some((id, Reply::Used));
        }
        let page = i32::from(self.area.height.max(2) - 1);
        let lines = if is_key(key, "pageup") {
            -page
        } else if is_key(key, "pagedown") {
            page
        } else {
            arrow as i32
        };
        (lines != 0 && self.scroll_by(lines)).then_some(())?;
        Some((all[focused?].0, Reply::Used))
    }

    fn mouse(&mut self, mouse: &MouseEvent, all: &mut [(Id, &mut (dyn Widget + '_))]) -> Option<(Id, Reply)> {
        let inside = self.area.contains(Position::new(mouse.column, mouse.row));
        // To the coordinates of the taller canvas the rows were drawn on.
        let mouse = MouseEvent { row: mouse.row.saturating_add(self.scroll), ..*mouse };
        let at = Position::new(mouse.column, mouse.row);
        let input = Input::Mouse(mouse);
        match mouse.kind {
            MouseEventKind::Down(button) if inside => {
                let (id, w) = all.iter_mut().find(|(_, w)| w.focusable() && w.hit(at))?;
                if button == MouseButton::Left {
                    // No scrolling to the clicked widget: it would move from under the mouse.
                    (self.focus, self.revealed, self.dragging) = (Some(*id), Some(*id), true);
                }
                let reply = w.input(&input);
                Some((*id, if reply == Reply::Ignored { Reply::Used } else { reply }))
            }
            MouseEventKind::Drag(_) | MouseEventKind::Up(_) if self.dragging => {
                self.dragging = matches!(mouse.kind, MouseEventKind::Drag(_));
                let (id, w) = &mut all[self.focused(all)?];
                let reply = w.input(&input);
                (reply != Reply::Ignored).then_some((*id, reply))
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if inside => {
                if let Some((id, w)) = all.iter_mut().find(|(_, w)| w.hit(at)) {
                    let reply = w.input(&input);
                    if reply != Reply::Ignored {
                        return Some((*id, reply));
                    }
                }
                let lines = if mouse.kind == MouseEventKind::ScrollUp { -3 } else { 3 };
                self.scroll_by(lines).then_some(())?;
                Some((all[self.focused(all)?].0, Reply::Used))
            }
            _ => None,
        }
    }

    pub fn focus_next(&mut self, mut rows: Vec<Row<'_, Id>>) {
        self.step(&widgets(&mut rows), 1, true);
    }
}

// ---------------------------------------------------------------- boxes and footer

/// A box in the middle of `area`, at most `width` × `height` with its border: clears what is
/// behind it, draws a rounded accent border with the title, and returns the inside (one column of
/// padding left and right).
pub fn modal(c: &mut Canvas, area: Rect, width: u16, height: u16, title: Line) -> Rect {
    let (width, height) = (width.min(area.width), height.min(area.height));
    let rect = Rect::new(area.x + (area.width - width) / 2, area.y + (area.height - height) / 2, width, height);
    clear(c, rect);
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .padding(Padding::horizontal(1));
    if title.width() > 0 {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(title.spans.into_iter().map(|s| Span { style: title.style.patch(s.style), ..s }));
        spans.push(Span::raw(" "));
        block = block.title(Line::from(spans).style(bold()));
    }
    let inside = block.inner(rect).intersection(c.area());
    c.render(block, rect);
    inside
}

/// Empty the cells, including a wide character that reaches into them from the left.
fn clear(c: &mut Canvas, area: Rect) {
    let area = area.intersection(c.area());
    if area.left() > c.area().left() {
        for y in area.top()..area.bottom() {
            let cell = &mut c.buf[(area.left() - 1, y)];
            if cell.symbol().width() > 1 {
                cell.set_symbol(" ");
            }
        }
    }
    c.render(Clear, area);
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
pub fn draw_footer(c: &mut Canvas, area: Rect, bindings: &[Binding]) -> Vec<(Rect, &'static str)> {
    let area = area.intersection(c.area());
    let mut drawn = Vec::new();
    let mut x = area.x;
    for b in bindings.iter().take_while(|_| !area.is_empty()) {
        let width = (width_of(b.shown) + width_of(b.what) + 2) as u16;
        if x.saturating_add(width) > area.right() {
            break;
        }
        let at = Rect::new(x, area.y, width, 1);
        let key = styled(b.shown, bold().fg(ACCENT));
        c.line(at, Line::from(vec![Span::raw(" "), key, Span::raw(" "), Span::raw(b.what)]));
        drawn.push((at, b.key));
        x = x.saturating_add(width + 1);
    }
    drawn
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

fn severity_colour(severity: Severity) -> Color {
    Color::Indexed(match severity {
        Severity::Info => 2,
        Severity::Warning => 3,
        Severity::Error => 1,
    })
}

/// Stacked in the bottom right corner of `area`, the newest at the bottom, each with a coloured
/// edge and at most 60 columns wide. Returns where each one was drawn (None if there was no room).
pub fn draw_toasts(c: &mut Canvas, area: Rect, toasts: &[Toast]) -> Vec<Option<Rect>> {
    let area = area.intersection(c.area());
    let mut drawn = vec![None; toasts.len()];
    let widest = area.width.min(60);
    let mut bottom = area.bottom();
    for (i, toast) in toasts.iter().enumerate().rev() {
        let colour = severity_colour(toast.severity);
        let mut text = Text::from(toast.text.as_str());
        if let Some(title) = &toast.title {
            text.lines.insert(0, Line::from(styled(title.as_str(), bold().fg(colour))));
        }
        // The edge and a space before the text, a space after it.
        let natural = text.lines.iter().map(Line::width).max().unwrap_or(0) + 3;
        let width = u16::try_from(natural).unwrap_or(u16::MAX).min(widest);
        if width < 4 {
            break;
        }
        let room = bottom - area.y;
        let mut height = wrapped_height(&text, width - 3);
        // The newest is shown even if it has to be cut: an error must not just vanish.
        if height > room && i + 1 < toasts.len() {
            break;
        }
        height = height.min(room);
        if height == 0 {
            break;
        }
        let rect = Rect::new(area.right() - width, bottom - height, width, height);
        clear(c, rect);
        for y in rect.top()..rect.bottom() {
            c.line(Rect::new(rect.x, y, 1, 1), styled("▌", colour));
        }
        draw_wrapped(c, Rect::new(rect.x + 2, rect.y, width - 3, height), &text);
        drawn[i] = Some(rect);
        bottom = rect.y.saturating_sub(1).max(area.y);
    }
    drawn
}

/// The lines of the notification strip, without its edge: the newest toast, any count of older ones
/// and `ctrl+g dismiss`. One line if the message fits (the hint gives way to it), else wrapped to at
/// most `rows`, with "…" if even that is too short.
fn strip_lines(toasts: &[Toast], width: usize, rows: usize) -> Vec<Line<'static>> {
    let Some(toast) = toasts.last().filter(|_| width > 0 && rows > 0) else { return vec![] };
    let mut spans = Vec::new();
    if let Some(title) = &toast.title {
        spans.push(styled(format!("{title}: "), bold().fg(severity_colour(toast.severity))));
    }
    spans.push(Span::raw(toast.text.trim_end().replace("\r\n", " ").replace('\n', " ")));

    let older = toasts.len() - 1;
    let count = (older > 0).then(|| styled(format!(" (+{older})"), dim()));
    let hint = [Span::raw(" "), styled("ctrl+g", bold().fg(ACCENT)), styled(" dismiss", dim())];
    let with_hint: Vec<Span> = std::iter::once(Span::raw(" ")).chain(count.clone()).chain(hint).collect();
    let short: Vec<Span> = count.into_iter().collect();
    let total = |spans: &[Span]| spans.iter().map(|s| width_of(&s.content)).sum::<usize>();
    let needed = total(&spans);
    let fits = |tail: &[Span]| needed + total(tail) <= width;
    let tail = if fits(&with_hint) || (!fits(&short) && width >= total(&with_hint) + 18) {
        with_hint
    } else if fits(&short) || width >= total(&short) + 8 {
        short
    } else {
        vec![]
    };
    let room = width.saturating_sub(total(&tail));

    let message = Text::from(Line::from(spans));
    let mut lines: Vec<Line> = if needed <= room || rows == 1 {
        message.lines
    } else {
        let wrapped = visual_lines(&message, u16::try_from(width).unwrap_or(u16::MAX));
        // What is left over goes on the last line, to be cut there.
        let (whole, last) = wrapped.split_at(wrapped.len().min(rows) - 1);
        let line = |parts: &[Visual]| {
            Line::from_iter(parts.iter().flat_map(|v| &v.pieces).map(|&(g, style)| styled(symbol(g).to_owned(), style)))
        };
        whole.iter().map(|v| line(std::slice::from_ref(v))).chain([line(last)]).collect()
    };
    if lines.len() < rows && lines.last().is_some_and(|l| total(&l.spans) > room) {
        lines.push(Line::default());
    }
    if let Some(last) = lines.last_mut() {
        let mut line = cut(last, room);
        line.spans.push(Span::raw(" ".repeat(room - total(&line.spans))));
        line.spans.extend(tail);
        *last = line;
    }
    lines
}

/// Columns left of the strip's text: the coloured edge and a space.
const STRIP_EDGE: u16 = 2;

/// Rows `draw_toast_strip` needs at this width, at most `most`. At least one, also without a toast:
/// the row is reserved so that a short one coming or going moves nothing.
pub fn toast_strip_height(toasts: &[Toast], width: u16, most: u16) -> u16 {
    (strip_lines(toasts, width.saturating_sub(STRIP_EDGE).into(), most.into()).len() as u16).max(1)
}

/// The notification strip for when a modal is open, keeping toasts off modal buttons: the newest
/// toast with its severity edge, wrapped to the rows of `area`.
pub fn draw_toast_strip(c: &mut Canvas, area: Rect, toasts: &[Toast]) -> Vec<Option<Rect>> {
    let area = area.intersection(c.area());
    let mut drawn = vec![None; toasts.len()];
    let (Some(toast), Some(at)) = (toasts.last(), drawn.last_mut()) else { return drawn };
    if area.is_empty() {
        return drawn;
    }
    clear(c, area);
    let text = Rect { x: area.x + STRIP_EDGE.min(area.width), width: area.width.saturating_sub(STRIP_EDGE), ..area };
    for y in area.top()..area.bottom() {
        c.line(Rect::new(area.x, y, 1, 1), styled("▌", severity_colour(toast.severity)));
    }
    for (y, line) in (area.top()..area.bottom()).zip(strip_lines(toasts, text.width.into(), area.height.into())) {
        c.line(Rect { y, height: 1, ..text }, line);
    }
    *at = Some(area);
    drawn
}

/// Tables are laid out before their width on screen is known: this fits an 80 column terminal.
const TABLE_WIDTH: usize = 68;

/// A quote or list item around the current line.
struct Indent {
    /// The bullet, number or bar, until the first line inside has been written.
    marker: Option<String>,
    rest: String,
}

/// Column alignments, and the finished cells by row.
type Table = (Vec<ColumnAlign>, Vec<Vec<Vec<Span<'static>>>>);

#[derive(Default)]
struct Markdown {
    out: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    styles: Vec<Style>,
    indents: Vec<Indent>,
    /// The next number of each open list, None for bullets.
    lists: Vec<Option<u64>>,
    /// The address of the open link and its text so far.
    link: Option<(String, String)>,
    /// The collected text of a code or HTML block.
    block: Option<String>,
    table: Option<Table>,
}

impl Markdown {
    fn style(&self) -> Style {
        self.styles.iter().fold(Style::new(), |style, s| style.patch(*s))
    }

    /// The quote bars, bullet and indentation a new line starts with.
    fn prefix(&mut self) -> String {
        self.indents.iter_mut().map(|i| i.marker.take().unwrap_or_else(|| i.rest.clone())).collect()
    }

    fn push(&mut self, text: &str, style: Style) {
        let text = text.replace('\t', "    ");
        if let Some((_, seen)) = &mut self.link {
            seen.push_str(&text);
        }
        if self.spans.is_empty() && self.table.is_none() {
            let prefix = self.prefix();
            if !prefix.is_empty() {
                self.spans.push(Span::raw(prefix));
            }
        }
        self.spans.push(styled(text, style));
    }

    fn flush(&mut self) {
        if self.table.is_none() && !self.spans.is_empty() {
            self.out.push(Line::from(std::mem::take(&mut self.spans)));
        }
    }

    /// Start a block: on a new line, with an empty one before it unless it starts a quote or list item.
    fn block(&mut self) {
        self.flush();
        if self.out.is_empty() || self.indents.last().is_some_and(|i| i.marker.is_some()) {
            return;
        }
        let bars: String = self.indents.iter().map(|i| i.rest.as_str()).collect();
        self.out.push(Line::from(bars.trim_end().to_string()));
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => self.block(),
            Tag::Heading { level, .. } => {
                self.block();
                let style = bold().fg(ACCENT);
                let first = level == pulldown_cmark::HeadingLevel::H1;
                self.styles.push(if first { style.add_modifier(Modifier::UNDERLINED) } else { style });
            }
            Tag::BlockQuote(_) => {
                self.block();
                self.indents.push(Indent { marker: Some("│ ".into()), rest: "│ ".into() });
            }
            Tag::CodeBlock(_) | Tag::HtmlBlock => {
                self.block();
                self.block = Some(String::new());
            }
            Tag::List(number) => {
                if self.lists.is_empty() {
                    self.block();
                }
                self.flush();
                self.lists.push(number);
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ => "• ".to_string(),
                };
                let rest = " ".repeat(width_of(&marker));
                self.indents.push(Indent { marker: Some(marker), rest });
            }
            Tag::Table(columns) => {
                self.block();
                self.table = Some((columns, Vec::new()));
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some((_, rows)) = &mut self.table {
                    rows.push(Vec::new());
                }
            }
            Tag::Emphasis => self.styles.push(Style::new().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.styles.push(bold()),
            Tag::Strikethrough => self.styles.push(Style::new().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.link = Some((dest_url.into_string(), String::new()));
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush(),
            TagEnd::Heading(_) => {
                self.flush();
                self.styles.pop();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.indents.pop();
            }
            TagEnd::CodeBlock | TagEnd::HtmlBlock => {
                let code = tag == TagEnd::CodeBlock;
                let (indent, style) = if code { ("  ", Style::new().fg(Color::Cyan)) } else { ("", Style::new()) };
                for line in self.block.take().unwrap_or_default().trim_end_matches('\n').split('\n') {
                    self.push(&format!("{indent}{line}"), style);
                    self.flush();
                }
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
            }
            TagEnd::Item => {
                // An empty item still shows its bullet.
                if self.indents.last().is_some_and(|i| i.marker.is_some()) {
                    self.push("", Style::new());
                }
                self.flush();
                self.indents.pop();
            }
            TagEnd::TableCell => {
                if let Some(row) = self.table.as_mut().and_then(|(_, rows)| rows.last_mut()) {
                    row.push(std::mem::take(&mut self.spans));
                }
            }
            TagEnd::Table => self.table(),
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link | TagEnd::Image => {
                if let Some((url, text)) = self.link.take()
                    && url != text
                    && url.strip_prefix("mailto:") != Some(text.as_str())
                    && !url.is_empty()
                {
                    self.push(&format!(" ({url})"), dim());
                }
            }
            _ => {}
        }
    }

    /// Aligned columns with a rule under the header; the widest are wrapped until all fit.
    fn table(&mut self) {
        let Some((aligns, rows)) = self.table.take() else { return };
        let cells: Vec<Vec<Vec<(String, Style)>>> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| {
                        let pieces = |s: &Span| {
                            let style = s.style;
                            clusters(&s.content).into_iter().map(move |g| (g.to_string(), style)).collect::<Vec<_>>()
                        };
                        cell.iter().flat_map(pieces).collect()
                    })
                    .collect()
            })
            .collect();
        let mut widths = vec![1; aligns.len()];
        for row in &cells {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(cell.iter().map(|p| cluster_width(&p.0)).sum());
            }
        }
        let room = TABLE_WIDTH.saturating_sub(2 * aligns.len().saturating_sub(1));
        while widths.iter().sum::<usize>() > room {
            match widths.iter_mut().max() {
                Some(widest) if *widest > 4 => *widest -= 1,
                _ => break,
            }
        }
        let prefix = self.prefix();
        let line = |out: &mut Vec<Line<'static>>, spans: Vec<Span<'static>>| {
            let mut all = if prefix.is_empty() { Vec::new() } else { vec![Span::raw(prefix.clone())] };
            all.extend(spans);
            out.push(Line::from(all));
        };
        for (n, row) in cells.iter().enumerate() {
            let wrapped: Vec<Vec<Range<usize>>> = row
                .iter()
                .zip(&widths)
                .map(|(cell, &w)| wrap(&cell.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), w, w))
                .collect();
            for i in 0..wrapped.iter().map(Vec::len).max().unwrap_or(0) {
                let mut spans = Vec::new();
                for (column, &width) in widths.iter().enumerate() {
                    let cell = row.get(column).map_or(&[][..], Vec::as_slice);
                    let range = wrapped.get(column).and_then(|lines| lines.get(i)).cloned().unwrap_or(0..0);
                    let mut part = &cell[range];
                    while part.last().is_some_and(|p| p.0 == " ") {
                        part = &part[..part.len() - 1];
                    }
                    let used: usize = part.iter().map(|p| cluster_width(&p.0)).sum();
                    let spare = width.saturating_sub(used);
                    let before = match aligns[column] {
                        ColumnAlign::Right => spare,
                        ColumnAlign::Center => spare / 2,
                        _ => 0,
                    };
                    let gap = if column == 0 { 0 } else { 2 };
                    spans.push(Span::raw(" ".repeat(gap + before)));
                    let head = if n == 0 { bold() } else { Style::new() };
                    for run in part.chunk_by(|a, b| a.1 == b.1) {
                        let text: String = run.iter().map(|p| p.0.as_str()).collect();
                        spans.push(styled(text, head.patch(run[0].1)));
                    }
                    if column + 1 < widths.len() {
                        spans.push(Span::raw(" ".repeat(spare - before)));
                    }
                }
                line(&mut self.out, spans);
            }
            if n == 0 {
                let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
                line(&mut self.out, vec![styled(rule.join("  "), dim())]);
            }
        }
    }
}

/// Markdown as styled text: headings, paragraphs, emphasis, inline code, code blocks, nested bullet
/// and numbered lists, quotes, tables (as aligned columns), rules, and links as their text with the
/// address after it if it differs. Raw HTML is shown as it is written.
pub fn markdown(source: &str) -> Text<'static> {
    let mut md = Markdown::default();
    for event in Parser::new_ext(source, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH) {
        match event {
            Event::Start(tag) => md.start(tag),
            Event::End(tag) => md.end(tag),
            Event::Text(text) | Event::Html(text) if md.block.is_some() => {
                md.block.iter_mut().for_each(|block| block.push_str(&text));
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => md.push(&text, md.style()),
            Event::Code(code) => md.push(&code, md.style().fg(Color::Cyan)),
            Event::SoftBreak => md.push(" ", md.style()),
            Event::HardBreak => md.flush(),
            Event::Rule => {
                md.block();
                md.push(&"─".repeat(40), dim());
                md.flush();
            }
            _ => {}
        }
    }
    md.flush();
    Text::from(md.out)
}

/// Joined with " · ", leaving out empty parts.
pub fn dotted<S: AsRef<str>>(parts: &[S]) -> String {
    parts.iter().map(AsRef::as_ref).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ")
}

pub fn styled(text: impl Into<String>, style: impl Into<Style>) -> Span<'static> {
    Span::styled(text.into(), style)
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::widgets::{Button, List, ScrollText, TextArea, TextInput};
    use super::*;

    pub fn canvas(width: u16, height: u16) -> Canvas {
        Canvas::new(Rect::new(0, 0, width, height))
    }

    /// The canvas as text, one string per line, without trailing spaces.
    pub fn screen(c: &Canvas) -> Vec<String> {
        let area = c.area();
        (area.top()..area.bottom())
            .map(|y| {
                let (mut line, mut hidden) = (String::new(), 0);
                for x in area.left()..area.right() {
                    if hidden > 0 {
                        hidden -= 1;
                        continue;
                    }
                    let symbol = c.buf[(x, y)].symbol();
                    hidden = symbol.width().saturating_sub(1);
                    line.push_str(symbol);
                }
                line.trim_end().to_string()
            })
            .collect()
    }

    pub fn key(name: &str) -> Input {
        Input::Key(parse_key(name).unwrap())
    }

    pub fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Input {
        Input::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE })
    }

    pub fn click(column: u16, row: u16) -> Input {
        mouse(MouseEventKind::Down(MouseButton::Left), column, row)
    }

    fn wrapped(text: &str, width: u16) -> Vec<String> {
        let text = Text::from(text);
        let mut c = canvas(width, 12);
        let all = c.area();
        draw_wrapped(&mut c, all, &text);
        let mut lines = screen(&c);
        lines.truncate(wrapped_height(&text, width).into());
        assert!(screen(&c)[lines.len()..].iter().all(String::is_empty), "drawn below the height");
        lines
    }

    #[test]
    fn wraps_at_words_keeping_indentation_and_breaking_long_words() {
        assert_eq!(wrapped("one two three", 8), ["one two", "three"]);
        assert_eq!(wrapped("one two   ", 7), ["one two"]);
        assert_eq!(wrapped("  indented line", 10), ["  indented", "line"]);
        assert_eq!(wrapped("    abcdefgh", 6), ["    ab", "cdefgh"]);
        assert_eq!(wrapped("a abcdefghij", 5), ["a", "abcde", "fghij"]);
        assert_eq!(wrapped("a\n\nb", 5), ["a", "", "b"]);
    }

    #[test]
    fn wraps_by_display_columns_without_splitting_clusters() {
        assert_eq!(wrapped("äiti ääni", 5), ["äiti", "ääni"]);
        assert_eq!(wrapped("漢字漢字漢", 5), ["漢字", "漢字", "漢"]);
        let family = "👨\u{200d}👩\u{200d}👧";
        assert_eq!(wrapped(&format!("{family}{family}{family}"), 4), [format!("{family}{family}"), family.into()]);
        assert_eq!(wrapped("a\u{308}a\u{308}a\u{308}", 2), ["a\u{308}a\u{308}", "a\u{308}"]);
    }

    #[test]
    fn narrow_areas_never_panic_and_height_matches() {
        let text = Text::from(vec![Line::from("漢 abc 👨\u{200d}👩 ä"), Line::from(vec!["• ".into(), "x y z".into()])]);
        for width in 0..5 {
            let height = wrapped_height(&text, width);
            assert_eq!(height == 0, width == 0);
            let mut c = canvas(width, height + 1);
            let all = c.area();
            draw_wrapped(&mut c, all, &text);
            assert_eq!(screen(&c).last().map(String::as_str), Some(""));
        }
        // An area that reaches outside the canvas is clipped, not shifted.
        let mut c = canvas(3, 1);
        draw_wrapped(&mut c, Rect::new(1, 0, 8, 4), &Text::from("abcdefgh ij"));
        assert_eq!(screen(&c), [" ab"]);
    }

    #[test]
    fn alignment_and_styles_are_drawn() {
        let mut c = canvas(9, 2);
        let text = Text::from(vec![Line::from("ab").centered(), Line::from(styled("cd", bold())).right_aligned()]);
        let all = c.area();
        draw_wrapped(&mut c, all, &text);
        assert_eq!(screen(&c), ["   ab", "       cd"]);
        assert!(c.buf[(7, 1)].modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn ellipsis_cuts_by_columns() {
        assert_eq!(ellipsis("short", 5), "short");
        assert_eq!(ellipsis("too long", 5), "too …");
        assert_eq!(ellipsis("two\r\nlines\n", 20), "two lines ");
        assert_eq!(ellipsis("漢字漢字", 6), "漢字…");
        assert_eq!(ellipsis("ääää", 3), "ää…");
        assert_eq!(ellipsis("abc", 1), "…");
        assert_eq!(ellipsis("abc", 0), "");
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Id {
        Name,
        Off,
        Save,
    }

    struct Form3 {
        name: TextInput,
        off: Button,
        save: Button,
    }

    impl Form3 {
        fn new() -> Self {
            let mut off = Button::new("Off");
            off.disabled = true;
            Form3 { name: TextInput::new("Ada", ""), off, save: Button::primary("Save") }
        }
        fn rows(&mut self) -> Vec<Row<'_, Id>> {
            let width = self.save.width();
            vec![
                text("Title"),
                field("Name", Id::Name, &mut self.name).gap(1),
                widget(Id::Off, &mut self.off),
                text("Some help that is long.").gap(3),
                row(vec![widget_cell(Constraint::Length(width), Id::Save, &mut self.save)]).right(),
            ]
        }
    }

    #[test]
    fn a_form_lays_out_its_rows() {
        let (mut w, mut form) = (Form3::new(), Form::new(Id::Name));
        assert_eq!(form.height(40, &w.rows()), 1 + 2 + 1 + 4 + 1);
        let mut c = canvas(40, 10);
        let all = c.area();
        form.draw(&mut c, all, w.rows());
        let lines = screen(&c);
        assert_eq!(lines[0], "Title");
        assert_eq!(lines[2], "Name                      Ada");
        assert_eq!(lines[8], format!("{}Save", " ".repeat(34)));
        assert_eq!(c.cursor, Some(Position::new(29, 2)));
    }

    #[test]
    fn focus_skips_disabled_widgets() {
        let (mut w, mut form) = (Form3::new(), Form::new(Id::Off));
        let mut c = canvas(40, 10);
        // While the focused widget is disabled, keys go to no other; Tab and the arrows go on from it.
        assert_eq!(form.input(&key("x"), w.rows()), None);
        for (press, expected) in [("tab", Id::Save), ("tab", Id::Name), ("backtab", Id::Save), ("up", Id::Name)] {
            assert_eq!(form.input(&key(press), w.rows()), Some((expected, Reply::Used)), "{press}");
        }
        assert_eq!(form.input(&key("down"), w.rows()), Some((Id::Save, Reply::Used)));
        assert_eq!(form.input(&key("down"), w.rows()), None);
        assert_eq!(form.input(&key("enter"), w.rows()), Some((Id::Save, Reply::Activated)));
        assert_eq!(form.input(&key("esc"), w.rows()), None);
        assert_eq!(form.input(&key("ctrl+s"), w.rows()), None);
        form.focus_next(w.rows());
        assert_eq!(form.focus, Some(Id::Name));
        let all = c.area();
        form.draw(&mut c, all, w.rows());
        assert_eq!(form.input(&click(2, 3), w.rows()), None, "the disabled button");
        assert_eq!(form.input(&click(36, 8), w.rows()), Some((Id::Save, Reply::Activated)));
        assert_eq!(form.focus, Some(Id::Save));
    }

    #[test]
    fn a_scrolled_form_follows_the_focus_and_translates_the_mouse() {
        let (mut w, mut form) = (Form3::new(), Form::new(Id::Name));
        let area = Rect::new(2, 1, 30, 4);
        let draw = |form: &mut Form<Id>, w: &mut Form3| {
            let mut c = canvas(34, 6);
            form.draw(&mut c, area, w.rows());
            c
        };
        let c = draw(&mut form, &mut w);
        assert_eq!(screen(&c)[1], format!("  Title{}┃", " ".repeat(24)));
        assert_eq!(c.cursor, Some(Position::new(30, 3)));

        form.input(&key("tab"), w.rows());
        let c = draw(&mut form, &mut w);
        assert!(screen(&c)[4].contains("▸ Save ◂"), "{:?}", screen(&c));
        assert_eq!(c.cursor, None);
        // Where the button is on screen, not where it is among the rows.
        let x = screen(&c)[4].find('S').map(|i| screen(&c)[4][..i].chars().count() as u16).unwrap();
        assert_eq!(form.input(&click(x, 4), w.rows()), Some((Id::Save, Reply::Activated)));
        // The same place outside the form is nobody's.
        assert_eq!(form.input(&click(x, 5), w.rows()), None);

        // The wheel moves away without the next draw snapping back; typing returns.
        for _ in 0..4 {
            form.input(&mouse(MouseEventKind::ScrollUp, 3, 2), w.rows());
        }
        assert!(screen(&draw(&mut form, &mut w))[1].starts_with("  Title"));
        assert_eq!(form.input(&mouse(MouseEventKind::ScrollUp, 3, 2), w.rows()), None);
        form.input(&key("backtab"), w.rows());
        form.input(&mouse(MouseEventKind::ScrollDown, 3, 2), w.rows());
        form.input(&mouse(MouseEventKind::ScrollDown, 3, 2), w.rows());
        draw(&mut form, &mut w);
        form.input(&key("y"), w.rows());
        let c = draw(&mut form, &mut w);
        assert!(c.cursor.is_some_and(|at| area.contains(at)), "{:?}", screen(&c));
        assert_eq!(w.name.value, "Aday");
    }

    #[test]
    fn a_form_without_focusable_widgets_still_scrolls() {
        let mut form: Form<Id> = Form::new(Id::Name);
        let rows = || vec![text("a\nb\nc\nd")];
        let mut c = canvas(10, 2);
        let all = c.area();
        form.draw(&mut c, all, rows());
        assert_eq!(form.input(&key("down"), rows()), None);
        let all = c.area();
        form.draw(&mut c, all, rows());
        assert!(screen(&c)[0].starts_with('b'));
    }

    #[test]
    fn fill_rows_take_what_is_left_and_scrolling_widgets_shrink_into_it() {
        let mut list = List::default();
        list.set((0..50).map(|i| vec![Line::from(format!("row {i}"))]).collect());
        let mut long = ScrollText::default();
        long.set(Text::from("x\n".repeat(30)));
        let mut area = TextArea::new("");
        let mut form = Form::new(0);
        let mut c = canvas(20, 20);
        let rows = vec![
            text("top"),
            widget(0, &mut list).fill(),
            widget(1, &mut long).fill(),
            widget(2, &mut area).fill(),
            text("bottom"),
        ];
        let all = c.area();
        form.draw(&mut c, all, rows);
        let lines = screen(&c);
        // 18 lines for three widgets needing at least 3, 3 and 4: 8 spare, shared 3, 3, 2.
        assert!(lines[1].starts_with("▸ row 0"), "{lines:?}");
        assert!(lines[6].starts_with("  row 5") && lines[7].starts_with('x'), "{lines:?}");
        assert_eq!(lines[19], "bottom");
    }

    #[test]
    fn narrow_and_empty_areas_do_not_panic() {
        let mut w = Form3::new();
        let mut form = Form::new(Id::Name);
        for width in 0..4 {
            for height in 0..3 {
                let mut c = canvas(width, height);
                let all = c.area();
                form.draw(&mut c, all, w.rows());
                form.input(&key("tab"), w.rows());
                form.input(&click(0, 0), w.rows());
                let inside = modal(&mut c, Rect::new(0, 0, width, height), 30, 10, Line::from("Title"));
                assert!(inside.width <= width);
                draw_footer(&mut c, Rect::new(0, 0, width, height), &[binding("q", "quit")]);
                draw_toasts(&mut c, Rect::new(0, 0, width, height), &[Toast::new(Severity::Info, "hi", 1.0)]);
                let long =
                    [Toast::new(Severity::Info, "hi", 1.0), Toast::new(Severity::Error, "漢字 word ".repeat(9), 1.0)];
                assert!(toast_strip_height(&long, width, height) <= height.max(1));
                draw_toast_strip(&mut c, Rect::new(0, 0, width, height), &long);
            }
        }
    }

    #[test]
    fn a_modal_is_centred_and_clears_what_is_behind() {
        let mut c = canvas(12, 5);
        let all = c.area();
        draw_wrapped(&mut c, all, &Text::from("漢漢漢漢漢漢\n".repeat(5)));
        let all = c.area();
        let inside = modal(&mut c, all, 10, 3, Line::from("T"));
        assert_eq!(inside, Rect::new(3, 2, 6, 1));
        assert_eq!(screen(&c)[1..4], [" ╭ T ─────╮", " │        │", " ╰────────╯"]);
    }

    #[test]
    fn the_footer_reports_where_each_key_is() {
        let mut c = canvas(20, 1);
        let meeting = Binding { key: "M", shown: "shift+m", what: "meet" };
        let all = c.area();
        let drawn = draw_footer(&mut c, all, &[binding("q", "quit"), meeting.clone(), binding("s", "settings")]);
        // What doesn't fit whole is left out.
        assert_eq!(screen(&c), [" q quit"]);
        assert_eq!(drawn, [(Rect::new(0, 0, 7, 1), "q")]);
        let mut c = canvas(30, 1);
        let all = c.area();
        let drawn = draw_footer(&mut c, all, &[binding("q", "quit"), meeting]);
        assert_eq!(screen(&c), [" q quit  shift+m meet"]);
        assert_eq!(drawn[1], (Rect::new(8, 0, 13, 1), "M"));
    }

    #[test]
    fn toasts_stack_from_the_bottom_newest_last() {
        let mut c = canvas(80, 10);
        let mut old = Toast::new(Severity::Warning, "old", 1.0);
        old.title = Some("Meeting".into());
        let new = Toast::new(Severity::Error, "word ".repeat(30), 1.0);
        let all = c.area();
        let at = draw_toasts(&mut c, all, &[old.clone(), new.clone()]);
        assert_eq!(at, [Some(Rect::new(70, 4, 10, 2)), Some(Rect::new(20, 7, 60, 3))]);
        assert!(screen(&c)[4].ends_with("▌ Meeting"));
        // No room for the older one; the newest is cut rather than dropped.
        let mut c = canvas(30, 2);
        let all = c.area();
        let at = draw_toasts(&mut c, all, &[old, new]);
        assert_eq!(at, [None, Some(Rect::new(0, 0, 30, 2))]);
    }

    #[test]
    fn toast_strip_shows_newest_count_and_dismiss_hint_on_one_line() {
        let mut c = canvas(80, 1);
        let first = Toast::new(Severity::Info, "earlier", 1.0);
        let mut second = Toast::new(Severity::Error, "line one\nline two", 1.0);
        second.title = Some("Update".into());
        let all = c.area();
        let at = draw_toast_strip(&mut c, all, &[first, second.clone()]);
        assert_eq!(at, [None, Some(all)]);
        let line = &screen(&c)[0];
        assert!(line.starts_with("▌ Update: line one line two"), "{line:?}");
        assert!(line.ends_with("(+1) ctrl+g dismiss"), "{line:?}");

        // Narrow terminal drops the hint to keep the message readable.
        let mut c = canvas(20, 1);
        let all = c.area();
        let at = draw_toast_strip(&mut c, all, &[second]);
        assert_eq!(at, [Some(all)]);
        assert!(screen(&c)[0].starts_with("▌ Update: line one"), "{:?}", screen(&c));
    }

    /// The strip as tall as it wants to be, in an 80 column terminal.
    fn strip(toasts: &[Toast], most: u16) -> Vec<String> {
        let mut c = canvas(80, toast_strip_height(toasts, 80, most));
        let all = c.area();
        draw_toast_strip(&mut c, all, toasts);
        screen(&c)
    }

    #[test]
    fn toast_strip_grows_only_for_what_does_not_fit_on_a_line() {
        assert_eq!(toast_strip_height(&[], 80, 4), 1);
        let toast = |text: &str| Toast::new(Severity::Error, text, 1.0);
        for (len, hint) in [(62, true), (63, false), (78, false)] {
            let lines = strip(&[toast(&"x".repeat(len))], 4);
            assert_eq!(lines.len(), 1, "{len}");
            assert!(lines[0].contains(&"x".repeat(len)));
            assert_eq!(lines[0].ends_with("ctrl+g dismiss"), hint, "{len}");
        }
        // The hint gets a line of its own if the last one is full.
        let lines = strip(&[toast(&"x".repeat(156))], 4);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2].split_whitespace().collect::<Vec<_>>(), ["▌", "ctrl+g", "dismiss"]);

        // Every word of a long message can be read, and every line has the edge.
        let words: Vec<String> = (0..35).map(|i| format!("word{i}")).collect();
        let lines = strip(&[toast("older"), toast(&words.join(" "))], 4);
        assert!((3..=4).contains(&lines.len()), "{lines:?}");
        assert!(lines.iter().all(|l| l.starts_with("▌ ")), "{lines:?}");
        assert!(lines.last().unwrap().ends_with("(+1) ctrl+g dismiss"), "{lines:?}");
        let shown = lines.join(" ");
        assert!(words.iter().all(|w| shown.split_whitespace().any(|s| s == w)), "{lines:?}");

        // Longer still: cut, and it says so.
        let lines = strip(&[toast(&"漢字 word ".repeat(100))], 4);
        assert_eq!(lines.len(), 4);
        assert!(lines[3].contains('…') && lines[3].ends_with("ctrl+g dismiss"), "{lines:?}");
    }

    fn plain(source: &str) -> Vec<String> {
        markdown(source).lines.iter().map(Line::to_string).collect()
    }

    #[test]
    fn markdown_of_a_meeting_summary() {
        let summary = "## Decisions\n\nWe ship **Friday**, see [notes](https://x.test/n) and <b>this</b>.\n\
            \n- Budget\n  - *Q1* is `fixed`\n  - second\n- Hiring\n\n3. three\n4. four\n\n\
            > quoted\n> more\n\n```\nlet a = 1;\n\n\tb\n```\n---\n\n\
            | Who | What | n |\n|---|---|--:|\n| Ada | write | 1 |\n| Jyrki Väänänen | test | 22 |\n";
        assert_eq!(
            plain(summary),
            [
                "Decisions",
                "",
                "We ship Friday, see notes (https://x.test/n) and <b>this</b>.",
                "",
                "• Budget",
                "  • Q1 is fixed",
                "  • second",
                "• Hiring",
                "",
                "3. three",
                "4. four",
                "",
                "│ quoted more",
                "",
                "  let a = 1;",
                "  ",
                "      b",
                "",
                &"─".repeat(40),
                "",
                "Who             What    n",
                "──────────────  ─────  ──",
                "Ada             write   1",
                "Jyrki Väänänen  test   22",
            ]
        );
        let text = markdown(summary);
        let style = |wanted: &str| {
            text.lines.iter().flat_map(|l| &l.spans).find(|s| s.content == wanted).map(|s| s.style).unwrap()
        };
        assert!(style("Friday").add_modifier.contains(Modifier::BOLD));
        assert!(style("Q1").add_modifier.contains(Modifier::ITALIC));
        assert!(style("Decisions").add_modifier.contains(Modifier::BOLD));
        assert!(style("Who").add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn markdown_edge_cases() {
        assert_eq!(plain(""), Vec::<String>::new());
        assert_eq!(plain("<https://a.test> <a@b.test>"), ["https://a.test a@b.test"]);
        assert_eq!(plain("- one\n\n  again\n\n- two\n-"), ["• one", "", "  again", "• two", "• "]);
        assert_eq!(plain("a  \nb\n\n<div>\nraw\n</div>"), ["a", "b", "", "<div>", "raw", "</div>"]);
    }

    #[test]
    fn markdown_wraps_lists_and_wide_tables_readably() {
        let list = markdown("- alpha beta gamma\n\n> delta epsilon");
        let mut c = canvas(10, 8);
        let all = c.area();
        draw_wrapped(&mut c, all, &list);
        assert_eq!(
            screen(&c)[..wrapped_height(&list, 10).into()],
            ["• alpha", "  beta", "  gamma", "", "│ delta", "│ epsilon"]
        );

        let cell = "word ".repeat(40);
        let table = markdown(&format!("| a | b |\n|-|-|\n| x | {cell} |"));
        assert!(table.lines.iter().all(|l| l.width() <= TABLE_WIDTH), "{table:?}");
        assert!(table.lines.len() > 4);
    }

    #[test]
    fn keys_and_dots() {
        assert!(is_key(&parse_key("M").unwrap(), "M"));
        assert!(!is_key(&parse_key("m").unwrap(), "M"));
        assert!(is_key(&KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), "backtab"));
        assert_eq!(dotted(&["a", "", "b"]), "a · b");
    }
}
