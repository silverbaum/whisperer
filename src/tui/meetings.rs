//! The list of meetings and one meeting's details.

use std::collections::HashSet;
use std::path::PathBuf;

use chrono::NaiveDateTime;
use crossterm::event::{KeyEvent, MouseButton, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Text};

use super::speakers::SpeakersScreen;
use super::ui::{
    Binding, Canvas, Input, Reply, Severity, Toast, Widget, binding, bold, dim, draw_footer, is_key, markdown, modal,
    parse_key, percent, styled,
};
use super::views::clock;
use super::widgets::{List, ScrollText};
use super::{Cx, Mailbox, Message, Outcome, Screen};
use crate::config::Paths;
use crate::meeting::store::{self, Meeting};
use crate::meeting::{labels, query};
use crate::util::plural;

fn yellow() -> Style {
    Style::new().fg(Color::Yellow)
}

/// "2026-12-21 10:00"
fn started(m: &Meeting) -> String {
    m.started.chars().take(16).collect::<String>().replace('T', " ")
}

fn cost(m: &Meeting) -> String {
    format!("${:.2}", m.cost())
}

fn cleaned_by(m: &Meeting) -> String {
    let status = m.cleanup_status.as_deref().unwrap_or("");
    if let Some(model) = m.cleanup_model.as_deref().filter(|c| !c.is_empty()) {
        let partly = if status.starts_with("partial") { "partly " } else { "" };
        format!("{partly}cleaned up by {model}")
    } else if status.starts_with("failed") {
        "cleanup failed".into()
    } else if status.is_empty() {
        "not cleaned up".into()
    } else {
        "cleaned up (model not recorded)".into()
    }
}

// ---------------------------------------------------------------- the list

/// All meetings, newest first. A box of its own so that the dashboard's keys (delete!) don't reach
/// the dictation history behind it.
pub struct MeetingsScreen {
    meetings: Vec<Meeting>,
    table: List,
}

impl MeetingsScreen {
    pub fn new(cx: &Cx) -> Self {
        let table = List::table(&[("when", Some(16)), ("length", Some(7)), ("cost", Some(6)), ("name", None)]);
        let mut screen = MeetingsScreen { meetings: vec![], table };
        screen.reload(&cx.config.paths);
        screen
    }

    fn reload(&mut self, paths: &Paths) {
        let current = self.meetings.get(self.table.selected).map(|m| m.id.clone());
        self.meetings = store::list_meetings(paths);
        let row = |m: &Meeting| {
            let name = Some(query::display_name(m)).filter(|n| !n.is_empty()).unwrap_or_else(|| "(no name)".into());
            let mut name = Line::from(name);
            if let Some((note, _)) = query::attention(m) {
                name.push_span(styled(format!("  {note}"), yellow()));
            }
            vec![started(m).into(), clock(query::length_s(m)).into(), cost(m).into(), name]
        };
        self.table.set(self.meetings.iter().map(row).collect());
        if let Some(at) = current.and_then(|id| self.meetings.iter().position(|m| m.id == id)) {
            self.table.selected = at;
        }
    }

    fn delete(&self, cx: &mut Cx) {
        if let Some(meeting) = self.meetings.get(self.table.selected) {
            ask_to_delete(meeting, cx);
        }
    }

    fn details(&self, cx: &mut Cx) {
        if let Some(meeting) = self.meetings.get(self.table.selected) {
            cx.push(MeetingDetails::new(meeting.clone()));
        }
    }
}

impl Screen for MeetingsScreen {
    fn draw(&mut self, c: &mut Canvas, area: Rect, _cx: &Cx) {
        let title = match self.meetings.len() {
            0 => "Meetings · none yet, shift+m records one".into(),
            n => format!("Meetings · {n} recorded"),
        };
        let inside = modal(c, area, percent(area.width, 95), percent(area.height, 90), Line::from(title));
        self.table.draw(c, inside, true);
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        if let Input::Key(key) = input {
            if is_key(key, "esc") || is_key(key, "h") || is_key(key, "q") {
                return cx.close();
            } else if is_key(key, "v") {
                return self.details(cx);
            } else if is_key(key, "M") {
                return cx.toggle_meeting();
            } else if is_key(key, "X") {
                return cx.discard_meeting();
            } else if is_key(key, "x") {
                return self.delete(cx);
            }
        }
        // Enter or a click.
        if self.table.input(input) == Reply::Activated {
            self.details(cx);
        }
    }

