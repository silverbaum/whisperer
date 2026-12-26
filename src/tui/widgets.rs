//! The widgets. Each keeps its own state and remembers where it was drawn.

use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Text};

use super::ui::{
    ACCENT, Canvas, FIELD, Input, Reply, Widget, bold, cluster_width, clusters, cut, dim, draw_visual, is_key,
    scrollbar, styled, symbol, visual_lines, width_of, wrap, wrapped_height,
};

// ---------------------------------------------------------------- editing

#[derive(Clone, Copy)]
enum Motion {
    Left,
    Right,
    WordLeft,
    WordRight,
    Start,
    End,
}

enum Edit {
    Move(Motion),
    /// Delete from the cursor to there.
    Delete(Motion),
    Insert(char),
}

/// The keys that text fields share.
fn edit_key(key: &KeyEvent) -> Option<Edit> {
    use Edit::{Delete, Insert, Move};
    use Motion::*;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let word = ctrl || alt;
    Some(match key.code {
        KeyCode::Left => Move(if word { WordLeft } else { Left }),
        KeyCode::Right => Move(if word { WordRight } else { Right }),
        KeyCode::Home => Move(Start),
        KeyCode::End => Move(End),
        KeyCode::Backspace => Delete(if word { WordLeft } else { Left }),
        KeyCode::Delete => Delete(if word { WordRight } else { Right }),
        KeyCode::Char(c) if ctrl && !alt => match c {
            'a' => Move(Start),
            'e' => Move(End),
            'w' => Delete(WordLeft),
            'u' => Delete(Start),
            'k' => Delete(End),
            _ => return None,
        },
        KeyCode::Char('b') if alt && !ctrl => Move(WordLeft),
        KeyCode::Char('f') if alt && !ctrl => Move(WordRight),
        KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SUPER) => Insert(c),
        _ => return None,
    })
}

/// The line of `text` around byte `at`, without its newline.
fn line_at(text: &str, at: usize) -> Range<usize> {
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    start..text[at..].find('\n').map_or(text.len(), |i| at + i)
}

/// Where the clusters of a line of `text` start and end, so that the cursor never lands between a
/// letter and its accent or inside an emoji.
fn stops(text: &str, line: Range<usize>) -> impl Iterator<Item = usize> {
    let mut at = line.start;
    let ends = clusters(&text[line]).into_iter().map(move |g| {
        at += g.len();
        at
    });
    std::iter::once(at).chain(ends)
}

/// The first place the cursor can be at or after `at`.
fn snap(text: &str, at: usize) -> usize {
    let Some(at) = (at..text.len()).find(|&i| text.is_char_boundary(i)) else { return text.len() };
    stops(text, line_at(text, at)).find(|&stop| stop >= at).unwrap_or(text.len())
}

fn previous(text: &str, at: usize) -> usize {
    let line = line_at(text, at);
    if at == line.start {
        return at.saturating_sub(1);
    }
    stops(text, line).take_while(|&stop| stop < at).last().unwrap_or(0)
}

fn next(text: &str, at: usize) -> usize {
    let line = line_at(text, at);
    if at == line.end {
        return (at + 1).min(text.len());
    }
    stops(text, line).find(|&stop| stop > at).unwrap_or(text.len())
}

/// A grapheme cluster counts as part of a word if it contains a letter or digit (never a bare
/// zero-width VS16/ZWJ inside an emoji).
fn word_cluster(g: &str) -> bool {
    g.chars().any(char::is_alphanumeric)
}

fn word_left(text: &str, at: usize) -> usize {
    let parts = clusters(&text[..at]);
    let mut i = parts.len();
    while i > 0 && !word_cluster(parts[i - 1]) {
        i -= 1;
    }
    while i > 0 && word_cluster(parts[i - 1]) {
        i -= 1;
    }
    parts[..i].iter().map(|g| g.len()).sum()
}

fn word_right(text: &str, at: usize) -> usize {
    let parts = clusters(&text[at..]);
    let mut i = 0;
    while i < parts.len() && !word_cluster(parts[i]) {
        i += 1;
    }
    while i < parts.len() && word_cluster(parts[i]) {
        i += 1;
    }
    at + parts[..i].iter().map(|g| g.len()).sum::<usize>()
}

/// The place `column` columns into `part`, a stretch of `text`.
fn offset_at(text: &str, part: Range<usize>, column: usize) -> usize {
    let mut at = part.start;
    let mut x = 0;
    for g in clusters(&text[part]) {
        x += cluster_width(g);
        if x > column {
            break;
        }
        at += g.len();
    }
    at
}

fn left_click(mouse: &MouseEvent) -> Option<Position> {
    (mouse.kind == MouseEventKind::Down(MouseButton::Left)).then(|| Position::new(mouse.column, mouse.row))
}

/// -1 or 1 for the wheel.
fn wheel(mouse: &MouseEvent) -> Option<isize> {
    match mouse.kind {
        MouseEventKind::ScrollUp => Some(-1),
        MouseEventKind::ScrollDown => Some(1),
        _ => None,
    }
}

/// A key press, not a release.
fn pressed(input: &Input) -> Option<&KeyEvent> {
    match input {
        Input::Key(key) if key.kind != KeyEventKind::Release => Some(key),
        _ => None,
    }
}

/// Space or Enter, or a click on the widget at `area`: what presses a button.
fn presses(input: &Input, area: Rect) -> bool {
    match input {
        Input::Mouse(mouse) => left_click(mouse).is_some_and(|at| area.contains(at)),
        _ => pressed(input).is_some_and(|k| is_key(k, "enter") || is_key(k, "space")),
    }
}

// ---------------------------------------------------------------- text input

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
    /// A byte offset into `value`.
    cursor: usize,
    /// The first byte shown, when the value is wider than the field.
    first: usize,
    /// The field, and the text inside its padding.
    area: Rect,
    inner: Rect,
}

/// On one line: newlines and other control characters become spaces.
fn flat(text: &str) -> String {
    text.replace("\r\n", "\n").replace(char::is_control, " ")
}

impl TextInput {
    pub fn new(value: &str, placeholder: &str) -> Self {
        let mut input = TextInput { placeholder: placeholder.to_string(), ..Default::default() };
        input.set(value);
        input
    }
    /// Replace the text; the cursor goes to its end.
    pub fn set(&mut self, value: &str) {
        self.value = flat(value);
        (self.cursor, self.first) = (self.value.len(), 0);
    }

    /// The columns a cluster is shown in.
    fn columns(&self, g: &str) -> usize {
        if self.password { 1 } else { cluster_width(g) }
    }

    fn shown_width(&self, part: &str) -> usize {
        clusters(part).into_iter().map(|g| self.columns(g)).sum()
    }

    /// Where the longest stretch ending at `end` that fits in `room` columns starts.
    fn fits_before(&self, end: usize, room: usize) -> usize {
        let (mut start, mut used) = (end, 0);
        for g in clusters(&self.value[..end]).into_iter().rev() {
            used += self.columns(g);
            if used > room {
                break;
            }
            start -= g.len();
        }
        start
    }

    fn insert(&mut self, text: &str) -> Reply {
        let mut text: String = text.chars().filter(|c| !self.digits || c.is_ascii_digit()).collect();
        if self.max_len > 0 {
            let room = self.max_len.saturating_sub(self.value.chars().count());
            text = text.chars().take(room).collect();
        }
        if text.is_empty() {
            return Reply::Used;
        }
        self.value.insert_str(self.cursor, &text);
        self.cursor = snap(&self.value, self.cursor + text.len());
        Reply::Changed
    }

