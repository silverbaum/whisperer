//! The dashboard: live state, recent dictations and cost, and the keys to change models, cleanup
//! and the microphone without editing config.toml. Also keeps the stack of screens over it.

use std::any::Any;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate};
use crossterm::event::{KeyEventKind, MouseButton, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Padding};

use super::fulltext::FullText;
use super::keyterms::KeytermsScreen;
use super::meetings::{MeetingsScreen, name_or};
use super::onboarding::Onboarding;
use super::pickers::{MicPicker, ModelPicker};
use super::settings::SettingsScreen;
use super::system::{MeetingControl, System};
use super::ui::{
    ACCENT, Binding, Canvas, Input, Reply, Severity, Toast, Widget, binding, bold, dim, draw_footer, draw_toast_strip,
    draw_toasts, draw_wrapped, is_key, parse_key, styled, toast_strip_height, wrapped_height,
};
use super::views::{MeetingBar, Status, money, pretty_hotkey, setting_row};
use super::widgets::{List, TextInput};
use super::{Command, Cx, FRAME, Mailbox, Message, Outcome, Pick, Recleaned, Screen, UpdateState};
use crate::cleanup::effective_reasoning;
use crate::config::{Config, Value};
use crate::devices::{self, InputDevice};
use crate::engine::{self, Dictation, Engine, Event, Mic, Phase, Settings, World};
use crate::history::{Entry, History};
use crate::meeting::session::{MessageLevel, SessionEvent, State};
use crate::meeting::store::Meeting;
use crate::permissions::{self, Permission};
use crate::util::{lock, plural};

/// Dictations shown when none are saved.
const SESSION_HISTORY_CAP: usize = 200;
/// Seconds to press a key again for what can't be undone.
const CONFIRM_S: f64 = 4.0;
/// macOS reports a new device and a new default input separately, a moment apart.
const MIC_REFRESH_DEBOUNCE: Duration = Duration::from_millis(150);
const PERMISSION_POLL: Duration = Duration::from_secs(2);
/// A pause this long ends a scroll that began before a screen closed; `SCROLL_MAX` ends it anyway.
const SCROLL_GAP: Duration = Duration::from_millis(200);
const SCROLL_MAX: Duration = Duration::from_secs(2);

const WHEN_W: u16 = 6;
const COST_W: u16 = 9;

const WRITING: &str = "writing the meeting's transcript and summary…";

/// What needs a second press.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirm {
    StopMeeting,
    DiscardMeeting,
    Quit,
}

pub struct App {
    cx: Cx,
    inbox: mpsc::Receiver<Message>,
    stack: Vec<Box<dyn Screen>>,
    dashboard: Dashboard,
    toasts: Vec<Toast>,
    toast_areas: Vec<Option<Rect>>,
    footer: Vec<(Rect, &'static str)>,
    next_tick: Option<Instant>,
    /// Set when a screen closes: until when the wheel is taken for the rest of a scroll that began
    /// on that screen, and when that ends at the latest.
    old_scroll: Option<(Instant, Instant)>,
    pub quit: bool,
    /// A file to open in the user's editor; the runner does it, since it owns the terminal.
    pub edit: Option<PathBuf>,
}

struct Dashboard {
    status: Status,
    bar: MeetingBar,
    /// The phase and model shown, to restart the clock when they change.
    last_phase: Option<(Phase, Option<String>)>,
    engine_started: bool,
    device_watcher: Option<Box<dyn Any>>,
    mic_refresh: Option<Instant>,
    device_label: String,
    missing: Vec<Permission>,
    /// When to look again; None while nothing is missing.
    permission_check: Option<Instant>,
    meeting: Option<Box<dyn MeetingControl>>,
    /// The last error shown for this recording, to avoid repeating it on exit.
    meeting_error: String,
    confirm: Option<(Confirm, Instant)>,
    history: History,
    /// Loaded and new dictations, oldest first.
    entries: Vec<Entry>,
    /// Rows of the table: indices into `entries` that match the filter.
    shown: Vec<usize>,
    table: List,
    /// The text column's width and the day the rows were made for.
    table_for: Option<(u16, NaiveDate)>,
    filter: TextInput,
    filter_open: bool,
    filter_focused: bool,
    filter_area: Rect,
    session_cost: f64,
    session_count: usize,
    last_cost: Option<f64>,
    last_time: Option<f64>,
    retrying: bool,
    retry_error: bool,
}

/// What can be done to a saved meeting in the background.
#[derive(Clone, Copy)]
enum MeetingJob {
    /// Summarize it again, e.g. after its speakers got names.
    Summarize,
    /// Retry failed chunks and rewrite transcript and summary.
    Finalize,
}

impl MeetingJob {
    fn thread(self) -> &'static str {
        match self {
            MeetingJob::Summarize => "summary",
            MeetingJob::Finalize => "finalize",
        }
    }

    fn starting(self, name: &str) -> String {
        match self {
            MeetingJob::Summarize => "Rewriting the summary…".into(),
            MeetingJob::Finalize => format!("Finalizing {name}…"),
        }
    }

    /// Blocks until it is done.
    fn run(self, system: &dyn System, id: &str) -> (bool, String) {
        match self {
            MeetingJob::Summarize => system.summarize(id),
            MeetingJob::Finalize => system.finalize(id),
        }
    }

    fn done(self, id: String, name: String, ok: bool, said: String) -> Message {
        match self {
            MeetingJob::Summarize => Message::Summarized { id, name, ok, said },
            MeetingJob::Finalize => Message::Finalized { id, name, ok, said },
        }
    }
}

/// Reports a meeting job that stopped unexpectedly (a panic), so the meeting isn't busy forever.
struct UnfinishedJob<'a> {
    job: MeetingJob,
    /// The meeting's id and name; None once the job has answered.
    meeting: Option<(String, String)>,
    mailbox: &'a Mailbox,
}

impl UnfinishedJob<'_> {
    fn finish(&mut self, ok: bool, said: String) {
        if let Some((id, name)) = self.meeting.take() {
            self.mailbox.send(self.job.done(id, name, ok, said));
        }
    }
}

impl Drop for UnfinishedJob<'_> {
    fn drop(&mut self) {
        self.finish(false, "stopped unexpectedly".into());
    }
}

fn today() -> NaiveDate {
    Local::now().date_naive()
}

fn plural_of(n: usize, what: &str) -> String {
    format!("{n} {what}{}", plural(n))
}

/// The name of the microphone in use, as the panel shows it.
fn device_label(spec: Option<&str>, inputs: &[InputDevice]) -> String {
    let default = inputs.iter().find(|d| d.is_default).map_or("none", |d| &d.name);
    match spec.filter(|s| !devices::is_default_spec(s)) {
        Some(spec) => match devices::find(spec, inputs) {
            Some(d) => d.name.clone(),
            None => format!("'{spec}' not connected, using system default ({default})"),
        },
        None => format!("system default ({default})"),
    }
}