    fn message(&mut self, message: &Message, cx: &mut Cx) {
        if matches!(message, Message::MeetingsChanged) {
            self.reload(&cx.config.paths);
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![
            binding("esc", "Close"),
            binding("enter", "Details"),
            binding("x", "Delete"),
            Binding { key: "M", shown: "shift+m", what: "Start/stop meeting" },
        ]
    }
}

// ---------------------------------------------------------------- deleting

fn ask_to_delete(meeting: &Meeting, cx: &mut Cx) {
    if store::busy(meeting) {
        return cx.notify(Severity::Warning, "This meeting is still being recorded or written", 4.0);
    }
    cx.push(DeleteMeeting { meeting: meeting.clone(), buttons: vec![], deleting: false });
}

/// Reports a delete job that stopped unexpectedly (a panic), so the modal isn't stuck open.
struct UnfinishedDelete<'a> {
    id: Option<String>,
    mailbox: &'a Mailbox,
}

impl Drop for UnfinishedDelete<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let error = Some("could not delete the meeting: stopped unexpectedly".into());
            self.mailbox.send(Message::MeetingDeleted { id, error });
        }
    }
}

/// Asks before a meeting is deleted. Not a second press of the same key: this can't be undone, and
/// a key held too long must not do it.
struct DeleteMeeting {
    meeting: Meeting,
    buttons: Vec<(Rect, &'static str)>,
    deleting: bool,
}

impl DeleteMeeting {
    fn key(&mut self, key: &KeyEvent, cx: &mut Cx) {
        if self.deleting {
            return;
        }
        if is_key(key, "esc") || is_key(key, "n") || is_key(key, "q") {
            cx.close();
        } else if is_key(key, "y") {
            self.deleting = true;
            let meeting = self.meeting.clone();
            if !cx.spawn("delete", move |mailbox| {
                let mut guard = UnfinishedDelete { id: Some(meeting.id.clone()), mailbox };
                let error = store::delete_idle(&meeting).err();
                guard.id = None;
                mailbox.send(Message::MeetingDeleted { id: meeting.id, error });
            }) {
                self.deleting = false;
                cx.close();
            }
        }
    }
}

impl Screen for DeleteMeeting {
    fn draw(&mut self, c: &mut Canvas, area: Rect, cx: &Cx) {
        let m = &self.meeting;
        let name = Some(query::display_name(m)).filter(|n| !n.is_empty()).unwrap_or_else(|| "(no name)".into());
        let note =
            if self.deleting { "Deleting…" } else { "Its transcript, summary and audio are deleted for good." };
        let mut text = ScrollText::default();
        text.set(Text::from(vec![
            Line::from(styled(name, bold())),
            Line::from(styled(format!("{} · {}", started(m), clock(query::length_s(m))), dim())),
            Line::default(),
            Line::from(note),
        ]));
        let width = area.width.min(64);
        let height = text.height(width.saturating_sub(4)).saturating_add(4).min(area.height);
        let inside = modal(c, area, width, height, Line::from("Delete this meeting?"));
        let [body, _, keys] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1), Constraint::Length(1)]).areas(inside);
        text.draw(c, body, false);
        self.buttons = draw_footer(c, keys, &self.bindings(cx));
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        if self.deleting {
            return;
        }
        match input {
            Input::Key(key) => self.key(key, cx),
            Input::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                let at = Position::new(mouse.column, mouse.row);
                if let Some(key) = self.buttons.iter().find(|(a, _)| a.contains(at)).and_then(|(_, k)| parse_key(k)) {
                    self.key(&key, cx);
                }
            }
            _ => {}
        }
    }

    fn message(&mut self, message: &Message, cx: &mut Cx) {
        let Message::MeetingDeleted { id, error } = message else { return };
        if *id != self.meeting.id {
            return;
        }
        if error.is_none() {
            cx.dismiss(Outcome::MeetingDeleted);
        } else {
            cx.close();
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        if self.deleting { vec![] } else { vec![binding("y", "Delete"), binding("esc", "Keep it")] }
    }
}

// ---------------------------------------------------------------- one meeting

fn keys() -> [Binding; 7] {
    [
        binding("esc", "Close"),
        binding("s", "Name speakers"),
        binding("o", "Open summary"),
        binding("t", "Open transcript"),
        binding("f", "Show in Finder"),
        binding("y", "Copy summary"),
        binding("x", "Delete"),
    ]
}