    fn target(&self, motion: Motion) -> usize {
        let (text, at) = (&self.value, self.cursor);
        match motion {
            Motion::Left => previous(text, at),
            Motion::Right => next(text, at),
            // Where the words are is nobody's business in a password.
            Motion::WordLeft if !self.password => word_left(text, at),
            Motion::WordRight if !self.password => word_right(text, at),
            Motion::WordLeft | Motion::Start => 0,
            Motion::WordRight | Motion::End => text.len(),
        }
    }

    fn click(&mut self, x: u16) {
        let column = usize::from(x.saturating_sub(self.inner.x));
        let mut used = 0;
        self.cursor = self.first;
        for g in clusters(&self.value[self.first..]) {
            used += self.columns(g);
            if used > column {
                break;
            }
            self.cursor += g.len();
        }
    }
}

impl Widget for TextInput {
    fn draw(&mut self, c: &mut Canvas, area: Rect, focused: bool) {
        self.area = Rect { height: area.height.min(1), ..area };
        let padded = self.area.width >= 3;
        self.inner =
            if padded { Rect { x: self.area.x + 1, width: self.area.width - 2, ..self.area } } else { self.area };
        if self.area.is_empty() {
            return;
        }
        c.buf.set_style(self.area.intersection(c.area()), Style::new().bg(FIELD));
        // The cursor after the last character can sit in the padding.
        let room = usize::from(self.inner.width) - usize::from(!padded);
        self.cursor = snap(&self.value, self.cursor);
        // Show the cursor, and don't leave room empty on the right while text is hidden on the left.
        let first = snap(&self.value, self.first).min(self.cursor);
        self.first = first.max(self.fits_before(self.cursor, room)).min(self.fits_before(self.value.len(), room));

        let mut style = if focused { bold() } else { Style::new() };
        if self.disabled {
            style = dim();
        }
        let mut text = String::new();
        if self.value.is_empty() {
            style = dim();
            text = cut(&Line::from(self.placeholder.as_str()), usize::from(self.inner.width)).to_string();
        } else {
            let mut used = 0;
            for g in clusters(&self.value[self.first..]) {
                used += self.columns(g);
                if used > usize::from(self.inner.width) {
                    break;
                }
                text.push_str(if self.password { "•" } else { symbol(g) });
            }
        }
        c.line(self.inner, styled(text, style));
        if focused && !self.disabled {
            let column = self.shown_width(&self.value[self.first..self.cursor]) as u16;
            let at = Position::new(self.inner.x + column, self.inner.y);
            c.cursor = c.area().contains(at).then_some(at);
        }
    }

    fn input(&mut self, input: &Input) -> Reply {
        if self.disabled {
            return Reply::Ignored;
        }
        // `value` is public and may have been replaced since.
        self.cursor = snap(&self.value, self.cursor);
        self.first = snap(&self.value, self.first);
        match input {
            Input::Paste(text) => self.insert(&flat(text)),
            Input::Mouse(mouse) => match left_click(mouse).filter(|at| self.hit(*at)) {
                Some(at) => {
                    self.click(at.x);
                    Reply::Used
                }
                None => Reply::Ignored,
            },
            Input::Key(_) => {
                let Some(key) = pressed(input) else { return Reply::Ignored };
                if is_key(key, "enter") {
                    return Reply::Activated;
                }
                match edit_key(key) {
                    Some(Edit::Insert(c)) => self.insert(c.encode_utf8(&mut [0; 4])),
                    Some(Edit::Move(motion)) => {
                        self.cursor = self.target(motion);
                        Reply::Used
                    }
                    Some(Edit::Delete(motion)) => {
                        let to = self.target(motion);
                        let range = to.min(self.cursor)..to.max(self.cursor);
                        if range.is_empty() {
                            return Reply::Used;
                        }
                        self.cursor = range.start;
                        self.value.replace_range(range, "");
                        self.cursor = snap(&self.value, self.cursor);
                        Reply::Changed
                    }
                    None => Reply::Ignored,
                }
            }
        }
    }
    fn focusable(&self) -> bool {
        !self.disabled
    }
    fn hit(&self, at: Position) -> bool {
        self.area.contains(at)
    }
}

// ---------------------------------------------------------------- text area

/// Undo steps kept; each is a copy of the text.
const UNDO_STEPS: usize = 200;

/// What an edit was, to undo a run of the same kind in one step.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Type,
    Erase,
    Other,
}

/// A stretch of the text shown on one line.
struct Segment {
    start: usize,
    end: usize,
    /// The line goes on in the next segment.
    soft: bool,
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
    text: String,
    /// A byte offset into `text`, and the other end of the selection.
    cursor: usize,
    anchor: Option<usize>,
    /// The first displayed line shown.
    scroll: usize,
    /// Scroll to the cursor on the next draw; not after the wheel.
    follow: bool,
    /// The column Up and Down aim for.
    goal: Option<usize>,
    /// (text, cursor)
    undo: Vec<(String, usize)>,
    redo: Vec<(String, usize)>,
    /// The kind of the last edit and where it left the cursor.
    last: Option<(Kind, usize)>,
    clipboard: String,
    area: Rect,
    /// Columns the text is wrapped to; 0 until drawn (no wrapping).
    width: usize,
    dragging: bool,
}

fn unix_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

impl TextArea {
    pub fn new(text: &str) -> Self {
        TextArea { text: unix_lines(text), ..Default::default() }
    }
    pub fn text(&self) -> String {
        self.text.clone()
    }
    /// Replace everything (can be undone); the cursor goes to the start.
    pub fn set(&mut self, text: &str) {
        let text = unix_lines(text);
        if text != self.text {
            self.edit(0..self.text.len(), &text, Kind::Other);
        }
        (self.cursor, self.anchor, self.scroll, self.last) = (0, None, 0, None);
        self.follow = true;
    }

    fn segments(&self, width: usize) -> Vec<Segment> {
        let width = if width == 0 { usize::MAX } else { width };
        let mut out = Vec::new();
        let mut at = 0;
        for line in self.text.split('\n') {
            let parts = clusters(line);
            let lines = wrap(&parts, width, width);
            let count = lines.len();
            for (n, range) in lines.into_iter().enumerate() {
                let start = at;
                at += parts[range].iter().map(|g| g.len()).sum::<usize>();
                out.push(Segment { start, end: at, soft: n + 1 < count });
            }
            at += 1;
        }
        out
    }

    /// The segment the cursor is shown on: at a wrap, the start of the next one.
    fn segment_of(&self, segments: &[Segment]) -> usize {
        segments.partition_point(|s| s.start <= self.cursor).saturating_sub(1)
    }

    /// The place closest to `column` on a segment, staying on it.
    fn place(&self, segment: &Segment, column: usize) -> usize {
        let at = offset_at(&self.text, segment.start..segment.end, column);
        if segment.soft && at == segment.end { previous(&self.text, at) } else { at }
    }

    fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor.filter(|&a| a != self.cursor)?;
        Some(anchor.min(self.cursor)..anchor.max(self.cursor))
    }

    /// Move the cursor, extending the selection or dropping it.
    fn go(&mut self, to: usize, select: bool) {
        self.anchor = if select { self.anchor.or(Some(self.cursor)) } else { None };
        (self.cursor, self.last) = (to, None);
    }

    /// Up (negative) or down by displayed lines.
    fn vertical(&mut self, by: isize, select: bool) {
        let segments = self.segments(self.width);
        let at = self.segment_of(&segments);
        let column = width_of(&self.text[segments[at].start..self.cursor]);
        let goal = *self.goal.get_or_insert(column);
        let to = at.saturating_add_signed(by).min(segments.len() - 1);
        // Past the first or last line: to its start or end.
        let cursor = if to != at {
            self.place(&segments[to], goal)
        } else if by < 0 {
            segments[at].start
        } else {
            self.place(&segments[at], usize::MAX)
        };
        self.go(cursor, select);
    }

    fn snapshot(&mut self) {
        self.undo.push((self.text.clone(), self.cursor));
        if self.undo.len() > UNDO_STEPS {
            self.undo.remove(0);
        }
    }

    /// Replace a range with `with`, leaving the cursor after it.
    fn edit(&mut self, range: Range<usize>, with: &str, kind: Kind) -> Reply {
        if range.is_empty() && with.is_empty() {
            return Reply::Used;
        }
        // Typing is undone a word at a time, each with the space before it.
        let new_word =
            kind == Kind::Type && with.trim().is_empty() && !self.text[..range.start].ends_with(char::is_whitespace);
        if kind == Kind::Other || self.last != Some((kind, self.cursor)) || new_word || self.selection().is_some() {
            self.snapshot();
        }
        self.redo.clear();
        self.text.replace_range(range.clone(), with);
        self.cursor = snap(&self.text, range.start + with.len());
        (self.anchor, self.goal, self.last) = (None, None, Some((kind, self.cursor)));
        Reply::Changed
    }

    /// Typing and pasting replace the selection.
    fn insert(&mut self, with: &str, kind: Kind) -> Reply {
        let range = self.selection().unwrap_or(self.cursor..self.cursor);
        self.edit(range, with, kind)
    }

    fn history(&mut self, redo: bool) -> Reply {
        let (from, to) = if redo { (&mut self.redo, &mut self.undo) } else { (&mut self.undo, &mut self.redo) };
        let Some((text, cursor)) = from.pop() else { return Reply::Used };
        to.push((std::mem::replace(&mut self.text, text), self.cursor));
        (self.cursor, self.anchor, self.goal, self.last) = (cursor, None, None, None);
        Reply::Changed
    }

    /// The selection, or the cursor's line with its newline.
    fn cut_out(&mut self) -> Reply {
        let range = self.selection().unwrap_or_else(|| {
            let line = line_at(&self.text, self.cursor);
            if line.end < self.text.len() { line.start..line.end + 1 } else { line.start.saturating_sub(1)..line.end }
        });
        if !range.is_empty() {
            self.clipboard = self.text[range.clone()].to_string();
        }
        self.edit(range, "", Kind::Other)
    }

    fn key(&mut self, key: &KeyEvent) -> Reply {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let select = key.modifiers.contains(KeyModifiers::SHIFT);
        let page = self.area.height.max(2) as isize - 1;
        let by = match key.code {
            KeyCode::Up => Some(-1),
            KeyCode::Down => Some(1),
            KeyCode::PageUp => Some(-page),
            KeyCode::PageDown => Some(page),
            _ => None,
        };
        if let Some(by) = by {
            self.vertical(by, select);
            return Reply::Used;
        }
        self.goal = None;
        match key.code {
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Esc => return Reply::Ignored,
            KeyCode::Enter => return self.insert("\n", Kind::Other),
            KeyCode::Home if ctrl => self.go(0, select),
            KeyCode::End if ctrl => self.go(self.text.len(), select),
            KeyCode::Char('z') if ctrl => return self.history(false),
            KeyCode::Char('y') if ctrl => return self.history(true),
            KeyCode::Char('x') if ctrl => return self.cut_out(),
            KeyCode::Char('v') if ctrl => {
                let clipboard = self.clipboard.clone();
                return if clipboard.is_empty() { Reply::Used } else { self.insert(&clipboard, Kind::Other) };
            }
            _ => match edit_key(key) {
                Some(Edit::Insert(c)) => return self.insert(c.encode_utf8(&mut [0; 4]), Kind::Type),
                Some(Edit::Move(motion)) => {
                    let to = match motion {
                        Motion::Left => previous(&self.text, self.cursor),
                        Motion::Right => next(&self.text, self.cursor),
                        Motion::WordLeft => word_left(&self.text, self.cursor),
                        Motion::WordRight => word_right(&self.text, self.cursor),
                        Motion::Start | Motion::End => {
                            let segments = self.segments(self.width);
                            let segment = &segments[self.segment_of(&segments)];
                            match motion {
                                Motion::Start => segment.start,
                                _ => self.place(segment, usize::MAX),
                            }
                        }
                    };
                    self.go(to, select);
                }
                Some(Edit::Delete(motion)) => {
                    if let Some(range) = self.selection() {
                        return self.edit(range, "", Kind::Other);
                    }
                    let at = self.cursor;
                    let line = line_at(&self.text, at);
                    let to = match motion {
                        Motion::Left => previous(&self.text, at),
                        Motion::Right => next(&self.text, at),
                        Motion::WordLeft => word_left(&self.text, at),
                        Motion::WordRight => word_right(&self.text, at),
                        Motion::Start => line.start,
                        // At the end of a line, ctrl+k joins the next one.
                        Motion::End if at == line.end => next(&self.text, at),
                        Motion::End => line.end,
                    };
                    let kind = match motion {
                        Motion::Left | Motion::Right => Kind::Erase,
                        _ => Kind::Other,
                    };
                    return self.edit(to.min(at)..to.max(at), "", kind);
                }
                None => return Reply::Ignored,
            },
        }
        Reply::Used
    }

    /// The place under the mouse, which may be above or below the area while dragging.
    fn at_mouse(&mut self, mouse: &MouseEvent) -> usize {
        if mouse.row < self.area.y {
            self.scroll = self.scroll.saturating_sub(1);
        }
        let segments = self.segments(self.width);
        if mouse.row >= self.area.bottom() {
            self.scroll = (self.scroll + 1).min(segments.len().saturating_sub(usize::from(self.area.height)));
        }
        let row = mouse.row.clamp(self.area.y, self.area.bottom().saturating_sub(1).max(self.area.y)) - self.area.y;
        let segment = &segments[(self.scroll + usize::from(row)).min(segments.len() - 1)];
        self.place(segment, usize::from(mouse.column.saturating_sub(self.area.x)))
    }

    fn mouse(&mut self, mouse: &MouseEvent) -> Reply {
        if let Some(by) = wheel(mouse) {
            let max = self.segments(self.width).len().saturating_sub(usize::from(self.area.height));
            let to = self.scroll.saturating_add_signed(3 * by).min(max);
            if to == self.scroll {
                return Reply::Ignored;
            }
            (self.scroll, self.follow) = (to, false);
            return Reply::Used;
        }
        match mouse.kind {
            _ if left_click(mouse).is_some_and(|at| self.hit(at)) => {
                let to = self.at_mouse(mouse);
                let select = mouse.modifiers.contains(KeyModifiers::SHIFT);
                self.go(to, select);
                // Dragging on from here selects.
                self.anchor = self.anchor.or(Some(to));
                self.dragging = true;
            }
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {
                let to = self.at_mouse(mouse);
                (self.cursor, self.last) = (to, None);
            }
            MouseEventKind::Up(MouseButton::Left) if self.dragging => {
                self.dragging = false;
                self.anchor = self.anchor.filter(|&a| a != self.cursor);
            }
            _ => return Reply::Ignored,
        }
        (self.goal, self.follow) = (None, true);
        Reply::Used
    }
}