impl App {
    /// `wake` is called from other threads after they sent something for `pump`. Nothing listens or
    /// is watched until `start`.
    pub fn new(
        config: Config,
        settings: Settings,
        world: Arc<dyn World>,
        system: Arc<dyn System>,
        mic: Arc<dyn Mic>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (tx, inbox) = mpsc::channel();
        let mailbox = Mailbox { tx, wake: Arc::new(wake) };
        let history = History::new(config.paths.history_file(), settings.history_size);
        let settings = Arc::new(std::sync::Mutex::new(settings));
        let events = mailbox.clone();
        let engine = Engine::new(settings.clone(), world.clone(), mic, config.paths.failed_dir(), move |e| {
            events.send(Message::Engine(e));
        });
        let update = UpdateState::default();
        let engine = Arc::new(engine);
        let inputs = system.list_inputs();
        let cx = Cx {
            config,
            system,
            world,
            engine,
            settings,
            inputs,
            inputs_seq: std::sync::atomic::AtomicU64::new(0),
            inputs_applied: 0,
            recleaning: std::collections::BTreeSet::new(),
            meeting_jobs: std::collections::BTreeSet::new(),
            update,
            mailbox,
            commands: vec![],
        };
        let table = List::table(&[("when", Some(WHEN_W)), ("text", None), ("cost", Some(COST_W))]);
        let mut dashboard = Dashboard {
            status: Status::new(32),
            bar: MeetingBar::new(),
            last_phase: None,
            engine_started: false,
            device_watcher: None,
            mic_refresh: None,
            device_label: String::new(),
            missing: vec![],
            permission_check: None,
            meeting: None,
            meeting_error: String::new(),
            confirm: None,
            entries: history.load(),
            history,
            shown: vec![],
            table,
            table_for: None,
            filter: TextInput::new("", "Filter history… (Esc clears)"),
            filter_open: false,
            filter_focused: false,
            filter_area: Rect::ZERO,
            session_cost: 0.0,
            session_count: 0,
            last_cost: None,
            last_time: None,
            retrying: false,
            retry_error: false,
        };
        dashboard.update_device_label(&cx);
        dashboard.refilter(None);
        App {
            cx,
            inbox,
            stack: vec![],
            dashboard,
            toasts: vec![],
            toast_areas: vec![],
            footer: vec![],
            next_tick: None,
            old_scroll: None,
            quit: false,
            edit: None,
        }
    }

    /// Start listening for the hotkey, or with `onboarding`, show the setup screen first.
    pub fn start(&mut self, onboarding: bool) {
        if onboarding {
            let screen = Onboarding::new(&self.cx);
            self.cx.push(screen);
        } else {
            self.dashboard.begin(&mut self.cx);
        }
        self.settle();
    }

    /// Let go of the engine and the meeting recorder, which finishes a meeting on its own.
    pub fn shutdown(&mut self) {
        if let Some(meeting) = &self.dashboard.meeting {
            meeting.close();
        }
        self.dashboard.device_watcher = None;
        self.stack.clear();
        self.cx.engine.shutdown();
    }

    // ------------------------------------------------------------ events

    /// Handle everything other threads have sent.
    pub fn pump(&mut self) {
        while let Ok(message) = self.inbox.try_recv() {
            self.message(message);
        }
    }

    pub(super) fn send(&self, message: Message) {
        self.cx.mailbox.send(message);
    }

    #[cfg(test)]
    pub(super) fn retrying(&self) -> bool {
        self.dashboard.retrying
    }

    fn message(&mut self, message: Message) {
        if let Message::Inputs(seq, inputs) = &message {
            if *seq < self.cx.inputs_applied {
                return;
            }
            self.cx.inputs_applied = *seq;
            self.cx.inputs.clone_from(inputs);
        }
        if let Message::Recleaned(old, _) = &message {
            self.cx.finish_reclean(old);
        }
        if let Message::Summarized { id, .. } | Message::Finalized { id, .. } = &message {
            self.cx.finish_meeting_job(id);
        }
        self.dashboard.message(&message, &mut self.cx);
        match message {
            Message::Notify(toast) => self.toasts.push(toast),
            Message::Update(state) => self.cx.update = state,
            message => {
                for screen in &mut self.stack {
                    screen.message(&message, &mut self.cx);
                }
            }
        }
        self.settle();
    }

    pub fn input(&mut self, input: &Input) {
        match input {
            Input::Key(key) if key.kind == KeyEventKind::Release => return,
            Input::Key(key) if is_key(key, "ctrl+c") => self.dashboard.quit(&mut self.cx, &mut self.quit),
            Input::Mouse(m) if m.kind == MouseEventKind::Down(MouseButton::Left) => {
                let at = Position::new(m.column, m.row);
                if let Some(i) = self.toast_areas.iter().position(|a| a.is_some_and(|a| a.contains(at))) {
                    self.toasts.remove(i);
                    self.toast_areas.remove(i);
                } else if let Some(key) = self.footer.iter().find(|(a, _)| a.contains(at)).and_then(|f| parse_key(f.1))
                {
                    if self.stack.is_empty() {
                        self.dashboard.filter_focused = false;
                    }
                    self.pass_on(&Input::Key(key));
                } else {
                    self.pass_on(input);
                }
            }
            _ => self.pass_on(input),
        }
        self.settle();
    }