struct MeetingDetails {
    meeting: Meeting,
    /// summary.md, if there is one to show.
    summary: String,
    body: ScrollText,
    /// The keys drawn inside the box, for a terminal too narrow to show them all in the footer.
    more_keys: Vec<(Rect, &'static str)>,
}

fn header(m: &Meeting) -> Vec<Line<'static>> {
    let mut when = started(m);
    if let Some(ended) = m.ended.as_deref().and_then(|e| e.parse::<NaiveDateTime>().ok()) {
        when += &ended.format("–%H:%M").to_string();
    }
    let mut seen = HashSet::new();
    let who: Vec<String> =
        m.speakers.iter().map(|(_, label)| labels::shown(m, label)).filter(|w| seen.insert(w.clone())).collect();
    let people = match who.len() {
        0 => String::new(),
        n => format!("{n} speaker{}", plural(n)),
    };
    let facts = [when, clock(query::length_s(m)), people, cost(m)];
    let facts: Vec<String> = facts.into_iter().filter(|f| !f.is_empty()).collect();
    let name = Some(query::display_name(m)).filter(|n| !n.is_empty()).unwrap_or_else(|| m.id.clone());
    let models = format!("transcribed by {} · {} · summary by {}", m.model, cleaned_by(m), m.summary_model);
    let mut lines = vec![
        Line::from(styled(name, bold())),
        Line::from(styled(facts.join(" · "), dim())),
        Line::from(styled(models, dim())),
    ];
    if !who.is_empty() {
        let mut line = Line::from(format!("speakers: {}", who.join(", ")));
        if who.iter().any(|w| m.speakers.iter().any(|(_, label)| label == w)) {
            line.push_span(styled("  (s names them)", dim()));
        }
        lines.push(line);
    }
    if let Some((what, action)) = query::attention(m) {
        let status = m.summary_status.as_deref().unwrap_or("");
        let reason = if action == Some("summarize") { status.strip_prefix("failed: ").unwrap_or(status) } else { "" };
        let reason = if reason.is_empty() { String::new() } else { format!(" ({reason})") };
        lines.push(Line::from(styled(format!("{what}{reason}"), yellow())));
        if let Some(action) = action {
            let fix = format!("to fix it, run: whisperer meetings {action} {}", m.id);
            lines.push(Line::from(styled(fix, yellow())));
        }
    }
    lines
}

impl MeetingDetails {
    fn new(meeting: Meeting) -> Self {
        let mut details =
            MeetingDetails { meeting, summary: String::new(), body: ScrollText::default(), more_keys: vec![] };
        details.read();
        details
    }

    fn read(&mut self) {
        let m = &self.meeting;
        let text = (m.summary_status.as_deref() == Some("ok")).then(|| std::fs::read(m.summary_path()).ok()).flatten();
        self.summary = text.map_or(String::new(), |t| String::from_utf8_lossy(&t).trim().to_string());
        let mut lines = header(m);
        if !self.summary.is_empty() {
            lines.push(Line::default());
            lines.extend(markdown(&self.summary).lines); // it can quote anything said in the meeting
        }
        self.body.set(Text::from(lines));
    }

    fn name_speakers(&self, cx: &mut Cx) {
        if labels::voices(&self.meeting, 1).is_empty() || !self.meeting.transcript_path().exists() {
            return cx.notify(Severity::Warning, "This meeting has no transcribed speakers yet", 4.0);
        }
        cx.push(SpeakersScreen::new(self.meeting.clone()));
    }

    /// The first of the files that is there.
    fn file(wanted: PathBuf, other: PathBuf) -> Option<PathBuf> {
        [wanted, other].into_iter().find(|p| p.exists())
    }

    fn open(path: Option<PathBuf>, reveal: bool, cx: &mut Cx) {
        let Some(path) = path else {
            return cx.notify(Severity::Error, "this meeting has no transcript or summary yet", 5.0);
        };
        let system = cx.system.clone();
        cx.spawn("open", move |mailbox| {
            if let Err(e) = system.open(&path, reveal) {
                mailbox.send(Message::Notify(Toast::new(Severity::Error, e, 5.0)));
            }
        });
    }

    fn key(&mut self, key: &KeyEvent, cx: &mut Cx) {
        let m = &self.meeting;
        let (summary, transcript) = (m.summary_path(), m.transcript_path());
        let is = |name: &str| is_key(key, name);
        if is("esc") || is("v") || is("q") {
            cx.close();
        } else if is("x") {
            ask_to_delete(m, cx);
        } else if is("s") {
            self.name_speakers(cx);
        } else if is("o") {
            Self::open(Self::file(summary, transcript), false, cx);
        } else if is("t") {
            Self::open(Self::file(transcript, summary), false, cx);
        } else if is("f") {
            Self::open(Some(Self::file(summary, transcript).unwrap_or_else(|| m.path.clone())), true, cx);
        } else if is("y") {
            if self.summary.is_empty() {
                cx.notify(Severity::Warning, "There is no summary to copy", 3.0);
            } else {
                cx.copy(&self.summary, "the summary");
            }
        } else {
            self.body.input(&Input::Key(*key));
        }
    }
}