impl Widget for TextArea {
    /// A few lines at least; it fills what it gets.
    fn height(&self, _width: u16) -> u16 {
        4
    }
    fn draw(&mut self, c: &mut Canvas, area: Rect, focused: bool) {
        self.area = area;
        if area.is_empty() {
            return;
        }
        let mut field = Style::new().bg(FIELD);
        if self.dimmed {
            field = field.add_modifier(Modifier::DIM);
        }
        c.buf.set_style(area.intersection(c.area()), field);
        let height = usize::from(area.height);
        // One column stays free for the cursor after a full line, one for the scrollbar.
        self.width = usize::from(area.width).saturating_sub(1).max(1);
        let mut segments = self.segments(self.width);
        let scrolls = segments.len() > height;
        if scrolls {
            self.width = usize::from(area.width).saturating_sub(2).max(1);
            segments = self.segments(self.width);
        }
        let row = self.segment_of(&segments);
        if self.follow {
            self.scroll = self.scroll.clamp((row + 1).saturating_sub(height), row);
        }
        self.scroll = self.scroll.min(segments.len().saturating_sub(height));

        let selection = self.selection().unwrap_or(0..0);
        let right = area.right() - u16::from(scrolls);
        for (y, segment) in (area.y..area.bottom()).zip(&segments[self.scroll..]) {
            let mut x = area.x;
            let mut at = segment.start;
            let mut put = |g: &str, at: usize, x: &mut u16| {
                let w = cluster_width(g) as u16;
                let style = if selection.contains(&at) { field.add_modifier(Modifier::REVERSED) } else { field };
                if w > 0 && *x + w <= right && c.area().contains(Position::new(*x, y)) {
                    c.buf.set_stringn(*x, y, symbol(g), usize::from(w), style);
                }
                *x = x.saturating_add(w).min(right);
            };
            for g in clusters(&self.text[segment.start..segment.end]) {
                put(g, at, &mut x);
                at += g.len();
            }
            // A selected newline shows as a space.
            if !segment.soft && selection.contains(&segment.end) {
                put(" ", segment.end, &mut x);
            }
        }
        if focused && (self.scroll..self.scroll + height).contains(&row) {
            let column = width_of(&self.text[segments[row].start..self.cursor]);
            let column = column.min(usize::from(right - area.x).saturating_sub(1)) as u16;
            let at = Position::new(area.x + column, area.y + (row - self.scroll) as u16);
            c.cursor = c.area().contains(at).then_some(at);
        }
        if scrolls {
            let bar = Rect { x: area.right() - 1, width: 1, ..area };
            scrollbar(c, bar, segments.len(), self.scroll, focused);
        }
    }
    fn input(&mut self, input: &Input) -> Reply {
        match input {
            Input::Mouse(mouse) => self.mouse(mouse),
            Input::Paste(text) => {
                (self.goal, self.follow) = (None, true);
                self.insert(&unix_lines(text), Kind::Other)
            }
            Input::Key(_) => {
                let Some(key) = pressed(input) else { return Reply::Ignored };
                let reply = self.key(key);
                self.follow |= reply != Reply::Ignored;
                reply
            }
        }
    }
    fn hit(&self, at: Position) -> bool {
        self.area.contains(at)
    }
}

// ---------------------------------------------------------------- list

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
    /// k and j move too.
    pub letters: bool,
    rows: Vec<Vec<Line<'static>>>,
    /// The first row shown.
    offset: usize,
    area: Rect,
    /// Where the rows are, under the header.
    body: Rect,
}