    /// Whether the wheel is still turning from before a screen closed: a trackpad scrolls on for a
    /// moment, and a terminal may deliver late. What is underneath must not jump because of that.
    fn is_old_scroll(&mut self, input: &Input) -> bool {
        let Input::Mouse(mouse) = input else { return false };
        if !matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) {
            return false;
        }
        let now = Instant::now();
        self.old_scroll = self.old_scroll.filter(|(until, _)| now < *until);
        let Some((until, end)) = &mut self.old_scroll else { return false };
        *until = (now + SCROLL_GAP).min(*end);
        true
    }

    fn pass_on(&mut self, input: &Input) {
        if self.is_old_scroll(input) {
            return;
        }
        if let Input::Key(key) = input
            && is_key(key, "ctrl+g")
            && !self.toasts.is_empty()
        {
            self.toasts.pop();
            self.toast_areas.pop();
            return;
        }
        match self.stack.last_mut() {
            Some(screen) => screen.input(input, &mut self.cx),
            None => self.dashboard.input(input, &mut self.cx, &mut self.quit),
        }
    }

    /// Carry out what the screens asked for.
    fn settle(&mut self) {
        while !self.cx.commands.is_empty() {
            for command in std::mem::take(&mut self.cx.commands) {
                match command {
                    Command::Push(screen) => self.stack.push(screen),
                    Command::Dismiss(outcome) => {
                        self.stack.pop();
                        let now = Instant::now();
                        self.old_scroll = Some((now + SCROLL_GAP, now + SCROLL_MAX));
                        if let Some(outcome) = outcome {
                            if let Some(below) = self.stack.last_mut() {
                                below.outcome(&outcome, &mut self.cx);
                            }
                            self.dashboard.apply(outcome, &mut self.cx);
                        }
                    }
                    Command::Notify(toast) => self.toasts.push(toast),
                    Command::ToggleMeeting => self.dashboard.toggle_meeting(&mut self.cx),
                    Command::DiscardMeeting => self.dashboard.discard_meeting(&mut self.cx),
                    Command::FinalizeMeeting(meeting) => {
                        self.dashboard.start_job(MeetingJob::Finalize, &meeting, &mut self.cx);
                    }
                    Command::SummarizeMeeting(meeting) => {
                        self.dashboard.start_job(MeetingJob::Summarize, &meeting, &mut self.cx);
                    }
                    Command::Edit(path) => self.edit = Some(path),
                }
            }
        }
    }

    // ------------------------------------------------------------ time

    /// How long until `tick` has something to do; None: nothing until the next event.
    pub fn next_wake(&mut self) -> Option<Duration> {
        let now = Instant::now();
        let d = &self.dashboard;
        // The dashboard's meters are hidden behind a full screen.
        let hidden = self.stack.iter().any(|s| s.full());
        let moving = !hidden && (d.status.moving() || d.bar.status.moving());
        let wanted = self.stack.iter().filter_map(|s| s.wants_tick()).chain(moving.then_some(FRAME)).min();
        // Keep the pace: an event in between must not put the next frame off.
        self.next_tick = wanted.map(|w| self.next_tick.map_or(now + w, |t| t.min(now + w)));
        let toast = self.toasts.iter().map(|t| t.until).min();
        let next = [self.next_tick, toast, d.mic_refresh, d.permission_check].into_iter().flatten().min()?;
        Some(next.saturating_duration_since(now))
    }

    /// Do what is due.
    pub fn tick(&mut self) {
        let now = Instant::now();
        if self.next_tick.is_some_and(|t| t <= now) {
            self.next_tick = None;
            self.dashboard.status.tick(self.cx.engine.level());
            let level = self.dashboard.meeting.as_ref().map_or(0.0, |m| m.level());
            self.dashboard.bar.status.tick(level);
            for screen in &mut self.stack {
                if screen.wants_tick().is_some() {
                    screen.tick(&mut self.cx);
                }
            }
        }
        self.toasts.retain(|t| t.until > now);
        if self.dashboard.mic_refresh.is_some_and(|t| t <= now) {
            self.dashboard.refresh_mic(&self.cx);
        }
        if self.dashboard.permission_check.is_some_and(|t| t <= now) {
            self.dashboard.check_permissions(&mut self.cx);
        }
        self.settle();
    }

    // ------------------------------------------------------------ drawing

    pub fn draw(&mut self, c: &mut Canvas) {
        // When a modal is open, reserve one row above the footer for notifications so arriving or
        // expiring toasts never cover the modal's buttons, nor shift them. Only a message too long
        // for the row takes more, up to a fifth of the screen, and the modal is laid out above it.
        let has_modal = !self.stack.is_empty();
        let Rect { width, height, .. } = c.area();
        let strip_height =
            if has_modal && height >= 4 { toast_strip_height(&self.toasts, width, (height / 5).max(1)) } else { 0 };
        let [body, strip, footer] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(strip_height), Constraint::Length(1)])
                .areas(c.area());
        // What is behind a box is still there, but not the focus: no cursor from it.
        let first = self.stack.iter().rposition(|s| s.full());
        if first.is_none() {
            self.dashboard.draw(c, body, &self.cx);
        }
        for screen in &mut self.stack[first.unwrap_or(0)..] {
            c.cursor = None;
            screen.draw(c, body, &self.cx);
        }
        let mut bindings = match self.stack.last() {
            Some(screen) => screen.bindings(&self.cx),
            None => dashboard_bindings(),
        };
        if !has_modal && !self.toasts.is_empty() {
            bindings.push(binding("ctrl+g", "Dismiss"));
        }
        self.footer = draw_footer(c, footer, &bindings);
        self.toast_areas =
            if has_modal { draw_toast_strip(c, strip, &self.toasts) } else { draw_toasts(c, body, &self.toasts) };
    }
}

fn dashboard_bindings() -> Vec<Binding> {
    vec![
        binding("m", "Model"),
        binding("c", "Cleanup"),
        binding("d", "Mic"),
        Binding { key: "M", shown: "shift+m", what: "Meeting" },
        binding("h", "Meetings"),
        binding("s", "Settings"),
        binding("q", "Quit"),
    ]
}

/// A rounded box around `area`; returns the inside.
fn boxed(c: &mut Canvas, area: Rect, style: Style) -> Rect {
    let block = Block::bordered().border_type(BorderType::Rounded).border_style(style).padding(Padding::horizontal(1));
    let inside = block.inner(area);
    c.render(block, area);
    inside
}

impl Dashboard {
    fn watch_inputs(&mut self, cx: &Cx) {
        if self.device_watcher.is_none() {
            // Called on CoreAudio's thread, which must not wait for ours: just send.
            let mailbox = cx.mailbox.clone();
            self.device_watcher = Some(cx.system.watch_inputs(Box::new(move || mailbox.send(Message::DevicesChanged))));
        }
    }

    /// What needs the user's permissions and the hotkey; put off until setup is done.
    fn begin(&mut self, cx: &mut Cx) {
        if !self.engine_started {
            self.engine_started = true;
            if let Err(e) = cx.engine.start() {
                cx.notify(Severity::Error, format!("hotkey listener failed: {e}"), 15.0);
            }
        }
        self.check_permissions(cx);
        self.watch_inputs(cx);
    }

    // ------------------------------------------------------------ drawing

    fn draw(&mut self, c: &mut Canvas, area: Rect, cx: &Cx) {
        let warning = (!self.missing.is_empty()).then(|| {
            let summary = permissions::summary(&cx.system.host_app(), &self.missing);
            Text::styled(format!("⚠ {summary} · press p to fix"), Style::new().fg(Color::Yellow))
        });
        let warning_height = warning.as_ref().map_or(0, |w| wrapped_height(w, area.width.saturating_sub(2)));
        let meeting = self.bar.line(usize::from(area.width.saturating_sub(4)));
        // The roomy status box gives way in a small window, so that the history stays visible.
        let status_height = if area.height >= 28 { 5 } else { 3 };
        let [title, permission, panel, status, bar, heading, filter, table, costs] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(warning_height),
            Constraint::Length(7),
            Constraint::Length(status_height),
            Constraint::Length(if meeting.is_some() { 3 } else { 0 }),
            Constraint::Length(1),
            Constraint::Length(if self.filter_open { 1 } else { 0 }),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .areas(area);
        let indented = |r: Rect| Rect { x: r.x + 1, width: r.width.saturating_sub(2), ..r };

        c.line(indented(title), styled("whisperer · dictate anywhere", bold().fg(ACCENT)));
        if let Some(warning) = &warning {
            draw_wrapped(c, indented(permission), warning);
        }
        let inside = boxed(c, panel, dim());
        for (y, line) in (inside.y..inside.bottom()).zip(self.panel(&cx.settings())) {
            c.line(Rect { y, height: 1, ..inside }, line);
        }

        let inside = boxed(c, status, dim());
        let hint = format!("Press {} in any app to dictate", pretty_hotkey(&cx.settings().hotkey));
        let middle = Rect { y: inside.y + inside.height.saturating_sub(1) / 2, height: 1, ..inside };
        let line = self.status.line(&hint);
        // A line that moved with its own changing width would jitter.
        c.line(middle, if self.status.moving() { line } else { line.centered() });
        if let Some(line) = meeting {
            let inside = boxed(c, bar, dim());
            c.line(inside, line);
        }

        c.line(indented(heading), self.heading());
        if self.filter_open {
            self.filter_area = indented(filter);
            self.filter.draw(c, self.filter_area, self.filter_focused);
        }
        let inside = boxed(c, table, dim());
        self.fill_table(inside.width);
        self.table.draw(c, inside, !self.filter_focused);
        c.line(indented(costs), styled(self.costs(), dim()));
    }

