//! The dashboard's own parts: the settings panel's lines, the status line and the meeting bar.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::ui::{bold, cluster_width, clusters, cut, dim, styled, width_of};
use crate::indicator::{SPINNER, level_bar};

const RED: Style = Style::new().fg(Color::Red);

/// "<ctrl>+<alt>+<space>" → "ctrl+alt+space".
pub fn pretty_hotkey(spec: &str) -> String {
    spec.replace(['<', '>'], "")
}

pub fn money(v: Option<f64>, digits: usize) -> String {
    v.map_or("n/a".into(), |v| format!("${v:.digits$}"))
}

/// "05:12", or "1:05:12" from an hour on.
pub fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    let (m, s) = (s / 60, s % 60);
    if m >= 60 { format!("{}:{:02}:{s:02}", m / 60, m % 60) } else { format!("{m:02}:{s:02}") }
}

/// One "Label  value  key hints" line of the panel.
pub fn setting_row(label: &str, value: &str, keys: &str) -> Line<'static> {
    Line::from(vec![
        styled(format!("{label:<9}"), bold()),
        Span::raw(value.to_string()),
        Span::raw("  "),
        styled(keys.to_string(), dim()),
    ])
}

/// The latest loudness readings as bars, newest at the right.
pub struct Meter(VecDeque<char>);

impl Meter {
    pub fn new(width: usize) -> Self {
        Meter(VecDeque::from(vec![' '; width]))
    }
    pub fn push(&mut self, level: f32) {
        self.0.pop_front();
        self.0.push_back(level_bar(level));
    }
    pub fn spans(&self, style: Style) -> [Span<'static>; 3] {
        [styled("│", dim()), styled(self.0.iter().collect::<String>(), style), styled("│", dim())]
    }
}

fn dot(t: f64) -> Span<'static> {
    styled(if ((t * 2.0) as u64).is_multiple_of(2) { "●" } else { "○" }, RED.add_modifier(Modifier::BOLD))
}

fn spinner(t: f64) -> Span<'static> {
    styled(SPINNER[(t * 15.0) as usize % SPINNER.len()].to_string(), bold().fg(Color::Cyan))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Idle,
    Recording,
    Working(String),
}

/// What is going on, since when, and how loud it was.
pub struct Status {
    pub mode: Mode,
    since: Instant,
    meter: Meter,
    width: usize,
}

impl Status {
    pub fn new(meter_width: usize) -> Self {
        Status { mode: Mode::Idle, since: Instant::now(), meter: Meter::new(meter_width), width: meter_width }
    }
    pub fn idle(&mut self) {
        self.set(Mode::Idle);
    }
    pub fn recording(&mut self) {
        self.meter = Meter::new(self.width);
        self.set(Mode::Recording);
    }
    /// `restart`: whether the time shown starts from zero, if something was being worked on.
    pub fn working(&mut self, label: impl Into<String>, restart: bool) {
        let label = label.into();
        match &mut self.mode {
            Mode::Working(old) if !restart => *old = label,
            _ => self.set(Mode::Working(label)),
        }
    }
    fn set(&mut self, mode: Mode) {
        self.mode = mode;
        self.since = Instant::now();
    }
    pub fn moving(&self) -> bool {
        self.mode != Mode::Idle
    }
    pub fn tick(&mut self, level: f32) {
        if self.mode == Mode::Recording {
            self.meter.push(level);
        }
    }
    fn elapsed(&self) -> Duration {
        self.since.elapsed()
    }

    /// The dictation status: a hint, the recording meter or a spinner.
    pub fn line(&self, hint: &str) -> Line<'static> {
        let t = self.elapsed().as_secs_f64();
        match &self.mode {
            Mode::Idle => Line::from(styled(hint.to_string(), dim())),
            Mode::Recording => {
                let mut spans = vec![dot(t), Span::raw(format!(" recording {t:4.1}s  "))];
                spans.extend(self.meter.spans(RED));
                spans.push(styled("   esc discards", dim()));
                Line::from(spans)
            }
            Mode::Working(label) => Line::from(vec![
                spinner(t),
                Span::raw(format!(" {label} ")),
                styled(format!("{t:.1}s"), dim()),
                styled("   esc discards the result", dim()),
            ]),
        }
    }
}