impl List {
    /// A table: a title and a fixed width (None takes the rest) for each column.
    pub fn table(columns: &[(&'static str, Option<u16>)]) -> Self {
        let (header, columns) = columns.iter().copied().unzip();
        List { header, columns, ..List::default() }
    }
    /// Replace the rows, each with one line per column. The selection stays on its row number, or
    /// the last row if there are fewer now.
    pub fn set(&mut self, rows: Vec<Vec<Line<'static>>>) {
        self.rows = rows;
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Move the selection by this many rows, stopping at the ends.
    pub fn step(&mut self, by: isize) {
        self.selected = self.selected.saturating_add_signed(by).min(self.len().saturating_sub(1));
    }

    /// The header's line and this many rows.
    fn lines(&self, rows: usize) -> u16 {
        u16::try_from(rows.max(1) + usize::from(!self.header.is_empty())).unwrap_or(u16::MAX)
    }

    /// The width of each column, in `room` columns with two between them.
    fn widths(&self, room: u16) -> Vec<u16> {
        if self.columns.is_empty() {
            return vec![room];
        }
        let fixed: u16 = self.columns.iter().flatten().sum::<u16>() + 2 * (self.columns.len() as u16 - 1);
        let mut rest = room.saturating_sub(fixed);
        let mut open = self.columns.iter().filter(|w| w.is_none()).count() as u16;
        self.columns
            .iter()
            .map(|width| {
                width.unwrap_or_else(|| {
                    let share = rest / open;
                    (rest, open) = (rest - share, open - 1);
                    share
                })
            })
            .collect()
    }

    /// One row of cells from `x`, cut off at `right`.
    fn cells<'a>(c: &mut Canvas, y: u16, x: u16, right: u16, widths: &[u16], cells: impl Iterator<Item = Line<'a>>) {
        let mut x = x;
        for (cell, &width) in cells.zip(widths) {
            let width = width.min(right.saturating_sub(x));
            c.line(Rect::new(x, y, width, 1), cut(&cell, usize::from(width)));
            x = x.saturating_add(width + 2);
        }
    }
}

impl Widget for List {
    fn height(&self, _width: u16) -> u16 {
        let max = usize::from(self.max_rows);
        self.lines(if max == 0 { self.len() } else { self.len().min(max) })
    }
    fn min_height(&self, _width: u16) -> u16 {
        self.lines(self.len().min(3))
    }

    fn draw(&mut self, c: &mut Canvas, area: Rect, focused: bool) {
        self.area = area;
        let head = u16::from(!self.header.is_empty()).min(area.height);
        self.body = Rect { y: area.y + head, height: area.height - head, ..area };
        if area.is_empty() {
            return;
        }
        let height = usize::from(self.body.height);
        let scrolls = self.len() > height && height > 0;
        self.body.width -= u16::from(scrolls);
        self.selected = self.selected.min(self.len().saturating_sub(1));
        self.offset = self.offset.clamp((self.selected + 1).saturating_sub(height.max(1)), self.selected);
        self.offset = self.offset.min(self.len().saturating_sub(height));

        // The marker's column shows the selection without colour.
        let gutter = if self.body.width > 2 { 2 } else { 0 };
        let x = self.body.x + gutter;
        let widths = self.widths(self.body.width - gutter);
        if head > 0 {
            let titles = self.header.iter().map(|&t| Line::styled(t, bold().add_modifier(Modifier::UNDERLINED)));
            Self::cells(c, area.y, x, self.body.right(), &widths, titles);
        }
        for (y, i) in (self.body.y..self.body.bottom()).zip(self.offset..self.len()) {
            Self::cells(c, y, x, self.body.right(), &widths, self.rows[i].iter().cloned());
            if i != self.selected {
                continue;
            }
            if gutter > 0 {
                let marker = if focused { styled("▸", Style::new().fg(ACCENT)) } else { styled("›", dim()) };
                c.line(Rect::new(self.body.x, y, 1, 1), marker);
            }
            let mut style = Style::new().bg(FIELD).remove_modifier(Modifier::DIM);
            if focused {
                style = style.add_modifier(Modifier::BOLD);
            }
            c.buf.set_style(Rect { y, height: 1, ..self.body }.intersection(c.area()), style);
        }
        if scrolls {
            let bar = Rect { x: area.right() - 1, width: 1, ..self.body };
            scrollbar(c, bar, self.len(), self.offset, focused);
        }
    }

    fn input(&mut self, input: &Input) -> Reply {
        let before = self.selected;
        // At an end, Ignored lets a form move the focus on, or scroll.
        let moved = |list: &Self| if list.selected == before { Reply::Ignored } else { Reply::Changed };
        match input {
            Input::Mouse(mouse) => {
                if let Some(by) = wheel(mouse) {
                    self.step(by);
                    return moved(self);
                }
                let Some(at) = left_click(mouse).filter(|at| self.body.contains(*at)) else { return Reply::Ignored };
                let row = self.offset + usize::from(at.y - self.body.y);
                if row >= self.len() {
                    return Reply::Ignored;
                }
                self.selected = row;
                match (self.click_selects, row == before) {
                    (false, _) => Reply::Activated,
                    (true, false) => Reply::Changed,
                    (true, true) => Reply::Used,
                }
            }
            _ => {
                let Some(key) = pressed(input) else { return Reply::Ignored };
                let page = isize::from(self.body.height.max(2) as i16) - 1;
                let letter = |name| self.letters && is_key(key, name);
                if is_key(key, "enter") {
                    return if self.is_empty() { Reply::Ignored } else { Reply::Activated };
                } else if is_key(key, "up") || letter("k") {
                    self.step(-1);
                } else if is_key(key, "down") || letter("j") {
                    self.step(1);
                } else {
                    let by = match key.code {
                        KeyCode::PageUp => -page,
                        KeyCode::PageDown => page,
                        KeyCode::Home => isize::MIN,
                        KeyCode::End => isize::MAX,
                        _ => return Reply::Ignored,
                    };
                    self.step(by);
                    return if self.selected == before { Reply::Used } else { Reply::Changed };
                }
                moved(self)
            }
        }
    }
    fn hit(&self, at: Position) -> bool {
        self.area.contains(at)
    }
}

// ---------------------------------------------------------------- select, switch, button

/// "◂ value ▸": Left/Right (or h/l) step through the choices without wrapping around, Space, Enter and a click go to the
/// next one and from the last to the first. Replies Changed.
pub struct Select {
    /// (label, value)
    pub choices: Vec<(String, String)>,
    pub selected: usize,
    area: Rect,
}

impl Select {
    /// An unknown value selects the first choice.
    pub fn new(choices: &[(&str, &str)], value: &str) -> Self {
        let selected = choices.iter().position(|(_, v)| *v == value).unwrap_or(0);
        let choices = choices.iter().map(|&(label, v)| (label.to_string(), v.to_string())).collect();
        Select { choices, selected, area: Rect::ZERO }
    }
    pub fn value(&self) -> &str {
        &self.choices[self.selected].1
    }
}

/// The first line of `area`, at most `width` columns of it.
fn first_line(area: Rect, width: usize) -> Rect {
    Rect { width: area.width.min(u16::try_from(width).unwrap_or(u16::MAX)), height: area.height.min(1), ..area }
}

/// How a focused choice, switch or button looks, with or without colour.
fn highlight(style: Style, focused: bool) -> Style {
    if focused { style.add_modifier(Modifier::BOLD | Modifier::REVERSED) } else { style }
}

impl Widget for Select {
    fn draw(&mut self, c: &mut Canvas, area: Rect, focused: bool) {
        // As wide as the longest choice, so that the arrows stay put.
        let longest = self.choices.iter().map(|(label, _)| width_of(label)).max().unwrap_or(0);
        self.area = first_line(area, longest + 4);
        let room = usize::from(self.area.width).saturating_sub(4);
        let label = self.choices.get(self.selected).map_or("", |(label, _)| label);
        let label = cut(&Line::from(label), room).to_string();
        let pad = " ".repeat(room.saturating_sub(width_of(&label)));
        c.line(self.area, styled(format!("◂ {label}{pad} ▸"), highlight(Style::new().bg(FIELD), focused)));
    }
    fn input(&mut self, input: &Input) -> Reply {
        let key = pressed(input);
        let last = self.choices.len().saturating_sub(1);
        let to = if presses(input, self.area) {
            if self.selected < last { self.selected + 1 } else { 0 }
        } else if key.is_some_and(|k| is_key(k, "left") || is_key(k, "h")) {
            self.selected.saturating_sub(1)
        } else if key.is_some_and(|k| is_key(k, "right") || is_key(k, "l")) {
            (self.selected + 1).min(last)
        } else {
            return Reply::Ignored;
        };
        if std::mem::replace(&mut self.selected, to) == to { Reply::Used } else { Reply::Changed }
    }
    fn hit(&self, at: Position) -> bool {
        self.area.contains(at)
    }
}

/// An on/off switch with an optional text after it; Space, Enter and a click flip it (Changed).
#[derive(Default)]
pub struct Switch {
    pub on: bool,
    pub label: String,
    area: Rect,
}

impl Switch {
    pub fn new(on: bool) -> Self {
        Switch { on, ..Default::default() }
    }
}

impl Widget for Switch {
    fn draw(&mut self, c: &mut Canvas, area: Rect, focused: bool) {
        let (knob, style) = if self.on { (" ● on  ", Style::new().fg(Color::Green)) } else { (" ○ off ", dim()) };
        let label = if self.label.is_empty() { String::new() } else { format!(" {}", self.label) };
        self.area = first_line(area, width_of(knob) + width_of(&label));
        let knob = styled(knob, highlight(style.bg(FIELD), focused));
        c.line(self.area, Line::from(vec![knob, label.into()]));
    }
    fn input(&mut self, input: &Input) -> Reply {
        if !presses(input, self.area) {
            return Reply::Ignored;
        }
        self.on = !self.on;
        Reply::Changed
    }
    fn hit(&self, at: Position) -> bool {
        self.area.contains(at)
    }
}

/// Space, Enter and a click reply Activated.
#[derive(Default)]
pub struct Button {
    pub label: String,
    /// The main button of a form, drawn in the accent colour.
    pub primary: bool,
    pub disabled: bool,
    area: Rect,
}

impl Button {
    pub fn new(label: &str) -> Self {
        Button { label: label.to_string(), ..Default::default() }
    }
    pub fn primary(label: &str) -> Self {
        Button { primary: true, ..Button::new(label) }
    }
    /// The columns it wants.
    pub fn width(&self) -> u16 {
        u16::try_from(width_of(&self.label) + 4).unwrap_or(u16::MAX)
    }
}

impl Widget for Button {
    fn draw(&mut self, c: &mut Canvas, area: Rect, focused: bool) {
        self.area = first_line(area, usize::from(self.width()));
        let focused = focused && !self.disabled;
        let style = if self.disabled {
            dim().bg(FIELD)
        } else if self.primary {
            Style::new().fg(Color::Black).bg(ACCENT)
        } else {
            Style::new().bg(FIELD)
        };
        let style = if focused { style.add_modifier(Modifier::BOLD) } else { style };
        // Markers, not reversed colours: reversed, the main button would look unlike a button.
        let (left, right) = if focused { ("▸ ", " ◂") } else { ("  ", "  ") };
        let room = usize::from(self.area.width).saturating_sub(4);
        let label = cut(&Line::from(self.label.as_str()), room);
        c.line(self.area, styled(format!("{left}{label}{right}"), style));
    }
    fn input(&mut self, input: &Input) -> Reply {
        if !self.disabled && presses(input, self.area) { Reply::Activated } else { Reply::Ignored }
    }
    fn focusable(&self) -> bool {
        !self.disabled
    }
    fn hit(&self, at: Position) -> bool {
        self.area.contains(at)
    }
}

// ---------------------------------------------------------------- scrolling text

/// Wrapped text that scrolls when there is more than fits (Up/Down, j/k, PageUp/PageDown,
/// Home/End, Space, the wheel), with a scrollbar then.
#[derive(Default)]
pub struct ScrollText {
    text: Text<'static>,
    offset: usize,
    area: Rect,
    /// The wrapped lines at the width last drawn.
    total: usize,
}

impl ScrollText {
    /// Keeps the scroll position.
    pub fn set(&mut self, text: Text<'static>) {
        self.text = text;
    }
}

impl Widget for ScrollText {
    /// As tall as the wrapped text.
    fn height(&self, width: u16) -> u16 {
        wrapped_height(&self.text, width)
    }
    fn min_height(&self, width: u16) -> u16 {
        self.height(width).min(3)
    }
    fn draw(&mut self, c: &mut Canvas, area: Rect, focused: bool) {
        self.area = area;
        if area.is_empty() {
            return;
        }
        let height = usize::from(area.height);
        let mut lines = visual_lines(&self.text, area.width);
        let scrolls = lines.len() > height;
        if scrolls {
            lines = visual_lines(&self.text, area.width - 1);
        }
        self.total = lines.len();
        self.offset = self.offset.min(self.total.saturating_sub(height));
        let width = area.width - u16::from(scrolls);
        for (y, line) in (area.y..area.bottom()).zip(lines.iter().skip(self.offset)) {
            draw_visual(c, Rect { y, height: 1, width, ..area }, line);
        }
        if scrolls {
            let bar = Rect { x: area.right() - 1, width: 1, ..area };
            scrollbar(c, bar, self.total, self.offset, focused);
        }
    }
    fn input(&mut self, input: &Input) -> Reply {
        let view = usize::from(self.area.height);
        let max = self.total.saturating_sub(view);
        if max == 0 {
            return Reply::Ignored;
        }
        let page = view.saturating_sub(1).max(1) as isize;
        // (lines, whether it is used even at the end)
        let (by, keep) = match input {
            Input::Mouse(mouse) => match wheel(mouse) {
                Some(by) => (3 * by, false),
                None => return Reply::Ignored,
            },
            _ => {
                let Some(key) = pressed(input) else { return Reply::Ignored };
                if is_key(key, "up") || is_key(key, "k") {
                    (-1, false)
                } else if is_key(key, "down") || is_key(key, "j") {
                    (1, false)
                } else if is_key(key, "pageup") {
                    (-page, true)
                } else if is_key(key, "pagedown") || is_key(key, "space") {
                    (page, true)
                } else if is_key(key, "home") {
                    (isize::MIN, true)
                } else if is_key(key, "end") {
                    (isize::MAX, true)
                } else {
                    return Reply::Ignored;
                }
            }
        };
        let to = self.offset.saturating_add_signed(by).min(max);
        if std::mem::replace(&mut self.offset, to) == to && !keep { Reply::Ignored } else { Reply::Used }
    }
    fn hit(&self, at: Position) -> bool {
        self.area.contains(at)
    }
}

#[cfg(test)]
mod tests {
    use super::super::ui::tests::{canvas, click, key, mouse, screen};
    use super::super::ui::{Canvas, parse_key};
    use super::*;

    /// Draw focused on a canvas of this size.
    fn draw(w: &mut dyn Widget, width: u16, height: u16) -> Canvas {
        let mut c = canvas(width, height);
        let all = c.area();
        w.draw(&mut c, all, true);
        c
    }

    fn press(w: &mut dyn Widget, keys: &[&str]) -> Vec<Reply> {
        keys.iter().map(|k| w.input(&key(k))).collect()
    }

    fn type_in(w: &mut dyn Widget, text: &str) {
        for ch in text.chars() {
            let name = match ch {
                ' ' => "space".to_string(),
                '\n' => "enter".to_string(),
                c => c.to_string(),
            };
            w.input(&key(&name));
        }
    }

    fn shifted(name: &str) -> Input {
        let mut event = parse_key(name).unwrap();
        event.modifiers |= KeyModifiers::SHIFT;
        Input::Key(event)
    }

    fn alt(code: KeyCode) -> Input {
        Input::Key(KeyEvent::new(code, KeyModifiers::ALT))
    }

    const FAMILY: &str = "👨\u{200d}👩\u{200d}👧";

    #[test]
    fn text_input_edits_whole_clusters() {
        let mut input = TextInput::new("", "");
        type_in(&mut input, "aä");
        input.input(&Input::Paste(format!("a\u{308}{FAMILY}🇫🇮")));
        assert_eq!(press(&mut input, &["backspace", "backspace", "backspace"]), [Reply::Changed; 3]);
        assert_eq!(input.value, "aä");
        input.set(&format!("{FAMILY}x"));
        press(&mut input, &["home", "delete"]);
        assert_eq!(input.value, "x");
        // A combining mark typed after a letter joins it.
        type_in(&mut input, "o\u{308}");
        press(&mut input, &["left", "right", "backspace"]);
        assert_eq!(input.value, "x");
    }

    #[test]
    fn text_input_moves_and_deletes_by_word() {
        let mut input = TextInput::new("yksi kaksi, kölme", "");
        press(&mut input, &["ctrl+w"]);
        assert_eq!(input.value, "yksi kaksi, ");
        input.input(&alt(KeyCode::Char('b')));
        type_in(&mut input, "ja ");
        assert_eq!(input.value, "yksi ja kaksi, ");
        press(&mut input, &["ctrl+a"]);
        input.input(&alt(KeyCode::Char('f')));
        press(&mut input, &["ctrl+k"]);
        assert_eq!(input.value, "yksi");
        input.input(&alt(KeyCode::Backspace));
        assert_eq!(input.value, "");
        input.set("ab cd");
        press(&mut input, &["left", "ctrl+u"]);
        assert_eq!(input.value, "d");
        assert_eq!(press(&mut input, &["ctrl+u", "ctrl+e", "backspace"]), [Reply::Used, Reply::Used, Reply::Changed]);
    }

    #[test]
    fn word_motion_and_deletion_never_trap_or_corrupt_emojis() {
        let heart = "\u{2764}\u{fe0f}";
        let ctrl_left = Input::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        let ctrl_right = Input::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
        let alt_b = alt(KeyCode::Char('b'));

        for sample in [format!("hello {heart}"), format!("a {FAMILY}")] {
            assert_eq!(word_left(&sample, sample.len()), 0, "{sample:?}");
            assert_eq!(word_right(&sample, 0), sample.find(' ').unwrap(), "{sample:?}");
            assert_eq!(word_right(&sample, sample.find(' ').unwrap()), sample.len(), "{sample:?}");

            // TextInput: Ctrl+Left and Alt+B step cleanly past the emoji to start of word.
            let mut input = TextInput::new(&sample, "");
            input.input(&ctrl_left);
            type_in(&mut input, "|");
            assert_eq!(input.value, format!("|{sample}"));

            let mut input = TextInput::new(&sample, "");
            input.input(&alt_b);
            type_in(&mut input, "|");
            assert_eq!(input.value, format!("|{sample}"));

            // TextInput: Ctrl+W deletes the whole word + emoji without leaving orphan VS16/ZWJ/heart.
            let mut input = TextInput::new(&format!("keep {sample}"), "");
            press(&mut input, &["ctrl+w"]);
            assert_eq!(input.value, "keep ");
            assert!(!input.value.contains('\u{2764}') && !input.value.contains('\u{200d}'));

            // TextArea: Ctrl+Left, Alt+B, Ctrl+Right, and Ctrl+W behave cleanly on cluster boundaries.
            let mut area = TextArea::new(&sample);
            press(&mut area, &["ctrl+end"]);
            area.input(&ctrl_left);
            type_in(&mut area, "|");
            assert_eq!(area.text(), format!("|{sample}"));

            let mut area = TextArea::new(&sample);
            press(&mut area, &["ctrl+end"]);
            area.input(&alt_b);
            type_in(&mut area, "|");
            assert_eq!(area.text(), format!("|{sample}"));

            let mut area = TextArea::new(&format!("keep {sample}"));
            press(&mut area, &["ctrl+end", "ctrl+w"]);
            assert_eq!(area.text(), "keep ");

            let mut area = TextArea::new(&sample);
            area.input(&ctrl_right);
            area.input(&ctrl_right);
            type_in(&mut area, "!");
            assert_eq!(area.text(), format!("{sample}!"));
        }
    }

    #[test]
    fn text_input_replies_and_limits() {
        let mut input = TextInput::new("", "");
        assert_eq!(press(&mut input, &["enter"]), [Reply::Activated]);
        for name in ["up", "down", "tab", "esc", "ctrl+s", "pageup"] {
            assert_eq!(press(&mut input, &[name]), [Reply::Ignored], "{name}");
        }
        input.max_len = 4;
        input.input(&Input::Paste("ää\r\nöö".into()));
        assert_eq!(input.value, "ää ö");
        assert_eq!(press(&mut input, &["x"]), [Reply::Used]);
        let mut digits = TextInput::new("", "");
        digits.digits = true;
        assert_eq!(press(&mut digits, &["a", "-", "7"]), [Reply::Used, Reply::Used, Reply::Changed]);
        digits.input(&Input::Paste("1 0s".into()));
        assert_eq!(digits.value, "710");
        digits.disabled = true;
        assert_eq!(press(&mut digits, &["1"]), [Reply::Ignored]);
        assert!(!digits.focusable());
    }

    #[test]
    fn text_input_draws_scrolls_and_takes_clicks() {
        let mut input = TextInput::new("", "type here");
        assert_eq!(screen(&draw(&mut input, 8, 1)), [" type …"]);
        input.set("abcdefghij");
        let c = draw(&mut input, 8, 1);
        assert_eq!((screen(&c)[0].as_str(), c.cursor), (" efghij", Some(Position::new(7, 0))));
        press(&mut input, &["home"]);
        assert_eq!(screen(&draw(&mut input, 8, 1)), [" abcdef"]);

        input.set("漢字ab");
        draw(&mut input, 12, 1);
        // The right half of a wide character is still before the next one.
        assert_eq!(input.input(&click(4, 0)), Reply::Used);
        type_in(&mut input, "|");
        assert_eq!(input.value, "漢|字ab");
        // `value` replaced from outside while the old one was scrolled.
        input.set("abcdefghijklmnop");
        draw(&mut input, 6, 1);
        input.value = "ääääää".into();
        input.input(&click(2, 0));
        draw(&mut input, 6, 1);
        input.value = "漢|字ab".into();
        input.password = true;
        assert_eq!(screen(&draw(&mut input, 12, 1)), [" •••••"]);
        for width in 0..4 {
            draw(&mut input, width, 1);
            draw(&mut input, width, 0);
        }
    }

    #[test]
    fn text_area_edits_and_moves_by_displayed_line() {
        let mut area = TextArea::new("alpha beta gamma\r\nä");
        assert_eq!(area.text(), "alpha beta gamma\nä");
        // Seven columns of text: "alpha ", "beta ", "gamma", "ä".
        assert_eq!(screen(&draw(&mut area, 8, 5)), ["alpha", "beta", "gamma", "ä", ""]);
        press(&mut area, &["down", "end"]);
        type_in(&mut area, "!");
        assert_eq!(area.text(), "alpha beta! gamma\nä");
        // The column is remembered over a shorter line.
        press(&mut area, &["ctrl+home"]);
        press(&mut area, &["right", "right", "right", "down", "down", "down", "down", "up"]);
        type_in(&mut area, "^");
        assert!(area.text().contains("gam^ma"), "{}", area.text());
        assert_eq!(press(&mut area, &["tab", "esc", "backtab"]), [Reply::Ignored; 3]);
        assert_eq!(press(&mut area, &["up", "pageup", "pagedown"]), [Reply::Used; 3]);
    }

    #[test]
    fn text_area_joins_and_splits_lines() {
        let mut area = TextArea::new("one two\nthree");
        press(&mut area, &["end", "delete"]);
        assert_eq!(area.text(), "one twothree");
        press(&mut area, &["enter"]);
        assert_eq!(area.text(), "one two\nthree");
        press(&mut area, &["backspace", "home", "ctrl+k", "ctrl+k"]);
        assert_eq!(area.text(), "");
        type_in(&mut area, "a b\nc d");
        press(&mut area, &["ctrl+u"]);
        assert_eq!(area.text(), "a b\n");
        press(&mut area, &["ctrl+w"]);
        assert_eq!(area.text(), "a ");
    }

    #[test]
    fn text_area_undoes_by_word() {
        let mut area = TextArea::new("");
        type_in(&mut area, "hello wörld\nx");
        for expected in ["hello wörld\n", "hello wörld", "hello", ""] {
            assert_eq!(press(&mut area, &["ctrl+z"]), [Reply::Changed]);
            assert_eq!(area.text(), expected);
        }
        assert_eq!(press(&mut area, &["ctrl+z"]), [Reply::Used]);
        press(&mut area, &["ctrl+y", "ctrl+y"]);
        assert_eq!(area.text(), "hello wörld");
        // A new edit forgets what was undone, and a run of backspaces is one step.
        press(&mut area, &["backspace", "backspace", "ctrl+y"]);
        assert_eq!(area.text(), "hello wör");
        press(&mut area, &["ctrl+z"]);
        assert_eq!(area.text(), "hello wörld");
        area.set("new");
        press(&mut area, &["ctrl+z"]);
        assert_eq!(area.text(), "hello wörld");
    }

    #[test]
    fn text_area_selects_cuts_and_pastes() {
        let mut area = TextArea::new("abc def\nghi");
        for _ in 0..3 {
            area.input(&shifted("right"));
        }
        press(&mut area, &["ctrl+x"]);
        assert_eq!(area.text(), " def\nghi");
        press(&mut area, &["end", "ctrl+v"]);
        assert_eq!(area.text(), " defabc\nghi");
        area.input(&shifted("down"));
        type_in(&mut area, "Z");
        assert_eq!(area.text(), " defabcZ");
        // Without a selection ctrl+x takes the line.
        press(&mut area, &["ctrl+x"]);
        assert_eq!(area.text(), "");
        press(&mut area, &["ctrl+v", "ctrl+v"]);
        assert_eq!(area.text(), " defabcZ defabcZ");
        area.set("12\n34");
        press(&mut area, &["ctrl+x"]);
        assert_eq!(area.text(), "34");
    }

    #[test]
    fn text_area_mouse_selects_and_scrolls() {
        let text: String = (0..20).map(|i| format!("line {i}\n")).collect();
        let mut area = TextArea::new(&text);
        draw(&mut area, 12, 4);
        area.input(&click(2, 1));
        area.input(&mouse(MouseEventKind::Drag(MouseButton::Left), 4, 2));
        area.input(&mouse(MouseEventKind::Up(MouseButton::Left), 4, 2));
        let c = draw(&mut area, 12, 4);
        assert!(c.buf[(3, 1)].modifier.contains(Modifier::REVERSED));
        assert!(!c.buf[(1, 1)].modifier.contains(Modifier::REVERSED));
        type_in(&mut area, "-");
        assert!(area.text().starts_with("line 0\nli- 2\nline 3"), "{}", area.text());

        let wheel = mouse(MouseEventKind::ScrollDown, 0, 0);
        assert_eq!(area.input(&wheel), Reply::Used);
        // Scrolling by wheel leaves the cursor behind until the next key.
        let c = draw(&mut area, 12, 4);
        assert_eq!((screen(&c)[0].starts_with("line 4"), c.cursor), (true, None));
        press(&mut area, &["left"]);
        assert!(draw(&mut area, 12, 4).cursor.is_some());
        press(&mut area, &["ctrl+end"]);
        draw(&mut area, 12, 4);
        assert_eq!(area.input(&wheel), Reply::Ignored);
    }

    #[test]
    fn text_area_survives_unicode_and_narrow_areas() {
        let mut area = TextArea::new(&format!("漢字 {FAMILY} a\u{308}\n\tx"));
        for width in 0..6 {
            draw(&mut area, width, 3);
            press(&mut area, &["down", "end", "up", "home", "right"]);
            area.input(&click(width.saturating_sub(1), 1));
        }
        draw(&mut area, 40, 3);
        press(&mut area, &["ctrl+home", "right", "right", "right", "delete"]);
        assert_eq!(area.text(), "漢字  a\u{308}\n\tx");
    }

    fn list(n: usize) -> List {
        let mut list = List::default();
        list.set((0..n).map(|i| vec![Line::from(format!("item {i}"))]).collect());
        list
    }

    #[test]
    fn list_moves_and_scrolls() {
        let mut l = list(10);
        assert_eq!(screen(&draw(&mut l, 12, 3))[0], "▸ item 0   █");
        assert_eq!(press(&mut l, &["up", "down", "k"]), [Reply::Ignored, Reply::Changed, Reply::Ignored]);
        l.letters = true;
        assert_eq!(press(&mut l, &["j", "k", "end"]), [Reply::Changed; 3]);
        assert!(screen(&draw(&mut l, 12, 3))[2].starts_with("▸ item 9"));
        assert_eq!(press(&mut l, &["down", "end", "pageup"]), [Reply::Ignored, Reply::Used, Reply::Changed]);
        assert_eq!(l.selected, 7);
        press(&mut l, &["home"]);
        assert!(screen(&draw(&mut l, 12, 3))[0].starts_with("▸ item 0"));
        l.step(100);
        assert_eq!(l.selected, 9);
        l.set(vec![vec!["only".into()]]);
        assert_eq!((l.selected, l.len()), (0, 1));
        l.set(Vec::new());
        assert!(l.is_empty());
        assert_eq!(press(&mut l, &["enter", "down"]), [Reply::Ignored; 2]);
        draw(&mut l, 12, 3);
    }

    #[test]
    fn list_clicks_select_and_activate() {
        let mut l = list(10);
        l.header = vec!["name"];
        draw(&mut l, 12, 4);
        assert_eq!(l.input(&click(3, 0)), Reply::Ignored, "the header");
        assert_eq!(l.input(&click(3, 2)), Reply::Activated);
        assert_eq!(l.selected, 1);
        l.click_selects = true;
        assert_eq!([l.input(&click(3, 3)), l.input(&click(3, 3))], [Reply::Changed, Reply::Used]);
        assert_eq!(press(&mut l, &["enter"]), [Reply::Activated]);
        assert_eq!(l.input(&mouse(MouseEventKind::ScrollDown, 0, 0)), Reply::Changed);
    }

    #[test]
    fn list_columns_are_cut_and_heights_capped() {
        let mut l =
            List { columns: vec![Some(5), None, Some(3)], header: vec!["when", "text", "$"], ..List::default() };
        l.set(vec![vec!["12:00:00".into(), "漢字漢字漢字\nmore".into(), "1".into()]]);
        assert_eq!(screen(&draw(&mut l, 22, 2)), ["  when   text      $", "▸ 12:0…  漢字漢…   1"]);
        for width in 0..6 {
            draw(&mut l, width, 2);
        }
        let mut long = list(10_000);
        assert_eq!((long.height(20), long.min_height(20)), (10_000, 3));
        long.max_rows = 8;
        long.header = vec!["x"];
        assert_eq!(long.height(20), 9);
        long.selected = 9_000;
        assert!(screen(&draw(&mut long, 20, 3))[2].starts_with("▸ item 9000"));
    }

    #[test]
    fn select_switch_and_button() {
        let mut select = Select::new(&[("auto", "a"), ("quickest", "q")], "nope");
        assert_eq!(select.value(), "a");
        assert_eq!(press(&mut select, &["left", "right", "l"]), [Reply::Used, Reply::Changed, Reply::Used]);
        assert_eq!(press(&mut select, &["space"]), [Reply::Changed]);
        assert_eq!(select.value(), "a");
        assert_eq!(press(&mut select, &["enter", "h", "up"]), [Reply::Changed, Reply::Changed, Reply::Ignored]);
        let c = draw(&mut select, 30, 1);
        assert_eq!(screen(&c), ["◂ auto     ▸"]);
        assert!(c.buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert_eq!(select.input(&click(5, 0)), Reply::Changed);
        assert_eq!(select.input(&click(20, 0)), Reply::Ignored);

        let mut switch = Switch::new(false);
        switch.label = "Me".into();
        assert_eq!(screen(&draw(&mut switch, 30, 1)), [" ○ off  Me"]);
        assert_eq!(press(&mut switch, &["space"]), [Reply::Changed]);
        assert_eq!(switch.input(&click(9, 0)), Reply::Changed);
        assert!(!switch.on);

        let mut button = Button::primary("Tallenna ä");
        assert_eq!(button.width(), 14);
        assert_eq!(screen(&draw(&mut button, 30, 1)), ["▸ Tallenna ä ◂"]);
        assert_eq!(screen(&draw(&mut button, 8, 1)), ["▸ Tal… ◂"]);
        assert_eq!(press(&mut button, &["enter", "space", "x"]), [Reply::Activated, Reply::Activated, Reply::Ignored]);
        button.disabled = true;
        assert_eq!(press(&mut button, &["enter"]), [Reply::Ignored]);
        assert_eq!(screen(&draw(&mut button, 30, 1)), ["  Tallenna ä"]);
        for width in 0..4 {
            draw(&mut button, width, 1);
            draw(&mut select, width, 1);
            draw(&mut switch, width, 0);
        }
    }

    #[test]
    fn scroll_text_scrolls_only_as_far_as_the_text() {
        let mut text = ScrollText::default();
        text.set(Text::from("a b c d e f g h"));
        assert_eq!(text.height(3), 4);
        assert_eq!(screen(&draw(&mut text, 4, 3)), ["a b█", "c d█", "e f│"]);
        assert_eq!(
            press(&mut text, &["up", "j", "j", "k"]),
            [Reply::Ignored, Reply::Used, Reply::Ignored, Reply::Used]
        );
        assert_eq!(
            press(&mut text, &["end", "down", "space", "x"]),
            [Reply::Used, Reply::Ignored, Reply::Used, Reply::Ignored]
        );
        assert!(screen(&draw(&mut text, 4, 3))[2].starts_with("g h"));
        press(&mut text, &["home"]);
        assert!(screen(&draw(&mut text, 4, 3))[0].starts_with("a b"));
        assert_eq!(text.input(&mouse(MouseEventKind::ScrollDown, 0, 0)), Reply::Used);
        // Everything fits: the keys are somebody else's.
        draw(&mut text, 40, 3);
        assert_eq!(press(&mut text, &["down", "space", "end"]), [Reply::Ignored; 3]);
        for width in 0..3 {
            draw(&mut text, width, 2);
        }
    }
}
