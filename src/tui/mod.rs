//! Full-screen dashboard.
//!
//! One thread (the main one) owns every screen. The engine, the meeting recorder, CoreAudio and
//! background jobs run on their own threads and send a [`Message`], which `runner` hands to the
//! [`app::App`] together with keys and mouse events. Screens don't touch the terminal, the network
//! or macOS themselves: they draw on a `Canvas`, and act through [`Cx`].

pub mod app;
mod fulltext;
mod guide;
mod keyterms;
mod meeting_settings;
mod meetings;
mod onboarding;
mod pickers;
mod runner;
mod settings;
mod speakers;
pub mod system;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
pub mod ui;
mod views;
pub mod widgets;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use chrono::NaiveDateTime;
use ratatui::layout::Rect;

use crate::catalog::{self, ModelInfo, Source};
use crate::config::{Config, Value, env_name};
use crate::credentials::KeyCheck;
use crate::devices::InputDevice;
use crate::engine::{Engine, Event, Settings, SharedSettings, World};
use crate::history::Entry;
use crate::meeting::session::SessionEvent;
use crate::meeting::store::Meeting;
use crate::util::lock;
use system::System;
use ui::{Binding, Canvas, Input, Severity, Toast};

pub use runner::run_dashboard;

/// Meters and spinners are redrawn this often while something moves.
const FRAME: Duration = Duration::from_nanos(1_000_000_000 / 15);

/// A full-screen view or a box over the dashboard. The topmost one gets the input.
trait Screen {
    /// Draw into `area` (everything above the footer), over what is there already.
    fn draw(&mut self, c: &mut Canvas, area: Rect, cx: &Cx);
    /// A key, a paste or the mouse. ctrl+c never gets here.
    fn input(&mut self, input: &Input, cx: &mut Cx);
    /// The keys for the footer; clicking one sends it as a key.
    fn bindings(&self, cx: &Cx) -> Vec<Binding>;
    /// Every screen gets every message, also when it isn't on top.
    fn message(&mut self, _message: &Message, _cx: &mut Cx) {}
    /// A screen opened from this one was dismissed with a result.
    fn outcome(&mut self, _outcome: &Outcome, _cx: &mut Cx) {}
    /// When `tick` wants to be called next, if at all. Asked after every event.
    fn wants_tick(&self) -> Option<Duration> {
        None
    }
    fn tick(&mut self, _cx: &mut Cx) {}
    /// Covers everything, instead of a box over what is behind it.
    fn full(&self) -> bool {
        false
    }
}

/// What other threads tell the dashboard.
enum Message {
    Engine(Event),
    Meeting(SessionEvent),
    DevicesChanged,
    /// Fresh microphone list from a background CoreAudio query, with a monotonic sequence number.
    Inputs(u64, Vec<InputDevice>),
    /// Something about the stored meetings changed.
    MeetingsChanged,
    /// Deleting a meeting finished on a background thread.
    MeetingDeleted {
        id: String,
        error: Option<String>,
    },
    /// Retrying the last failed clip finished on a background thread.
    Retried(bool),
    /// A meeting's summary was written again (or not).
    Summarized {
        id: String,
        name: String,
        ok: bool,
        said: String,
    },
    /// A meeting was finalized (or not).
    Finalized {
        id: String,
        name: String,
        ok: bool,
        said: String,
    },
    Models(catalog::Kind, Vec<ModelInfo>, Source),
    Recleaned(Box<Entry>, Recleaned),
    /// The history now has this entry instead: `Recleaned`, after it was applied, and whether it
    /// was saved to the history/list.
    EntryUpdated(Box<Entry>, Recleaned, bool),
    KeyChecked(KeyCheck, Result<(), String>),
    /// The mic test with this number has started, or not.
    MicStarted(u64, Option<String>),
    MicStopped {
        test: u64,
        peak: Option<u32>,
        error: Option<String>,
    },
    Update(UpdateState),
    Notify(Toast),
    /// The external editor opened with `Cx::edit` was closed.
    Edited,
}

/// The transcript after cleaning it up again. With an error, `text` is the raw transcript.
#[derive(Clone, Debug, Default, PartialEq)]
struct Recleaned {
    text: String,
    error: Option<String>,
    model: String,
    cost: Option<f64>,
    provider: Option<String>,
    seconds: f64,
}

/// What the "check for updates" button says. Lives in `Cx` so that it outlasts the settings screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct UpdateState {
    /// Empty: nothing checked yet.
    text: String,
    /// The button can't be pressed: busy, or installed already.
    locked: bool,
}

/// Which model a `ModelPicker` was opened for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Transcription,
    Cleanup,
    MeetingTranscription,
    MeetingCleanup,
    MeetingSummary,
}