/// The meeting's own line under the dictation status: level meter and latest transcript.
pub struct MeetingBar {
    pub status: Status,
    pub excerpt: Option<String>,
    pub warning: Option<String>,
    /// Key hint shown alongside a `Working` label when there is room (e.g. while starting).
    pub hint: Option<&'static str>,
}

impl MeetingBar {
    pub fn new() -> Self {
        MeetingBar { status: Status::new(24), excerpt: None, warning: None, hint: None }
    }
    pub fn starting(&mut self, label: impl Into<String>) {
        (self.excerpt, self.warning, self.hint) = (None, None, Some("  shift+m cancels"));
        self.status.working(label, true);
    }
    pub fn working(&mut self, label: impl Into<String>, restart: bool) {
        self.hint = None;
        self.status.working(label, restart);
    }
    pub fn idle(&mut self) {
        (self.excerpt, self.warning, self.hint) = (None, None, None);
        self.status.idle();
    }
    pub fn recording(&mut self) {
        (self.excerpt, self.warning, self.hint) = (None, None, None);
        self.status.recording();
    }

    /// None when there is no meeting.
    pub fn line(&self, width: usize) -> Option<Line<'static>> {
        let t = self.status.elapsed().as_secs_f64();
        let mut spans = match &self.status.mode {
            Mode::Idle => return None,
            Mode::Working(label) => {
                let mut spans = vec![spinner(t), Span::raw(format!(" {label} ")), styled(clock(t), dim())];
                if let Some(hint) = self.hint {
                    let used: usize = spans.iter().map(Span::width).sum();
                    if used + hint.width() <= width {
                        spans.push(styled(hint, dim()));
                    }
                }
                return Some(Line::from(spans));
            }
            Mode::Recording => vec![dot(t), Span::raw(format!(" meeting {} ", clock(t)))],
        };
        spans.extend(self.status.meter.spans(RED));
        spans.push(Span::raw(" "));
        // Discarding matters most right after an accidental start; later the transcript needs the room.
        let quiet = [&self.warning, &self.excerpt].iter().all(|t| t.as_deref().unwrap_or("").is_empty());
        let both = quiet || width >= 110;
        let keys = if both { "  shift+m stops · shift+x discards" } else { "  shift+m stops" };
        let used: usize = spans.iter().map(Span::width).sum::<usize>() + keys.width();
        let (text, style) = match (&self.warning, &self.excerpt) {
            (Some(w), _) if !w.is_empty() => (w.as_str(), Style::new().fg(Color::Yellow)),
            (_, Some(e)) if !e.is_empty() => (e.as_str(), Style::new()),
            _ => ("transcript follows in minutes", dim()),
        };
        let room = width.saturating_sub(used);
        let warned = self.warning.as_deref().is_some_and(|w| !w.is_empty());
        match (warned, quiet) {
            (true, _) => spans.extend(cut(&Line::from(styled(text, style)), room)),
            (_, true) if text.width() > room => {} // half of the hint says nothing
            _ => spans.push(styled(tail(text, room), style)),
        }
        spans.push(styled(keys, dim()));
        Some(Line::from(spans))
    }
}