    fn panel(&self, s: &Settings) -> [Line<'static>; 5] {
        let route = match s.cleanup_routing.as_str() {
            "auto" => String::new(),
            routing => format!(", {routing} provider"),
        };
        let thinking = match s.cleanup_reasoning.as_str() {
            "auto" => format!("auto: {}", effective_reasoning(&s.cleanup_model, "auto")),
            reasoning => reasoning.to_string(),
        };
        let cleanup =
            if s.cleanup { format!("on · {} (thinking {thinking}{route})", s.cleanup_model) } else { "off".into() };
        let n = s.keyterms.len();
        let terms = match n {
            0 => "none".into(),
            _ if !s.use_keyterms => format!("off ({} kept)", plural_of(n, "term")),
            _ => super::ui::ellipsis(&format!("{}: {}", plural_of(n, "term"), s.keyterms.join(", ")), 50),
        };
        let how = if s.mode == "hold" { "hold while speaking" } else { "press to start, again to stop" };
        [
            setting_row("Model", &s.model, "m change"),
            setting_row("Cleanup", &cleanup, "c toggle · shift+c model"),
            setting_row("Mic", &self.device_label, "d change"),
            setting_row("Terms", &terms, "k edit"),
            setting_row("Hotkey", &format!("{} ({how})", pretty_hotkey(&s.hotkey)), "s settings"),
        ]
    }