/// What a screen was dismissed with. The screen below sees it first, then the dashboard applies it.
enum Outcome {
    /// None: no model of its own, but the one it follows.
    Model(Pick, Option<String>),
    /// None: the system default.
    Mic(Option<String>),
    Settings(Box<Settings>),
    Keyterms {
        file_changed: bool,
        enabled: bool,
    },
    Guide {
        enabled: bool,
        /// None: the built-in guide.
        text: Option<String>,
    },
    /// Config keys and their new values.
    MeetingSettings(Vec<(&'static str, Option<Value>)>),
    /// The speakers of a meeting were named; whether to write its summary again, and whether
    /// `transcript.md` was updated (false if the user had edited it by hand).
    Speakers {
        meeting: Box<Meeting>,
        summarize: bool,
        transcript_updated: bool,
    },
    MeetingDeleted,
    /// Setup is done, with this microphone (None: the system default).
    Onboarded(Option<String>),
}

enum Command {
    Push(Box<dyn Screen>),
    Dismiss(Option<Outcome>),
    Notify(Toast),
    /// Start or stop a meeting, like shift+m on the dashboard.
    ToggleMeeting,
    /// Throw away the meeting being recorded, like shift+x on the dashboard.
    DiscardMeeting,
    /// Retry failed chunks and rewrite transcript and summary for a meeting.
    FinalizeMeeting(Box<Meeting>),
    /// Rewrite the summary of a meeting from its existing transcript.
    SummarizeMeeting(Box<Meeting>),
    Edit(PathBuf),
}

/// Sends messages to the dashboard from any thread, waking it up.
#[derive(Clone)]
struct Mailbox {
    tx: mpsc::Sender<Message>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Mailbox {
    fn send(&self, message: Message) {
        if self.tx.send(message).is_ok() {
            (self.wake)();
        }
    }
}

/// What a screen can use, and do. Changes to the stack of screens happen after the current call.
struct Cx {
    config: Config,
    system: Arc<dyn System>,
    world: Arc<dyn World>,
    engine: Arc<Engine>,
    settings: SharedSettings,
    inputs: Vec<InputDevice>,
    inputs_seq: AtomicU64,
    inputs_applied: u64,
    recleaning: BTreeSet<(NaiveDateTime, String)>,
    meeting_jobs: BTreeSet<String>,
    update: UpdateState,
    mailbox: Mailbox,
    commands: Vec<Command>,
}

impl Cx {
    /// Open a screen on top of this one.
    fn push(&mut self, screen: impl Screen + 'static) {
        self.commands.push(Command::Push(Box::new(screen)));
    }
    /// Close the topmost screen without a result.
    fn close(&mut self) {
        self.commands.push(Command::Dismiss(None));
    }
    /// Close the topmost screen with a result.
    fn dismiss(&mut self, outcome: Outcome) {
        self.commands.push(Command::Dismiss(Some(outcome)));
    }
    fn toggle_meeting(&mut self) {
        self.commands.push(Command::ToggleMeeting);
    }
    fn discard_meeting(&mut self) {
        self.commands.push(Command::DiscardMeeting);
    }
    fn finalize_meeting(&mut self, meeting: Meeting) {
        self.commands.push(Command::FinalizeMeeting(Box::new(meeting)));
    }
    fn summarize_meeting(&mut self, meeting: Meeting) {
        self.commands.push(Command::SummarizeMeeting(Box::new(meeting)));
    }
    /// Hand the terminal to the user's editor; `Message::Edited` follows when it is closed.
    fn edit(&mut self, path: PathBuf) {
        self.commands.push(Command::Edit(path));
    }

    fn notify(&mut self, severity: Severity, text: impl Into<String>, seconds: f64) {
        self.commands.push(Command::Notify(Toast::new(severity, text, seconds)));
    }
    fn notify_titled(&mut self, title: &str, severity: Severity, text: impl Into<String>, seconds: f64) {
        let toast = Toast { title: Some(title.into()), ..Toast::new(severity, text, seconds) };
        self.commands.push(Command::Notify(toast));
    }

    /// A copy of the settings in use.
    fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    /// Put `text` on the clipboard; `what` it is, for the notification.
    fn copy(&mut self, text: &str, what: &str) {
        match self.world.copy(text) {
            Ok(()) => self.notify(Severity::Info, format!("Copied {what}. Paste with ⌘V."), 3.0),
            Err(e) => self.notify(Severity::Error, format!("Could not copy: {e}"), 5.0),
        }
    }

    /// Save to config.toml. Returns a warning if that failed or an environment variable will
    /// override it.
    fn persist(&self, key: &str, value: Option<&Value>) -> Option<String> {
        if let Err(e) = self.config.set_value(key, value) {
            return Some(format!("in use, but not saved: {e}"));
        }
        let name = env_name(key);
        let set = self.config.env.get(&name).is_some_and(|v| !v.is_empty());
        set.then(|| format!("saved, but {name} is set and overrides config.toml on the next launch"))
    }

    /// Refresh the cached microphone list on a background thread; older completions are ignored.
    fn refresh_inputs(&self) {
        let seq = self.inputs_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let system = self.system.clone();
        self.spawn("inputs", move |mailbox| {
            mailbox.send(Message::Inputs(seq, system.list_inputs()));
        });
    }

    fn is_recleaning(&self, entry: &Entry) -> bool {
        self.recleaning.contains(&(entry.when(), entry.raw.clone()))
    }

    fn start_reclean(&mut self, entry: &Entry) -> bool {
        self.recleaning.insert((entry.when(), entry.raw.clone()))
    }

    fn finish_reclean(&mut self, entry: &Entry) {
        self.recleaning.remove(&(entry.when(), entry.raw.clone()));
    }

    fn is_meeting_busy(&self, id: &str) -> bool {
        self.meeting_jobs.contains(id)
    }

    fn start_meeting_job(&mut self, id: &str) -> bool {
        self.meeting_jobs.insert(id.to_owned())
    }

    fn finish_meeting_job(&mut self, id: &str) {
        self.meeting_jobs.remove(id);
    }

    /// Run something slow on its own thread. Quitting doesn't wait for it, and it sends its
    /// results even if the screen that started it is gone by then. Returns false if the thread
    /// could not be started.
    fn spawn(&self, name: &str, work: impl FnOnce(&Mailbox) + Send + 'static) -> bool {
        let mailbox = self.mailbox.clone();
        let started = std::thread::Builder::new().name(format!("whisperer-{name}")).spawn(move || work(&mailbox));
        if let Err(e) = started {
            self.mailbox.send(Message::Notify(Toast::new(
                Severity::Error,
                format!("could not start a thread: {e}"),
                8.0,
            )));
            return false;
        }
        true
    }
}