/// The last words of `text` in at most `width` columns.
fn tail(text: &str, width: usize) -> String {
    if width_of(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let (mut start, mut used) = (text.len(), 1); // the "…"
    for g in clusters(text).into_iter().rev() {
        used += cluster_width(g);
        if used > width {
            break;
        }
        start -= g.len();
    }
    let (before, mut rest) = text.split_at(start);
    if !before.ends_with(' ')
        && let Some((_, words)) = rest.split_once(' ')
    {
        rest = words;
    }
    format!("…{}", rest.trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_words_fit_the_room_there_is() {
        assert_eq!(tail("short", 10), "short");
        assert_eq!(tail("one two three four", 11), "…three four");
        assert_eq!(tail("one two three four", 10), "…four");
        assert_eq!(tail("一二三四五", 6), "…四五");
        assert_eq!(tail("supercalifragilistic", 6), "…istic");
        assert_eq!(tail("one two", 0), "");
    }

    #[test]
    fn tail_never_splits_combining_marks_or_zwj_emojis() {
        // Decomposed "ä": must not leave a stray combining mark on "…".
        assert_eq!(tail("foo a\u{308}b", 2), "…b");
        assert_eq!(tail("foo a\u{308}b", 3), "…a\u{308}b");
        // ZWJ family emoji (width 2): either kept whole or skipped cleanly.
        let family = "👨\u{200d}👩\u{200d}👧";
        assert_eq!(tail(&format!("hi {family} end"), 7), format!("…{family} end"));
        assert_eq!(tail(&format!("hi {family} end"), 6), "…end");
        assert_eq!(tail(&format!("hi {family}end"), 6), format!("…{family}end"));
        assert_eq!(tail(&format!("hi {family}end"), 5), "…end");
        assert!(!tail(&format!("hi {family}end"), 5).contains('\u{200d}'));
    }

    #[test]
    fn times_and_costs() {
        assert_eq!((clock(5.9).as_str(), clock(61.0).as_str(), clock(3725.0).as_str()), ("00:05", "01:01", "1:02:05"));
        assert_eq!((money(None, 5).as_str(), money(Some(0.0012), 4).as_str()), ("n/a", "$0.0012"));
        assert_eq!(pretty_hotkey("<ctrl>+<alt>+<space>"), "ctrl+alt+space");
    }

    #[test]
    fn the_meeting_bar_prefers_a_warning_over_the_transcript() {
        let mut bar = MeetingBar::new();
        assert!(bar.line(80).is_none());
        bar.recording();
        assert!(bar.line(140).unwrap().to_string().contains("transcript follows in minutes"));
        assert!(bar.line(80).unwrap().to_string().ends_with("│   shift+m stops · shift+x discards"));
        bar.excerpt = Some("we agreed on Friday".into());
        assert!(bar.line(80).unwrap().to_string().ends_with("we agreed on Friday  shift+m stops"));
        // The labels of `bar_problems` in meeting/cli.rs.
        for label in [
            "no mic audio: 3600s",
            "no app audio: 3600s",
            "mic unresponsive",
            "app unresponsive",
            "apps silent",
            "mic muted?",
            "chunk error",
            "1 capture error",
            "3 capture errors",
            "2.0s audio dropped",
        ] {
            bar.warning = Some(label.into());
            // After an hour the clock takes two of the 80 columns.
            let line = bar.line(78).unwrap().to_string();
            assert!(line.ends_with(&format!(" {label}  shift+m stops")), "{line}");
            // With another problem after it, the first is still whole.
            bar.warning = Some(format!("{label} · 12.5s audio dropped"));
            let line = bar.line(78).unwrap().to_string();
            assert!(line.contains(label) && line.ends_with("…  shift+m stops"), "{line}");
            assert!(!line.contains("Friday"), "{line}");
            assert!(bar.line(78).unwrap().width() <= 78);
        }
        // Narrower, the warning is cut from its end and the key stays.
        bar.warning = Some("no mic audio: 3600s · apps silent".into());
        let line = bar.line(70).unwrap();
        assert!(line.width() <= 70 && line.to_string().contains(" no mic"), "{line}");
        assert!(line.to_string().ends_with("…  shift+m stops"), "{line}");
        let line = bar.line(60).unwrap();
        assert!(line.width() <= 60 && line.to_string().ends_with("shift+m stops"), "{line}");
        bar.starting("starting the meeting recorder…");
        assert!(bar.line(80).unwrap().to_string().ends_with("00:00  shift+m cancels"));
        assert!(bar.line(40).unwrap().width() <= 40);
        bar.working("writing…", true);
        assert!(bar.line(80).unwrap().to_string().ends_with(" writing… 00:00"));
    }
}