    fn heading(&self) -> Line<'static> {
        let (shown, total) = (self.shown.len(), self.entries.len());
        let count =
            if self.query().is_empty() { format!("{total} shown") } else { format!("{shown}/{total} matching") };
        let kept = match self.history.size() {
            0 => "not saved (history_size = 0)".into(),
            size => format!("keeping the last {size}"),
        };
        let keys = " · / filter · v show more · enter/y copy · r copy raw · x delete";
        Line::from(vec![styled(format!("History · {count} · {kept}"), bold()), styled(keys, dim())])
    }

    fn costs(&self) -> String {
        let time = self.last_time.map_or(String::new(), |t| format!(" in {t:.1}s"));
        let mut parts = vec![
            format!("last {}{time}", money(self.last_cost, 5)),
            format!("session {} ({})", money(Some(self.session_cost), 4), plural_of(self.session_count, "dictation")),
        ];
        if self.history.size() > 0 {
            let today = today();
            let costs = self.entries.iter().filter(|e| e.when().date() == today).filter_map(Entry::cost);
            // Not `sum()`: that is -0.0 when there are none, and prints as such.
            let cost = costs.fold(0.0, |a, b| a + b);
            parts.push(format!("today {}", money(Some(cost), 4)));
        }
        parts.join(" · ")
    }

    // ------------------------------------------------------------ history

    fn query(&self) -> String {
        self.filter.value.trim().to_lowercase()
    }

    /// Show the entries that match the filter, with the entry `select` (by its index) selected,
    /// else the newest.
    fn refilter(&mut self, select: Option<usize>) {
        let query = self.query();
        let matches = |e: &Entry| {
            query.is_empty() || e.text.to_lowercase().contains(&query) || e.raw.to_lowercase().contains(&query)
        };
        self.shown = self.entries.iter().enumerate().filter(|(_, e)| matches(e)).map(|(i, _)| i).collect();
        self.table_for = None;
        let row = select.and_then(|i| self.shown.iter().position(|s| *s == i));
        self.table.selected = row.unwrap_or(self.shown.len().saturating_sub(1));
    }

    /// Make the table's rows, if anything about them changed since the last time.
    fn fill_table(&mut self, width: u16) {
        let made_for = Some((width, today()));
        if self.table_for == made_for {
            return;
        }
        // Two columns for the marker, two between the cells, one for the scrollbar.
        let room = usize::from(width.saturating_sub(WHEN_W + COST_W + 7)).max(20);
        let selected = self.table.selected;
        let rows = self.shown.iter().map(|&i| row(&self.entries[i], room)).collect();
        self.table.set(rows);
        self.table.selected = selected;
        self.table_for = made_for;
    }

    fn selected(&self) -> Option<usize> {
        self.shown.get(self.table.selected).copied()
    }

    fn add_history(&mut self, d: &Dictation, cx: &mut Cx) {
        let now = Local::now().naive_local();
        let saved = self.history.add(d, now).unwrap_or_else(|e| {
            cx.notify(Severity::Warning, format!("could not save the dictation to the history: {e}"), 8.0);
            None
        });
        let selected = self.selected();
        self.entries.push(saved.unwrap_or_else(|| Entry::from_dictation(d, now)));
        let cap = if self.history.size() > 0 { self.history.size() } else { SESSION_HISTORY_CAP };
        let excess = self.entries.len().saturating_sub(cap);
        self.entries.drain(..excess);
        self.refilter(None);
        // To the new entry, unless the filter hides it.
        if self.shown.last().is_none_or(|&i| i + 1 != self.entries.len()) {
            self.refilter(selected.and_then(|i| i.checked_sub(excess)));
        }
    }

    fn delete_entry(&mut self, cx: &mut Cx) {
        let Some(i) = self.selected() else { return };
        if let Err(e) = self.history.delete(&self.entries[i]) {
            return cx.notify(Severity::Error, format!("could not delete it from the history: {e}"), 8.0);
        }
        self.entries.remove(i);
        // Stay at the same place in the list.
        let row = self.table.selected;
        self.refilter(None);
        self.table.selected = row.min(self.shown.len().saturating_sub(1));
        cx.notify(Severity::Info, "Deleted from history", 3.0);
    }

    /// Record a new cleanup of `old`: its cost always, its text if it worked.
    /// Returns the updated entry and whether it was saved into the history/list.
    fn recleaned(&mut self, old: &Entry, result: &Recleaned, cx: &mut Cx) -> (Entry, bool) {
        self.session_cost += result.cost.unwrap_or(0.0);
        let mut new = old.clone();
        new.cleanup_cost = engine::total_cost(old.cleanup_cost, result.cost);
        if result.error.is_none() {
            new.text = result.text.clone();
            new.cleanup_model = Some(result.model.clone());
            new.cleanup_s = Some((result.seconds * 1000.0).round() / 1000.0);
            new.cleanup_outcome = Some(if result.text == old.raw { "unchanged" } else { "changed" }.into());
            new.cleanup_provider = result.provider.clone().or(new.cleanup_provider);
        }
        let mut saved = true;
        if new != *old {
            if self.history.size() > 0 {
                match self.history.replace(old, &new) {
                    Ok(true) => {}
                    Ok(false) => saved = false,
                    Err(e) => {
                        saved = false;
                        cx.notify(Severity::Warning, format!("could not save it to the history: {e}"), 8.0);
                    }
                }
            }
            let selected = self.selected();
            if let Some(i) = self.entries.iter().rposition(|e| e == old) {
                self.entries[i] = new.clone();
                self.refilter(selected);
            } else {
                saved = false;
            }
        }
        (new, saved)
    }

    // ------------------------------------------------------------ microphone and permissions

    fn update_device_label(&mut self, cx: &Cx) {
        self.device_label = device_label(cx.settings().device.as_deref(), &cx.inputs);
    }

    fn refresh_mic(&mut self, cx: &Cx) {
        self.mic_refresh = None;
        cx.refresh_inputs();
    }

    fn retry_failed(&mut self, cx: &mut Cx) {
        if self.retrying {
            return;
        }
        self.retrying = true;
        self.retry_error = false;
        let engine = cx.engine.clone();
        if !cx.spawn("retry", move |mailbox| {
            struct Unfinished<'a>(Option<&'a Mailbox>);
            impl Drop for Unfinished<'_> {
                fn drop(&mut self) {
                    if let Some(mailbox) = self.0 {
                        mailbox.send(Message::Retried(false));
                    }
                }
            }
            let mut guard = Unfinished(Some(mailbox));
            let retrying = engine.retry_last_failed();
            guard.0 = None;
            mailbox.send(Message::Retried(retrying));
        }) {
            self.retrying = false;
        }
    }

    /// Show one warning line while something is missing, looking again every 2 s until all is
    /// granted; nothing otherwise.
    fn check_permissions(&mut self, cx: &mut Cx) {
        let before = std::mem::take(&mut self.missing);
        // Only what is still missing, so that this gets cheaper as grants arrive.
        let check = if before.is_empty() { &permissions::DICTATION[..] } else { &before };
        self.missing = check.iter().copied().filter(|p| !cx.system.granted(*p)).collect();
        self.permission_check = (!self.missing.is_empty()).then(|| Instant::now() + PERMISSION_POLL);
        let hotkey = Permission::InputMonitoring;
        if before.contains(&hotkey) && !self.missing.contains(&hotkey) {
            // A fresh event tap picks up the grant.
            if let Err(e) = cx.engine.restart_listener() {
                cx.notify(Severity::Error, format!("hotkey listener failed: {e}"), 15.0);
            }
        }
        if !before.is_empty() && self.missing.is_empty() {
            cx.notify(Severity::Info, "Permissions granted", 3.0);
        }
    }

    fn fix_permissions(&mut self, cx: &mut Cx) {
        let Some(&p) = self.missing.first() else { return };
        cx.system.request(p);
        let extra = if p == Permission::InputMonitoring { " You may need to restart it afterwards." } else { "" };
        let host = cx.system.host_app();
        cx.notify(Severity::Info, format!("Turn on {host} under {} in System Settings.{extra}", p.name()), 10.0);
    }

    // ------------------------------------------------------------ messages

    fn message(&mut self, message: &Message, cx: &mut Cx) {
        match message {
            Message::Engine(event) => self.engine_event(event, cx),
            Message::Meeting(event) => self.meeting_event(event, cx),
            Message::DevicesChanged => self.mic_refresh = Some(Instant::now() + MIC_REFRESH_DEBOUNCE),
            Message::Inputs(_, _) => self.update_device_label(cx),
            Message::MeetingDeleted { error, .. } => match error {
                None => {
                    cx.mailbox.send(Message::MeetingsChanged);
                    cx.notify(Severity::Info, "Deleted the meeting", 3.0);
                }
                Some(e) => cx.notify(Severity::Error, e, 6.0),
            },
            Message::Retried(retrying) => {
                self.retrying = false;
                let had_error = std::mem::take(&mut self.retry_error);
                if *retrying {
                    cx.notify(Severity::Info, "Retrying saved clip…", 3.0);
                } else if !had_error {
                    cx.notify(Severity::Info, "No failed recording to retry", 3.0);
                }
            }
            Message::Summarized { name, ok, said, .. } => {
                self.job_done(name, *ok, if *ok { "the summary is rewritten" } else { said }, cx);
            }
            Message::Finalized { name, ok, said, .. } => {
                self.job_done(name, *ok, if *ok { "finalized" } else { said }, cx);
            }
            Message::Recleaned(old, result) => {
                let (new, saved) = self.recleaned(old, result, cx);
                cx.mailbox.send(Message::EntryUpdated(Box::new(new), result.clone(), saved));
            }
            _ => {}
        }
    }

    fn engine_event(&mut self, event: &Event, cx: &mut Cx) {
        match event {
            Event::RecordingStarted => {
                self.last_phase = None;
                self.status.recording();
            }
            Event::RecordingStopped { accepted: true, .. } => {}
            Event::RecordingStopped { seconds, .. } => {
                cx.notify(Severity::Info, format!("Too short ({seconds:.1}s), ignored"), 3.0);
                self.show_idle();
            }
            // An earlier dictation may be worked on while the next is recorded; the meter stays.
            Event::PhaseChanged { .. } if cx.engine.recording() => {}
            Event::PhaseChanged { phase: Phase::Idle, .. } => self.show_idle(),
            Event::PhaseChanged { phase, model, queued } => {
                let now = Some((*phase, model.clone()));
                let restart = now != self.last_phase;
                self.last_phase = now;
                let queue = if *queued > 0 { format!(" ({queued} queued)") } else { String::new() };
                let model = model.as_deref().unwrap_or_default();
                self.status.working(format!("{} with {model}{queue}…", phase.as_str()), restart);
            }
            Event::Dictation(d) => {
                self.session_cost += d.cost().unwrap_or(0.0);
                self.session_count += 1;
                (self.last_cost, self.last_time) = (d.cost(), d.total_s);
                self.add_history(d, cx);
            }
            Event::Notice { message, level, retryable } => {
                if self.retrying
                    && *level == engine::Severity::Error
                    && message.starts_with("could not read saved clip ")
                {
                    self.retry_error = true;
                }
                let (severity, seconds) = match level {
                    engine::Severity::Info => (Severity::Info, 4.0),
                    engine::Severity::Warn => (Severity::Warning, 8.0),
                    engine::Severity::Error => (Severity::Error, 8.0),
                };
                let retry = if *retryable { " (press shift+r to retry)" } else { "" };
                cx.notify(severity, format!("{message}{retry}"), seconds);
            }
        }
    }

    fn show_idle(&mut self) {
        self.last_phase = None;
        self.status.idle();
    }

    // ------------------------------------------------------------ meetings

    fn meeting_state(&self) -> State {
        self.meeting.as_ref().map_or(State::Idle, |m| m.state())
    }

    /// True on the second press within CONFIRM_S; the first shows `message`.
    fn again(&mut self, what: Confirm, message: &str, cx: &mut Cx) -> bool {
        let now = Instant::now();
        let confirmed = self
            .confirm
            .take()
            .is_some_and(|(asked, at)| asked == what && now.duration_since(at).as_secs_f64() < CONFIRM_S);
        if !confirmed {
            self.confirm = Some((what, now));
            cx.notify(Severity::Warning, message, CONFIRM_S);
        }
        confirmed
    }

    /// Start a meeting, or stop the one being recorded.
    fn toggle_meeting(&mut self, cx: &mut Cx) {
        match self.meeting_state() {
            State::Finishing => cx.notify(Severity::Info, "The last meeting is still being written", 3.0),
            State::Idle => {
                let meeting = self.meeting.get_or_insert_with(|| {
                    let mailbox = cx.mailbox.clone();
                    cx.system.meeting(Box::new(move |event| mailbox.send(Message::Meeting(event))))
                });
                self.meeting_error.clear();
                self.bar.starting("starting the meeting recorder…");
                meeting.start(cx.settings().device.as_deref());
            }
            state @ (State::Starting | State::Recording) => {
                let (ask, doing) = if state == State::Starting {
                    ("Press shift+m again to cancel starting the meeting", "stopping the meeting recorder…")
                } else {
                    ("Press shift+m again to stop the meeting", WRITING)
                };
                if self.again(Confirm::StopMeeting, ask, cx) {
                    if let Some(meeting) = &self.meeting {
                        meeting.stop();
                    }
                    self.bar.working(doing, true);
                }
            }
        }
    }

    /// Throw away the meeting being recorded.
    fn discard_meeting(&mut self, cx: &mut Cx) {
        match self.meeting_state() {
            State::Idle => cx.notify(Severity::Info, "No meeting is being recorded; h lists the saved ones", 3.0),
            State::Finishing => {
                cx.notify(Severity::Info, "The meeting is being written; then you can delete it: h, x", 4.0);
            }
            State::Starting | State::Recording => {
                let ask = "Press shift+x again to discard the meeting, audio included";
                if self.again(Confirm::DiscardMeeting, ask, cx) {
                    if let Some(meeting) = &self.meeting {
                        meeting.discard();
                    }
                    self.bar.working("discarding the meeting…", true);
                }
            }
        }
    }

    fn meeting_event(&mut self, event: &SessionEvent, cx: &mut Cx) {
        match event {
            // Not if it was stopped meanwhile.
            SessionEvent::Started if self.meeting_state() == State::Recording => self.bar.recording(),
            SessionEvent::Started => {}
            SessionEvent::Status { excerpt, warning } => {
                (self.bar.excerpt, self.bar.warning) = (excerpt.clone(), warning.clone());
            }
            SessionEvent::Finishing => self.bar.working(WRITING, false),
            SessionEvent::Message { text, level } => self.meeting_message(text, *level, cx),
            SessionEvent::Cancelled => {
                cx.notify_titled("Meeting", Severity::Info, "Stopped before recording started", 4.0);
            }
            SessionEvent::Discarded => cx.notify_titled("Meeting", Severity::Info, "Discarded, nothing was kept", 4.0),
            SessionEvent::Finished { name, you_open, ok } => {
                let more = if *you_open { " To name the speakers: h, enter, s." } else { "" };
                let (severity, seconds, text) = if *ok {
                    let seconds = if *you_open { 15.0 } else { 6.0 };
                    (Severity::Info, seconds, format!("{name} is saved; h shows the meetings.{more}"))
                } else {
                    (Severity::Warning, 12.0, format!("{name} is saved with errors; h shows details.{more}"))
                };
                cx.notify_titled("Meeting", severity, text, seconds);
            }
            SessionEvent::Exited { code, finished, detail } => {
                self.bar.idle();
                if !finished {
                    self.meeting_failed(*code, detail, cx);
                }
            }
        }
        if !matches!(event, SessionEvent::Status { .. } | SessionEvent::Message { .. }) {
            cx.mailbox.send(Message::MeetingsChanged);
        }
    }

    /// Something the recorder says.
    fn meeting_message(&mut self, text: &str, level: MessageLevel, cx: &mut Cx) {
        let severity = match level {
            MessageLevel::Info => Severity::Info,
            MessageLevel::Warning => Severity::Warning,
            MessageLevel::Error => {
                self.meeting_error = text.to_owned();
                Severity::Error
            }
        };
        // Long enough to read it.
        let seconds = (text.chars().count() as f64 / 15.0).max(8.0);
        cx.notify_titled("Meeting", severity, text, seconds);
    }

    /// The recorder exited before the meeting was finished; `detail` is its last error, if any.
    fn meeting_failed(&self, code: Option<i32>, detail: &str, cx: &mut Cx) {
        let said = if detail.is_empty() {
            let code = code.map_or("a signal".into(), |c| c.to_string());
            format!("the recorder stopped (exit {code})")
        } else if detail == self.meeting_error {
            return; // already shown
        } else {
            detail.to_owned()
        };
        cx.notify_titled("Meeting", Severity::Error, said, 12.0);
    }

    /// Work on a saved meeting in the background, one job per meeting at a time.
    fn start_job(&self, job: MeetingJob, meeting: &Meeting, cx: &mut Cx) {
        if !cx.start_meeting_job(&meeting.id) {
            return cx.notify_titled("Meeting", Severity::Warning, "This meeting is already being processed", 4.0);
        }
        let (id, name) = (meeting.id.clone(), name_or(meeting, &meeting.id));
        cx.notify_titled("Meeting", Severity::Info, job.starting(&name), 4.0);
        let system = cx.system.clone();
        if !cx.spawn(job.thread(), move |mailbox| {
            let mut guard = UnfinishedJob { job, meeting: Some((id.clone(), name)), mailbox };
            let (ok, said) = job.run(&*system, &id);
            guard.finish(ok, said);
        }) {
            cx.finish_meeting_job(&meeting.id);
        }
    }

    fn job_done(&self, name: &str, ok: bool, said: &str, cx: &mut Cx) {
        cx.mailbox.send(Message::MeetingsChanged);
        let (severity, seconds) = if ok { (Severity::Info, 6.0) } else { (Severity::Error, 12.0) };
        cx.notify_titled("Meeting", severity, format!("{name}: {said}"), seconds);
    }

    fn quit(&mut self, cx: &mut Cx, quit: &mut bool) {
        let recording = matches!(self.meeting_state(), State::Starting | State::Recording);
        let ask = "A meeting is being recorded. Quit again to stop it; it is then finished in the background";
        *quit = !recording || self.again(Confirm::Quit, ask, cx);
    }

    // ------------------------------------------------------------ keys

    fn input(&mut self, input: &Input, cx: &mut Cx, quit: &mut bool) {
        if let Input::Mouse(m) = input {
            let at = Position::new(m.column, m.row);
            if self.filter_open && self.filter_area.contains(at) {
                self.filter_focused |= matches!(m.kind, MouseEventKind::Down(_));
                self.filter.input(input);
            } else if self.table.hit(at) {
                self.filter_focused &= !matches!(m.kind, MouseEventKind::Down(_));
                if self.table.input(input) == Reply::Activated {
                    self.copy(false, cx);
                }
            }
            return;
        }
        if let Input::Key(key) = input
            && is_key(key, "esc")
        {
            return self.escape(cx);
        }
        if self.filter_focused {
            return self.filter_input(input);
        }
        let Input::Key(key) = input else { return };
        match self.table.input(input) {
            Reply::Ignored => {}
            Reply::Activated => return self.copy(false, cx),
            Reply::Used | Reply::Changed => return,
        }
        // The first that matches: names are case-sensitive, so "m" and "M" don't clash.
        let is = |name: &str| is_key(key, name);
        if is("m") {
            let current = cx.settings().model;
            let picker = ModelPicker::new(cx, Pick::Transcription, Some(&current), None);
            cx.push(picker);
        } else if is("c") {
            let on = !cx.settings().cleanup;
            lock(&cx.settings).cleanup = on;
            self.save(cx, "cleanup", Some(Value::Bool(on)), format!("Cleanup {}", if on { "on" } else { "off" }));
        } else if is("C") {
            let current = cx.settings().cleanup_model;
            let picker = ModelPicker::new(cx, Pick::Cleanup, Some(&current), None);
            cx.push(picker);
        } else if is("d") {
            if cx.engine.recording() {
                cx.notify(Severity::Warning, "Stop recording before changing the microphone", 5.0);
            } else {
                let picker = MicPicker::new(cx);
                cx.push(picker);
            }
        } else if is("k") {
            let screen = KeytermsScreen::new(cx);
            cx.push(screen);
        } else if is("M") {
            self.toggle_meeting(cx);
        } else if is("X") {
            self.discard_meeting(cx);
        } else if is("h") {
            let screen = MeetingsScreen::new(cx);
            cx.push(screen);
        } else if is("s") {
            let screen = SettingsScreen::new(cx);
            cx.push(screen);
        } else if is("/") {
            (self.filter_open, self.filter_focused) = (true, true);
        } else if is("tab") || is("backtab") {
            self.filter_focused = self.filter_open;
        } else if is("y") {
            self.copy(false, cx);
        } else if is("r") {
            self.copy(true, cx);
        } else if is("R") {
            self.retry_failed(cx);
        } else if is("x") {
            self.delete_entry(cx);
        } else if is("v") {
            if let Some(i) = self.selected() {
                cx.push(FullText::new(self.entries[i].clone(), cx.is_recleaning(&self.entries[i])));
            }
        } else if is("p") {
            self.fix_permissions(cx);
        } else if is("q") {
            self.quit(cx, quit);
        }
    }

    /// Esc discards a recording or transcription in progress; when idle, it closes the filter.
    fn escape(&mut self, cx: &mut Cx) {
        if !self.filter_open || cx.engine.active() || self.status.moving() {
            cx.engine.cancel();
            return;
        }
        let selected = self.selected();
        self.filter.set("");
        (self.filter_open, self.filter_focused) = (false, false);
        self.refilter(selected);
    }

    fn filter_input(&mut self, input: &Input) {
        let before = self.query();
        match self.filter.input(input) {
            Reply::Activated => self.filter_focused = false,
            Reply::Ignored => {
                let Input::Key(key) = input else { return };
                if is_key(key, "tab") || is_key(key, "backtab") {
                    self.filter_focused = false;
                } else {
                    // Up and Down, to look through the matches while typing.
                    self.table.input(input);
                }
            }
            Reply::Used | Reply::Changed => {}
        }
        if self.query() != before {
            self.refilter(None);
        }
    }

    fn copy(&self, raw: bool, cx: &mut Cx) {
        let Some(e) = self.selected().map(|i| &self.entries[i]) else { return };
        let text = if raw { &e.raw } else { &e.text };
        cx.copy(text, if raw && e.cleaned() { "the raw transcript" } else { "the transcript" });
    }

    // ------------------------------------------------------------ changed settings

    /// Persist a setting that was already changed, and say so.
    fn save(&self, cx: &mut Cx, key: &str, value: Option<Value>, said: String) {
        let warning = cx.persist(key, value.as_ref());
        cx.notify(Severity::Info, said, 3.0);
        warn(cx, warning);
    }

    /// Apply what a screen was dismissed with.
    fn apply(&mut self, outcome: Outcome, cx: &mut Cx) {
        match outcome {
            Outcome::MeetingDeleted => {} // the list hears of it by message
            Outcome::Model(Pick::Transcription, Some(model)) => {
                if model != cx.settings().model {
                    lock(&cx.settings).model.clone_from(&model);
                    let said = format!("Transcription model: {model}");
                    self.save(cx, "model", Some(Value::Str(model)), said);
                }
            }
            Outcome::Model(Pick::Cleanup, Some(model)) => {
                let s = cx.settings();
                if model != s.cleanup_model {
                    lock(&cx.settings).cleanup_model.clone_from(&model);
                    let off = if s.cleanup { "" } else { " (cleanup is off — press c to enable)" };
                    let said = format!("Cleanup model: {model}{off}");
                    self.save(cx, "cleanup_model", Some(Value::Str(model)), said);
                }
            }
            // The meeting settings screen took it.
            Outcome::Model(..) => {}
            Outcome::Mic(device) => {
                let note =
                    if self.meeting_state() != State::Idle { " (current meeting keeps its microphone)" } else { "" };
                let said = format!("Microphone: {}{note}", device.as_deref().unwrap_or("system default"));
                let warning = self.set_device(device, cx);
                cx.notify(Severity::Info, said, 3.0);
                warn(cx, warning);
            }
            Outcome::Keyterms { file_changed, enabled } => {
                if enabled != cx.settings().use_keyterms {
                    lock(&cx.settings).use_keyterms = enabled;
                    let said = format!("Key terms {}", if enabled { "on" } else { "off" });
                    self.save(cx, "use_keyterms", Some(Value::Bool(enabled)), said);
                }
                if file_changed {
                    reload_keyterms(cx);
                }
            }
            Outcome::Guide { enabled, text } => self.apply_guide(enabled, text, cx),
            Outcome::MeetingSettings(changes) => {
                // The meeting process reads them from config.toml.
                let warnings: Vec<_> = changes.iter().map(|(key, v)| cx.persist(key, v.as_ref())).collect();
                cx.notify(Severity::Info, "Meeting settings saved", 3.0);
                for w in warnings {
                    warn(cx, w);
                }
            }
            Outcome::Settings(new) => self.apply_settings(*new, cx),
            Outcome::Speakers { meeting, summarize, transcript_updated } => {
                cx.mailbox.send(Message::MeetingsChanged);
                if summarize {
                    self.start_job(MeetingJob::Summarize, &meeting, cx);
                } else if transcript_updated {
                    cx.notify(Severity::Info, "Speaker names saved in the transcript", 4.0);
                }
                if !transcript_updated {
                    let edited = format!(
                        "Speaker names saved; transcript.md has been edited, so its labels stay; \
                         `whisperer meetings clean {}` writes it again",
                        meeting.id
                    );
                    cx.notify(Severity::Warning, edited, 10.0);
                }
            }
            Outcome::Onboarded(device) => {
                let warning = self.set_device(device, cx); // also creates config.toml
                let hotkey = pretty_hotkey(&cx.settings().hotkey);
                cx.notify(Severity::Info, format!("Ready. Press {hotkey} in any app to dictate."), 6.0);
                warn(cx, warning);
                self.begin(cx);
                self.refresh_mic(cx);
            }
        }
    }

    /// Use and persist a microphone (None: the system default); returns a warning if it wasn't saved.
    fn set_device(&mut self, device: Option<String>, cx: &mut Cx) -> Option<String> {
        let value = Value::Str(device.clone().unwrap_or_else(|| "default".into()));
        lock(&cx.settings).device = device;
        self.update_device_label(cx);
        cx.persist("device", Some(&value))
    }

    fn apply_guide(&self, enabled: bool, text: Option<String>, cx: &mut Cx) {
        let old = cx.settings();
        let (switched, edited) = (enabled != old.cleanup_guide, text != old.cleanup_guide_text);
        if !switched && !edited {
            return;
        }
        {
            let mut s = lock(&cx.settings);
            s.cleanup_guide = enabled;
            s.cleanup_guide_text.clone_from(&text);
        }
        let warnings = [
            switched.then(|| cx.persist("cleanup_guide", Some(&Value::Bool(enabled)))),
            edited.then(|| cx.persist("cleanup_guide_text", text.map(Value::Str).as_ref())),
        ];
        cx.notify(Severity::Info, "Cleanup guide saved", 3.0);
        for w in warnings {
            warn(cx, w.flatten());
        }
    }

    fn apply_settings(&mut self, mut new: Settings, cx: &mut Cx) {
        let old = cx.settings();
        *lock(&cx.settings) = new.clone();
        if (&new.hotkey, &new.mode) != (&old.hotkey, &old.mode)
            && let Err(e) = cx.engine.restart_listener()
        {
            (new.hotkey, new.mode) = (old.hotkey.clone(), old.mode.clone());
            *lock(&cx.settings) = new.clone();
            cx.notify(Severity::Error, format!("Hotkey not changed: {e}"), 10.0);
        }
        if new.history_size != old.history_size {
            if let Err(e) = self.history.resize(new.history_size) {
                cx.notify(Severity::Error, format!("could not change the saved history: {e}"), 10.0);
            }
            self.entries = self.history.load();
            self.refilter(None);
        }
        let changed: Vec<_> = SETTINGS.iter().filter(|s| (s.value)(&new) != (s.value)(&old)).collect();
        if changed.is_empty() {
            return;
        }
        let warnings: Vec<_> = changed.iter().map(|s| cx.persist(s.key, (s.value)(&new).as_ref())).collect();
        let saved = if self.meeting_state() != State::Idle && changed.iter().any(|s| s.affects_meetings) {
            "Settings saved (active meeting keeps its settings)"
        } else {
            "Settings saved"
        };
        cx.notify(Severity::Info, saved, 3.0);
        for w in warnings {
            warn(cx, w);
        }
    }
}