impl Screen for MeetingDetails {
    fn draw(&mut self, c: &mut Canvas, area: Rect, _cx: &Cx) {
        let keys = keys();
        let mut footer = Canvas::new(Rect::new(0, 0, area.width, 1));
        let all = footer.area();
        let shown = draw_footer(&mut footer, all, &keys).len();
        let extra = u16::from(shown < keys.len());
        let width = percent(area.width, 90).min(110);
        let height = self.body.height(width.saturating_sub(4)).saturating_add(2 + extra);
        let inside = modal(c, area, width, height.min(percent(area.height, 85)), Line::default());
        let [body, more] = Layout::vertical([Constraint::Fill(1), Constraint::Length(extra)]).areas(inside);
        self.body.draw(c, body, true);
        self.more_keys = draw_footer(c, more, &keys[shown..]);
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        match input {
            Input::Key(key) => self.key(key, cx),
            Input::Mouse(mouse) => {
                let at = Position::new(mouse.column, mouse.row);
                let down = mouse.kind == MouseEventKind::Down(MouseButton::Left);
                match self.more_keys.iter().find(|(a, _)| down && a.contains(at)).and_then(|(_, k)| parse_key(k)) {
                    Some(key) => self.key(&key, cx),
                    None => {
                        self.body.input(input);
                    }
                }
            }
            Input::Paste(_) => {}
        }
    }

    fn outcome(&mut self, outcome: &Outcome, cx: &mut Cx) {
        if matches!(outcome, Outcome::MeetingDeleted) {
            cx.close();
        }
    }

