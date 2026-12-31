//! The list of meetings and one meeting's details.

use std::collections::HashSet;
use std::path::PathBuf;

use chrono::NaiveDateTime;
use crossterm::event::{KeyEvent, MouseButton, MouseEvent, MouseEventKind};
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
use crate::meeting::labels;
use crate::meeting::query::{self, Attention, FixAction};
use crate::meeting::store::{self, ChunkStatus, Meeting, StepStatus};
use crate::util::plural;

fn yellow() -> Style {
    Style::new().fg(Color::Yellow)
}

/// "2026-12-21 10:00"
fn started(m: &Meeting) -> String {
    m.started.chars().take(16).collect::<String>().replace('T', " ")
}

/// The meeting's name, or `fallback` if it has none.
pub(super) fn name_or(m: &Meeting, fallback: &str) -> String {
    let name = query::display_name(m);
    if name.is_empty() { fallback.into() } else { name }
}

/// The key of the button that was clicked, if one was.
fn clicked(buttons: &[(Rect, &'static str)], mouse: &MouseEvent) -> Option<KeyEvent> {
    if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
        return None;
    }
    let at = Position::new(mouse.column, mouse.row);
    buttons.iter().find(|(area, _)| area.contains(at)).and_then(|(_, key)| parse_key(key))
}

fn cost(m: &Meeting) -> String {
    format!("${:.2}", m.cost())
}

fn cleaned_by(m: &Meeting) -> String {
    let status = m.cleanup_state();
    if let Some(model) = m.cleanup_model.as_deref().filter(|c| !c.is_empty()) {
        let partly = if matches!(status, StepStatus::Partial(_)) { "partly " } else { "" };
        return format!("{partly}cleaned up by {model}");
    }
    match status {
        StepStatus::None => "not cleaned up",
        StepStatus::Ok | StepStatus::Partial(_) => "cleaned up (model not recorded)",
        StepStatus::Failed(_) => "cleanup failed",
    }
    .into()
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
            let mut name = Line::from(name_or(m, "(no name)"));
            if let Some(Attention { note, .. }) = query::attention(m) {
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
            let busy = cx.is_meeting_busy(&meeting.id);
            cx.push(MeetingDetails::new(meeting.clone(), busy));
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

/// Whether something else is writing to the meeting, which the user is told then. A job of ours
/// counts from its start: its process takes the meeting's lock only a moment later.
fn refuse_busy(meeting: &Meeting, cx: &mut Cx) -> bool {
    let busy = cx.is_meeting_busy(&meeting.id) || store::busy(meeting);
    if busy {
        cx.notify(Severity::Warning, "This meeting is still being recorded or written", 4.0);
    }
    busy
}

// ---------------------------------------------------------------- deleting

fn ask_to_delete(meeting: &Meeting, cx: &mut Cx) {
    if refuse_busy(meeting, cx) {
        return;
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
        let name = name_or(m, "(no name)");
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
            Input::Mouse(mouse) => {
                if let Some(key) = clicked(&self.buttons, mouse) {
                    self.key(&key, cx);
                }
            }
            Input::Paste(_) => {}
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

// ---------------------------------------------------------------- re-finalizing

/// Whether the meeting already has a finished transcript and summary, so running `finalize` again
/// would re-run speaker matching, cleanup and summary without any unfinished chunks.
fn already_finalized(m: &Meeting) -> bool {
    let ended = m.ended.as_deref().is_some_and(|s| !s.is_empty());
    ended
        && m.chunks.iter().all(|c| c.status == ChunkStatus::Done)
        && m.transcript_path().exists()
        && m.summary_state() == StepStatus::Ok
        && m.summary_path().exists()
        && !matches!(m.cleanup_state(), StepStatus::Failed(_))
}

/// Asks before re-finalizing a meeting that is already finalized, so an accidental `shift+f`
/// doesn't spend API tokens re-running speaker matching, cleanup and summary.
struct ConfirmFinalize {
    meeting: Meeting,
    buttons: Vec<(Rect, &'static str)>,
}

impl ConfirmFinalize {
    fn key(&mut self, key: &KeyEvent, cx: &mut Cx) {
        if is_key(key, "esc") || is_key(key, "n") || is_key(key, "q") {
            cx.close();
        } else if is_key(key, "F") || is_key(key, "y") {
            cx.close();
            if !refuse_busy(&self.meeting, cx) {
                cx.finalize_meeting(self.meeting.clone());
            }
        }
    }
}

impl Screen for ConfirmFinalize {
    fn draw(&mut self, c: &mut Canvas, area: Rect, cx: &Cx) {
        let m = &self.meeting;
        let mut text = ScrollText::default();
        text.set(Text::from(vec![
            Line::from(styled(name_or(m, "(no name)"), bold())),
            Line::from(styled(format!("{} · {}", started(m), clock(query::length_s(m))), dim())),
            Line::default(),
            Line::from(
                "Already finalized. Re-finalizing re-runs speaker matching, cleanup and summary (uses API tokens).",
            ),
        ]));
        let width = area.width.min(64);
        let height = text.height(width.saturating_sub(4)).saturating_add(4).min(area.height);
        let inside = modal(c, area, width, height, Line::from("Meeting already finalized"));
        let [body, _, keys] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1), Constraint::Length(1)]).areas(inside);
        text.draw(c, body, false);
        self.buttons = draw_footer(c, keys, &self.bindings(cx));
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        match input {
            Input::Key(key) => self.key(key, cx),
            Input::Mouse(mouse) => {
                if let Some(key) = clicked(&self.buttons, mouse) {
                    self.key(&key, cx);
                }
            }
            Input::Paste(_) => {}
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![Binding { key: "F", shown: "shift+f", what: "Re-finalize" }, binding("esc", "Cancel")]
    }
}

// ---------------------------------------------------------------- one meeting

fn keys() -> [Binding; 9] {
    [
        binding("esc", "Close"),
        binding("s", "Name speakers"),
        binding("o", "Open summary"),
        binding("t", "Open transcript"),
        binding("f", "Show in Finder"),
        binding("y", "Copy summary"),
        binding("r", "Re-summarize"),
        Binding { key: "F", shown: "shift+f", what: "Finalize" },
        binding("x", "Delete"),
    ]
}

struct MeetingDetails {
    meeting: Meeting,
    /// summary.md, if there is one to show.
    summary: String,
    body: ScrollText,
    /// Whether a background finalize/summarize job is currently running for this meeting.
    busy: bool,
    /// The keys drawn inside the box, for a terminal too narrow to show them all in the footer.
    more_keys: Vec<(Rect, &'static str)>,
}

fn header(m: &Meeting, busy: bool) -> Vec<Line<'static>> {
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
    let models = format!("transcribed by {} · {} · summary by {}", m.model, cleaned_by(m), m.summary_model);
    let mut lines = vec![
        Line::from(styled(name_or(m, &m.id), bold())),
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
    if busy {
        lines.push(Line::from(styled("Processing in background…", Style::new().fg(Color::Cyan))));
    } else {
        lines.extend(attention(m).into_iter().map(|line| Line::from(styled(line, yellow()))));
    }
    lines
}

/// What is wrong with the meeting and how to fix it; empty if nothing is.
fn attention(m: &Meeting) -> Vec<String> {
    let Some(Attention { mut note, action }) = query::attention(m) else { return vec![] };
    let Some(action) = action else { return vec![note] };
    let shortcut = match action {
        FixAction::Summarize => "press r to retry summary, or shift+f to finalize",
        FixAction::Finalize => "press shift+f to finalize",
    };
    if action == FixAction::Summarize
        && let StepStatus::Failed(why) = m.summary_state()
        && !why.is_empty()
    {
        note.push_str(&format!(" ({why})"));
    }
    vec![note, format!("{shortcut} (CLI: whisperer meetings {} {})", action.as_str(), m.id)]
}

impl MeetingDetails {
    fn new(meeting: Meeting, busy: bool) -> Self {
        let mut details =
            MeetingDetails { meeting, summary: String::new(), body: ScrollText::default(), busy, more_keys: vec![] };
        details.read();
        details
    }

    fn read(&mut self) {
        let m = &self.meeting;
        let text = (m.summary_state() == StepStatus::Ok).then(|| std::fs::read(m.summary_path()).ok()).flatten();
        self.summary = text.map_or(String::new(), |t| String::from_utf8_lossy(&t).trim().to_string());
        self.rebuild();
    }

    fn rebuild(&mut self) {
        let mut lines = header(&self.meeting, self.busy);
        if !self.summary.is_empty() {
            lines.push(Line::default());
            lines.extend(markdown(&self.summary).lines); // it can quote anything said in the meeting
        }
        self.body.set(Text::from(lines));
    }

    fn set_busy(&mut self, busy: bool) {
        if busy != self.busy {
            self.busy = busy;
            self.rebuild();
        }
    }

    /// Ask the dashboard for a background job, and show it at once.
    fn start_job(&mut self, job: fn(&mut Cx, Meeting), cx: &mut Cx) {
        self.set_busy(true);
        job(cx, self.meeting.clone());
    }

    fn summarize(&mut self, cx: &mut Cx) {
        if refuse_busy(&self.meeting, cx) {
            return;
        }
        if !self.meeting.transcript_path().exists() {
            let said = "This meeting has no transcript yet — press shift+f to finalize";
            return cx.notify(Severity::Warning, said, 5.0);
        }
        self.start_job(Cx::summarize_meeting, cx);
    }

    fn finalize(&mut self, cx: &mut Cx) {
        if refuse_busy(&self.meeting, cx) {
            return;
        }
        if already_finalized(&self.meeting) {
            cx.push(ConfirmFinalize { meeting: self.meeting.clone(), buttons: vec![] });
        } else {
            self.start_job(Cx::finalize_meeting, cx);
        }
    }

    fn name_speakers(&self, cx: &mut Cx) {
        if refuse_busy(&self.meeting, cx) {
            return;
        }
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
        } else if is("r") {
            self.summarize(cx);
        } else if is("F") {
            self.finalize(cx);
        } else {
            self.body.input(&Input::Key(*key));
        }
    }
}

impl Screen for MeetingDetails {
    fn draw(&mut self, c: &mut Canvas, area: Rect, cx: &Cx) {
        self.set_busy(cx.is_meeting_busy(&self.meeting.id));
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
            Input::Mouse(mouse) => match clicked(&self.more_keys, mouse) {
                Some(key) => self.key(&key, cx),
                None => {
                    self.body.input(input);
                }
            },
            Input::Paste(_) => {}
        }
    }

    fn outcome(&mut self, outcome: &Outcome, cx: &mut Cx) {
        if matches!(outcome, Outcome::MeetingDeleted) {
            cx.close();
        }
    }

    fn message(&mut self, message: &Message, cx: &mut Cx) {
        // Deleted meanwhile: keep what is shown.
        if matches!(message, Message::MeetingsChanged | Message::Summarized { .. } | Message::Finalized { .. }) {
            let busy = cx.is_meeting_busy(&self.meeting.id);
            if let Ok(meeting) = store::load_meta(&self.meeting.path) {
                self.meeting = meeting;
                self.busy = busy;
                self.read();
            } else {
                self.set_busy(busy);
            }
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        keys().into()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::fs;
    use std::sync::mpsc;
    use std::time::Duration;

    use chrono::NaiveDate;

    use super::super::testing::{Rig, Setup};
    use super::*;
    use crate::config::Config;
    use crate::meeting::session::{SessionEvent, State};
    use crate::meeting::store::{ChunkMeta, ChunkStatus};
    use crate::openrouter::Segment;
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
        let segment = |speaker| Segment { start: 0.0, end: 2.0, speaker, text: "hi".into() };
        m.chunks = vec![ChunkMeta {
            index: 1,
            offset_s: 0.0,
            duration_s: 750.0,
            status: ChunkStatus::Done,
            error: None,
            segments: vec![segment(0), segment(1)],
            sides: Default::default(),
        }];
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
        r.sees(&format!("press r to retry summary, or shift+f to finalize (CLI: whisperer meetings summarize {id})"));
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
        r.meeting(State::Idle, SessionEvent::Finished { name: "Budget".into(), you_open: false, ok: true });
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

    /// How many (finalize, summarize) jobs have started.
    fn jobs(r: &Rig) -> (usize, usize) {
        (lock(&r.system.finalized).len(), lock(&r.system.summarized).len())
    }

    #[test]
    fn a_meeting_with_a_job_refuses_other_work_before_the_job_has_its_lock() {
        for (job, started, done) in [("F", (1, 0), "Budget: finalized"), ("r", (0, 1), "the summary is rewritten")] {
            let mut m = None;
            let mut r = rig(|c| m = Some(meeting(c, "Budget", 0, Some(SUMMARY))));
            let m = m.unwrap();
            // The job hangs before it does anything, and nobody holds the meeting's lock.
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let hook = if job == "F" { &r.system.on_finalize } else { &r.system.on_summarize };
            *lock(hook) = Some(Box::new(move |id| {
                let _ = entered_tx.send(id.to_owned());
                let _ = release_rx.recv();
                (true, String::new())
            }));
            r.press(&["h", "enter"]);
            r.sees_not("Processing in background…");
            if job == "F" {
                r.press(&["F", "F"]); // already finalized asks before re-running
            } else {
                r.press(&[job]);
            }
            assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)).unwrap(), m.id);
            r.sees("Processing in background…");
            assert!(!store::busy(&m));
            for key in ["r", "F", "x", "s"] {
                while !r.app.toasts().is_empty() {
                    r.press(&["ctrl+g"]);
                }
                r.press(&[key]);
                r.sees("still being recorded or written");
                r.sees("Processing in background…");
                r.sees_not("Delete this meeting?");
                r.sees_not("Meeting already finalized");
                r.sees_not("Who is who?");
            }
            r.press(&["esc", "ctrl+g", "x"]); // from the list
            r.sees("still being recorded or written");
            r.sees_not("Delete this meeting?");
            r.press(&["enter"]); // details opened during the job know of it too
            r.sees("Processing in background…");

            release_tx.send(()).unwrap();
            r.wait_for(done);
            assert_eq!(jobs(&r), started, "{job}");
            r.sees_not("Processing in background…");
            r.press(&["s"]);
            r.sees("Who is who?");
            r.press(&["esc", "x"]);
            r.sees("Delete this meeting?");
        }
    }

    #[test]
    fn a_job_that_panics_is_told_and_can_be_tried_again() {
        for (job, done) in [("F", "Budget: finalized"), ("r", "the summary is rewritten")] {
            let mut id = String::new();
            let mut r = rig(|c| id = meeting(c, "Budget", 0, Some(SUMMARY)).id);
            let hook = if job == "F" { &r.system.on_finalize } else { &r.system.on_summarize };
            *lock(hook) = Some(Box::new(|_| panic!("this is a test")));
            r.press(&["h", "enter"]);
            if job == "F" {
                r.press(&["F", "F"]);
            } else {
                r.press(&[job]);
            }
            r.wait_for("Budget: stopped unexpectedly");
            assert_eq!(r.app.toasts().last().unwrap().severity, Severity::Error);
            r.sees_not("Processing in background…");

            if job == "F" {
                r.press(&["F", "F"]);
            } else {
                r.press(&[job]);
            }
            r.wait_for(done);
            r.sees_not("Processing in background…");
            let tried = if job == "F" { &r.system.finalized } else { &r.system.summarized };
            assert_eq!(*lock(tried), [id.clone(), id]);
        }
    }

    #[test]
    fn speakers_of_a_meeting_in_use_are_not_named() {
        let mut m = None;
        let mut r = rig(|c| m = Some(meeting(c, "Budget", 0, Some(SUMMARY))));
        let _held = store::acquire(&m.unwrap()).unwrap().unwrap();
        r.press(&["h", "enter", "s"]);
        r.sees("still being recorded or written");
        r.sees_not("Who is who?");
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
        r.sees("shift+f Finalize");
        r.sees("r Re-summarize");
    }

    #[test]
    fn details_can_finalize_and_resummarize_in_app() {
        let mut id = String::new();
        let mut r = rig(|c| id = meeting(c, "Hiring", 0, None).id);
        *lock(&r.system.finalize_result) = (true, "saved".into());
        *lock(&r.system.summary) = (false, "HTTP 500".into());
        r.press(&["h", "enter"]);
        r.press(&["F"]);
        r.wait_for("Hiring: finalized");
        assert_eq!(*lock(&r.system.finalized), [id.clone()]);

        r.press(&["r"]);
        r.wait_for("Hiring: HTTP 500");
        assert_eq!(*lock(&r.system.summarized), [id.clone()]);

        // Busy meeting refuses both.
        let m = store::list_meetings(&r.config.paths).remove(0);
        let _held = store::acquire(&m).unwrap().unwrap();
        r.press(&["F"]);
        r.sees("still being recorded or written");
        assert_eq!(lock(&r.system.finalized).len(), 1);
    }

    #[test]
    fn finalized_meetings_ask_before_refinalizing() {
        let mut m = None;
        let mut r = rig(|c| m = Some(meeting(c, "Budget", 0, Some(SUMMARY))));
        let m = m.unwrap();
        r.press(&["h", "enter", "F"]);
        r.sees("Meeting already finalized");
        r.sees("uses API tokens");
        // Habitual enter/space must not confirm.
        r.press(&["enter", "space"]);
        r.sees("Meeting already finalized");
        assert!(lock(&r.system.finalized).is_empty());

        // Esc, n, and Cancel all leave it untouched.
        for cancel in ["esc", "n", "q"] {
            r.press(&[cancel]);
            r.sees_not("Meeting already finalized");
            assert!(lock(&r.system.finalized).is_empty());
            r.press(&["F"]);
            r.sees("Meeting already finalized");
        }
        r.click("esc Cancel");
        r.sees_not("Meeting already finalized");
        assert!(lock(&r.system.finalized).is_empty());

        // Confirming via second shift+f, y, or clicking Re-finalize runs finalize.
        r.press(&["F", "F"]);
        r.sees_not("Meeting already finalized");
        r.wait_for("Budget: finalized");
        assert_eq!(lock(&r.system.finalized).len(), 1);

        r.press(&["F", "y"]);
        r.wait(|r| lock(&r.system.finalized).len() == 2);

        r.press(&["F"]);
        r.click("shift+f Re-finalize");
        r.wait(|r| lock(&r.system.finalized).len() == 3);

        // If another process takes the lock while the confirmation is open, confirming refuses cleanly.
        r.press(&["F"]);
        let _held = store::acquire(&m).unwrap().unwrap();
        r.press(&["F"]);
        r.sees_not("Meeting already finalized");
        r.sees("still being recorded or written");
        assert_eq!(lock(&r.system.finalized).len(), 3);
    }

    #[test]
    fn unfinished_or_failed_meetings_finalize_without_asking() {
        // Incomplete, failed chunk, failed cleanup, or missing summary all finalize on the first press.
        for case in ["incomplete", "failed_chunk", "failed_cleanup", "missing_summary"] {
            let mut r = rig(|c| {
                let mut m = meeting(c, "Budget", 0, Some(SUMMARY));
                match case {
                    "incomplete" => m.ended = None,
                    "failed_chunk" => m.chunks.push(store::ChunkMeta {
                        index: 1,
                        offset_s: 0.0,
                        duration_s: 10.0,
                        status: ChunkStatus::Failed,
                        error: Some("503".into()),
                        segments: vec![],
                        sides: Default::default(),
                    }),
                    "failed_cleanup" => m.cleanup_status = Some("failed: timeout".into()),
                    "missing_summary" => fs::remove_file(m.summary_path()).unwrap(),
                    _ => unreachable!(),
                }
                store::save_meta(&m).unwrap();
            });
            r.press(&["h", "enter", "F"]);
            r.sees_not("Meeting already finalized");
            r.wait_for("Budget: finalized");
            assert_eq!(lock(&r.system.finalized).len(), 1, "{case}");
        }
    }

    #[test]
    fn any_size_can_be_drawn() {
        let mut r = rig(|c| {
            meeting(c, "漢字 👨\u{200d}👩\u{200d}👧 a\u{308}", 0, Some("# Äänestys\n\n| a | b |\n|-|-|\n| 漢 | 1 |"));
        });
        for keys in [["h"].as_slice(), &["enter"], &["F"], &["esc", "x"]] {
            r.press(keys);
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