type SettingValue = fn(&Settings) -> Option<Value>;

/// A setting the settings screen can change.
struct SettingSpec {
    /// Its name in config.toml.
    key: &'static str,
    /// Meetings use it too, but one being recorded keeps what it started with.
    affects_meetings: bool,
    /// As config.toml keeps it.
    value: SettingValue,
}

impl SettingSpec {
    const fn dictation(key: &'static str, value: SettingValue) -> Self {
        SettingSpec { key, affects_meetings: false, value }
    }

    const fn shared(key: &'static str, value: SettingValue) -> Self {
        SettingSpec { key, affects_meetings: true, value }
    }
}

const SETTINGS: [SettingSpec; 12] = [
    SettingSpec::shared("language", |s| s.language.clone().map(Value::Str)),
    SettingSpec::dictation("hotkey", |s| Some(Value::Str(s.hotkey.clone()))),
    SettingSpec::dictation("mode", |s| Some(Value::Str(s.mode.clone()))),
    SettingSpec::shared("cleanup_reasoning", |s| Some(Value::Str(s.cleanup_reasoning.clone()))),
    SettingSpec::shared("cleanup_routing", |s| Some(Value::Str(s.cleanup_routing.clone()))),
    SettingSpec::shared("cleanup_instructions", |s| s.cleanup_instructions.clone().map(Value::Str)),
    SettingSpec::shared("data_policy", |s| Some(Value::Str(s.data_policy.clone()))),
    SettingSpec::dictation("insert", |s| Some(Value::Str(s.insert.clone()))),
    SettingSpec::dictation("trailing_space", |s| Some(Value::Bool(s.trailing_space))),
    SettingSpec::shared("sounds", |s| Some(Value::Bool(s.sounds))),
    SettingSpec::dictation("max_record_seconds", |s| Some(int(s.max_record_seconds))),
    SettingSpec::dictation("history_size", |s| Some(int(s.history_size))),
];