    fn message(&mut self, message: &Message, _cx: &mut Cx) {
        // Deleted meanwhile: keep what is shown.
        if matches!(message, Message::MeetingsChanged)
            && let Ok(meeting) = store::load_meta(&self.meeting.path)
        {
            self.meeting = meeting;
            self.read();
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        keys().into()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::fs;

    use chrono::NaiveDate;

    use super::super::testing::{Rig, Setup};
    use super::*;
    use crate::config::Config;
    use crate::meeting::session::{SessionEvent, State};
    use crate::util::lock;

    const SUMMARY: &str = "## Summary\nWe agreed on the rent.\n\n## Action items\n- [ ] Call Anna\n";

    /// A finished meeting with two speakers; without a summary, one that failed.
    pub fn meeting(config: &Config, title: &str, minute: u32, summary: Option<&str>) -> Meeting {
        let at = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap().and_hms_opt(10, minute, 0).unwrap();
        let mut m = store::create(&config.paths, at, Some(title), "stt/x", "llm/y").unwrap();
        m.ended = Some(format!("2026-12-21T10:{:02}:30", minute + 12));
        m.duration_s = 750.0;
        (m.cost_stt, m.cost_summary, m.cost_cleanup) = (0.02, 0.01, 0.01);
        m.speakers = vec![("c1:0".into(), "Speaker 1".into()), ("c1:1".into(), "Speaker 2".into())];
        fs::write(m.transcript_path(), "**Speaker 1** (00:00) hi\n").unwrap();
        match summary {
            Some(text) => {
                m.summary_status = Some("ok".into());
                fs::write(m.summary_path(), text).unwrap();
            }
            None => m.summary_status = Some("failed: HTTP 500".into()),
        }
        store::save_meta(&m).unwrap();
        m
    }

    fn rig(prepare: impl FnOnce(&Config)) -> Rig {
        Setup::default().start(|config, _| prepare(config))
    }

    /// Wait until this many files were opened; the last as (name, shown in Finder).
    fn opened(r: &mut Rig, count: usize) -> (String, bool) {
        r.wait(|r| lock(&r.system.opened).len() == count);
        let (path, reveal) = lock(&r.system.opened).last().cloned().unwrap();
        (path.file_name().unwrap().to_string_lossy().into_owned(), reveal)
    }

    #[test]
    fn lists_meetings_and_opens_their_details() {
        let mut r = rig(|c| {
            meeting(c, "Budget", 0, Some(SUMMARY));
            meeting(c, "Hiring [draft] – ääni", 20, None);
        });
        r.press(&["h"]);
        r.sees("Meetings · 2 recorded");
        let lines = r.lines();
        let row = |what: &str| lines.iter().position(|l| l.contains(what)).unwrap();
        assert!(row("Hiring [draft] – ääni") < row("Budget"), "newest first");
        assert!(lines[row("Hiring [draft]")].contains("no summary"));
        for part in ["2026-12-21 10:00", "12:30", "$0.04"] {
            assert!(lines[row("Budget")].contains(part), "{part}");
        }

        r.press(&["down", "enter"]);
        for part in [
            "Budget",
            "2026-12-21 10:00–10:12 · 12:30 · 2 speakers · $0.04",
            "transcribed by stt/x · not cleaned up · summary by llm/y",
            "speakers: Speaker 1, Speaker 2  (s names them)",
            "We agreed on the rent.",
        ] {
            r.sees(part);
        }
        r.press(&["o"]);
        assert_eq!(opened(&mut r, 1), ("summary.md".into(), false));
        r.press(&["t"]);
        assert_eq!(opened(&mut r, 2), ("transcript.md".into(), false));
        r.press(&["f"]);
        assert_eq!(opened(&mut r, 3), ("summary.md".into(), true));
        r.press(&["y"]);
        assert!(lock(&r.world.copied).last().unwrap().contains("We agreed on the rent."));
        r.sees("Copied the summary");

        r.press(&["esc"]);
        r.sees("Meetings · 2 recorded");
        r.sees_not("We agreed");
        r.press(&["v"]);
        r.sees("Hiring");
        r.press(&["q", "h"]);
        r.sees_not("Meetings · 2 recorded");
    }

    #[test]
    fn a_click_opens_the_details_and_open_errors_are_shown() {
        let mut r = rig(|c| {
            meeting(c, "Budget", 0, Some(SUMMARY));
        });
        *lock(&r.system.open_error) = Some("no app for this".into());
        r.press(&["h"]);
        r.click("Budget");
        r.sees("speakers: Speaker 1");
        r.press(&["o"]);
        r.wait_for("no app for this");
    }

    #[test]
    fn details_without_a_summary_say_how_to_get_one() {
        let mut id = String::new();
        let mut r = rig(|c| id = meeting(c, "Hiring", 0, None).id);
        r.press(&["h", "enter"]);
        r.sees("no summary (HTTP 500)");
        r.sees(&format!("to fix it, run: whisperer meetings summarize {id}"));
        r.press(&["y"]);
        r.sees("There is no summary to copy");
        // The best there is.
        r.press(&["o"]);
        assert_eq!(opened(&mut r, 1), ("transcript.md".into(), false));
        r.press(&["f"]);
        assert_eq!(opened(&mut r, 2), ("transcript.md".into(), true));
    }

    #[test]
    fn a_meeting_without_files_has_nothing_to_open_or_name() {
        let mut id = String::new();
        let mut r = rig(|c| {
            let m = meeting(c, "Empty", 0, None);
            fs::remove_file(m.transcript_path()).unwrap();
            id = m.id;
        });
        r.press(&["h", "enter", "o"]);
        r.sees("this meeting has no transcript or summary yet");
        r.press(&["s"]);
        r.sees("This meeting has no transcribed speakers yet");
        r.press(&["f"]);
        assert_eq!(opened(&mut r, 1), (id, true));
    }

    #[test]
    fn the_list_and_details_follow_what_happens() {
        let mut r = rig(|_| {});
        r.press(&["h"]);
        r.sees("Meetings · none yet, shift+m records one");
        r.press(&["M"]); // works from here too
        assert_eq!(lock(&r.system.meeting.calls).len(), 1);
        let m = meeting(&r.config, "Budget", 0, Some(SUMMARY));
        r.meeting(State::Idle, SessionEvent::Finished { name: "Budget".into(), you_open: false });
        r.wait_for("Meetings · 1 recorded");

        // A newer one appears above; the same meeting stays selected.
        meeting(&r.config, "Older", 1, Some(SUMMARY));
        r.press(&["enter"]);
        r.press(&["esc"]);
        meeting(&r.config, "Newest", 30, Some(SUMMARY));
        r.app.send(Message::MeetingsChanged);
        r.wait_for("Meetings · 3 recorded");
        r.press(&["enter"]);
        r.sees("10:00–10:12");

        fs::write(m.summary_path(), "Written again.").unwrap();
        r.app.send(Message::MeetingsChanged);
        r.wait_for("Written again.");
        // Deleted meanwhile: what is shown stays.
        fs::remove_dir_all(&m.path).unwrap();
        r.app.send(Message::MeetingsChanged);
        r.app.pump();
        r.sees("Written again.");
        r.press(&["esc"]);
        r.sees("Meetings · 2 recorded");
    }

    #[test]
    fn list_keys_cannot_touch_the_dictation_history() {
        let mut r = rig(|_| {});
        r.press(&["h", "c", "x", "m"]);
        r.sees("Meetings · none yet");
        assert_eq!(r.saved("cleanup"), None);
    }

    #[test]
    fn deleting_asks_first_and_works_from_the_list_and_the_details() {
        let mut r = rig(|c| {
            for (i, name) in ["First", "Second", "Third"].into_iter().enumerate() {
                meeting(c, name, i as u32, Some(SUMMARY));
            }
        });
        let left = |r: &Rig| store::list_meetings(&r.config.paths).len();
        r.press(&["h", "x"]);
        r.sees("Delete this meeting?");
        r.sees("deleted for good");
        r.press(&["x", "x", "enter", "space"]); // held, or a habit
        assert_eq!(left(&r), 3);
        r.press(&["esc"]);
        r.sees_not("Delete this meeting?");
        assert_eq!(left(&r), 3);

        r.press(&["x", "y"]);
        r.wait_for("Meetings · 2 recorded");
        r.sees_not("Third");
        r.press(&["enter", "x"]);
        r.click("y Delete");
        r.wait_for("Meetings · 1 recorded"); // the details are closed too
        r.sees("First");
        r.sees_not("We agreed on the rent.");
        assert_eq!(left(&r), 1);
    }

    #[test]
    fn a_meeting_in_use_is_not_deleted() {
        let mut m = None;
        let mut r = rig(|c| m = Some(meeting(c, "Budget", 0, Some(SUMMARY))));
        let m = m.unwrap();
        let held = store::acquire(&m).unwrap().unwrap();
        r.press(&["h", "x"]);
        r.sees("still being recorded or written");
        r.sees_not("Delete this meeting?");
        drop(held);
        r.press(&["x"]);
        let _held = store::acquire(&m).unwrap().unwrap(); // while we were asking
        r.press(&["y"]);
        r.wait_for("this meeting is still being recorded");
        assert!(m.path.exists());
        r.sees_not("Delete this meeting?");
    }

    #[test]
    fn details_scroll_and_every_key_can_be_clicked_at_80_columns() {
        let long: String = (0..60).map(|i| format!("- point {i}\n")).collect();
        let mut r = rig(|c| {
            meeting(c, "Budget", 0, Some(&long));
        });
        r.size = (80, 24);
        r.press(&["h", "enter"]);
        r.sees_not("point 59");
        r.press(&["end"]);
        r.sees("point 59");
        r.app.send(Message::MeetingsChanged);
        r.app.pump();
        r.sees("point 59");
        r.click("y Copy summary");
        assert!(lock(&r.world.copied).last().unwrap().contains("point 59"));
    }

    #[test]
    fn any_size_can_be_drawn() {
        let mut r = rig(|c| {
            meeting(c, "漢字 👨\u{200d}👩\u{200d}👧 a\u{308}", 0, Some("# Äänestys\n\n| a | b |\n|-|-|\n| 漢 | 1 |"));
        });
        for keys in [["h"], ["enter"], ["x"]] {
            r.press(&keys);
            for width in [1, 2, 5, 20, 80] {
                for height in [1, 2, 3, 6, 24] {
                    r.size = (width, height);
                    r.draw();
                }
            }
        }
    }

    #[test]
    fn details_name_the_cleanup_model() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = meeting(&Config::for_test(dir.path()), "Budget", 0, None);
        assert_eq!(cleaned_by(&m), "not cleaned up");
        m.cleanup_status = Some("ok".into()); // recorded before the model was kept
        assert_eq!(cleaned_by(&m), "cleaned up (model not recorded)");
        m.cleanup_model = Some("llm/z".into());
        assert_eq!(cleaned_by(&m), "cleaned up by llm/z");
        m.cleanup_status = Some("partial: 1 of 3 turns kept as transcribed".into());
        assert_eq!(cleaned_by(&m), "partly cleaned up by llm/z");
        (m.cleanup_model, m.cleanup_status) = (None, Some("failed: no answer".into()));
        assert_eq!(cleaned_by(&m), "cleanup failed");
    }
}