fn int(n: impl TryInto<i64>) -> Value {
    Value::Int(n.try_into().unwrap_or(i64::MAX))
}

fn warn(cx: &mut Cx, warning: Option<String>) {
    if let Some(w) = warning {
        cx.notify(Severity::Warning, w, 8.0);
    }
}

/// Read keyterms.txt and the config list again; used from the next dictation.
fn reload_keyterms(cx: &mut Cx) {
    // A broken config.toml must not keep the terms in keyterms.txt from being used.
    let listed = cx.config.list("keyterms").unwrap_or_else(|e| {
        cx.notify(Severity::Error, e.to_string(), 10.0);
        vec![]
    });
    match cx.config.load_keyterms(&[], None, &listed) {
        Ok(terms) => {
            let n = terms.len();
            lock(&cx.settings).keyterms = terms;
            cx.notify(Severity::Info, format!("{} in use", plural_of(n, "key term")), 3.0);
        }
        Err(e) => cx.notify(Severity::Error, format!("key terms not reloaded: {e}"), 10.0),
    }
}

/// One line of the history: when, the text (newlines folded, cut to `room` columns), and the cost.
fn row(e: &Entry, room: usize) -> Vec<Line<'static>> {
    let when = e.when();
    let stamp = when.format(if when.date() == today() { "%H:%M" } else { "%b %d" }).to_string();
    let mut tail = vec![];
    if e.cleaned() {
        tail.push(styled("  ✦", dim()));
    }
    if !e.inserted {
        tail.push(styled("  (not inserted)", Style::new().fg(Color::Red)));
    }
    let used: usize = tail.iter().map(Span::width).sum();
    let text = e.text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut spans = vec![Span::raw(super::ui::ellipsis(&text, room.saturating_sub(used).max(8)))];
    spans.extend(tail);
    vec![Line::from(stamp), Line::from(spans), Line::from(money(e.cost(), 5))]
}

#[cfg(test)]
impl App {
    pub(super) fn toasts(&self) -> &[Toast] {
        &self.toasts
    }

    pub(super) fn settings(&self) -> Settings {
        self.cx.settings()
    }
    /// As if a screen had been dismissed with this.
    pub(super) fn outcome(&mut self, outcome: Outcome) {
        self.cx.dismiss(outcome);
        self.settle();
    }
}
