//! Full text of one history entry ("show more" for the one-line table rows).

use ratatui::layout::Rect;
use ratatui::text::{Line, Text};

use super::ui::{Binding, Canvas, Input, Severity, Widget, binding, bold, dim, is_key, modal, percent, styled};
use super::views::money;
use super::widgets::ScrollText;
use super::{Cx, Mailbox, Message, Recleaned, Screen};
use crate::cleanup::CleanupRequest;
use crate::engine::{World, timing_text};
use crate::history::Entry;
use crate::openrouter::usage_cost;

pub struct FullText {
    entry: Entry,
    body: ScrollText,
    /// Cleaned up again since this was opened.
    recleaned: bool,
    busy: bool,
    /// Why the last re-clean didn't work.
    problem: Option<String>,
}

fn meta_line(e: &Entry) -> String {
    let cleanup = e.cleanup_model.as_deref().filter(|_| e.cleaned()).map_or(String::new(), |m| format!(" + {m}"));
    let when = e.when().format("%Y-%m-%d %H:%M");
    format!("{when} · {:.1}s · {}{cleanup} · {}", e.seconds, e.model, money(e.cost(), 5))
}

fn timing_line(e: &Entry) -> String {
    let named = |what: &str, by: &Option<String>| by.as_deref().filter(|b| !b.is_empty()).map(|b| format!("{what}{b}"));
    let timing = timing_text(e.total_s, e.queue_s, e.stt_s, e.cleanup_s, e.insert_s);
    let parts = [
        (!timing.is_empty()).then_some(timing),
        named("transcribed by ", &e.stt_provider),
        named("cleaned by ", &e.cleanup_provider),
        named("cleanup ", &e.cleanup_outcome),
    ];
    parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

impl FullText {
    pub fn new(entry: Entry, busy: bool) -> Self {
        FullText { entry, body: ScrollText::default(), recleaned: false, busy, problem: None }
    }

    fn text(&self) -> Text<'static> {
        let e = &self.entry;
        let mut lines = vec![styled(meta_line(e), dim()).into()];
        let timing = timing_line(e);
        if !timing.is_empty() {
            lines.push(styled(timing, dim()).into());
        }
        if self.busy {
            lines.push(styled("Re-cleaning raw transcript…", dim()).into());
        } else if let Some(problem) = &self.problem {
            lines.push(styled(format!("Re-clean fallback: {problem}"), dim()).into());
        }
        let mut part = |heading: Option<&'static str>, text: &str, style| {
            lines.push(Line::default());
            lines.extend(heading.map(|h| Line::from(styled(h, bold()))));
            lines.extend(text.split('\n').map(|l| Line::from(styled(l.to_string(), style))));
        };
        let both = e.cleaned() || self.recleaned;
        part(both.then_some(if self.recleaned { "Re-cleaned" } else { "Cleaned" }), &e.text, Default::default());
        if both {
            part(Some("Raw"), &e.raw, dim());
        }
        Text::from(lines)
    }

    /// Clean up the raw transcript again with the current settings. The dashboard records the cost
    /// and the new text, even if this is closed meanwhile.
    fn reclean(&mut self, cx: &mut Cx) {
        if self.busy || !cx.start_reclean(&self.entry) {
            return;
        }
        self.busy = true;
        let (entry, world, request) = (self.entry.clone(), cx.world.clone(), cx.settings().cleanup_request());
        if !cx.spawn("reclean", move |mailbox| run_reclean(entry, &*world, &request, mailbox)) {
            cx.finish_reclean(&self.entry);
            self.busy = false;
            self.problem = Some("could not start a thread".into());
        }
    }

    fn copy(&self, cx: &mut Cx) {
        cx.copy(&self.entry.text, "the transcript");
    }
}

/// Reports a re-clean that stopped unexpectedly (a panic), so `busy` isn't stuck on.
struct Unfinished<'a> {
    entry: Option<Entry>,
    model: String,
    mailbox: &'a Mailbox,
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            let recleaned = Recleaned {
                text: entry.raw.clone(),
                error: Some("re-clean stopped unexpectedly".into()),
                model: std::mem::take(&mut self.model),
                ..Recleaned::default()
            };
            self.mailbox.send(Message::Recleaned(Box::new(entry), recleaned));
        }
    }
}

fn run_reclean(entry: Entry, world: &dyn World, request: &CleanupRequest, mailbox: &Mailbox) {
    let mut guard = Unfinished { entry: Some(entry.clone()), model: request.model.clone(), mailbox };
    let started = std::time::Instant::now();
    let result = world.cleanup(&entry.raw, request);
    let recleaned = Recleaned {
        text: result.text,
        error: result.problem,
        model: request.model.clone(),
        cost: usage_cost(&result.usage),
        provider: result.provider,
        seconds: started.elapsed().as_secs_f64(),
    };
    guard.entry = None;
    mailbox.send(Message::Recleaned(Box::new(entry), recleaned));
}

impl Screen for FullText {
    fn draw(&mut self, c: &mut Canvas, area: Rect, _cx: &Cx) {
        self.body.set(self.text());
        let width = percent(area.width, 90).min(110);
        let height = self.body.height(width.saturating_sub(4)).saturating_add(2).min(percent(area.height, 85));
        let inside = modal(c, area, width, height, Line::default());
        self.body.draw(c, inside, true);
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        let Input::Key(key) = input else {
            self.body.input(input);
            return;
        };
        let is = |name: &str| is_key(key, name);
        if is("esc") || is("v") || is("q") {
            cx.close();
        } else if is("enter") {
            self.copy(cx);
            cx.close();
        } else if is("y") {
            self.copy(cx);
        } else if is("r") {
            let both = self.entry.cleaned() || self.recleaned;
            cx.copy(&self.entry.raw, if both { "the raw transcript" } else { "the transcript" });
        } else if is("c") {
            self.reclean(cx);
        } else {
            self.body.input(input);
        }
    }

    fn message(&mut self, message: &Message, cx: &mut Cx) {
        let Message::EntryUpdated(entry, result, saved) = message else { return };
        // Of another entry, opened before this one: no.
        let same = (entry.when(), &entry.raw) == (self.entry.when(), &self.entry.raw);
        if !same {
            return;
        }
        self.busy = false;
        self.entry = (**entry).clone();
        self.problem.clone_from(&result.error);
        match &result.error {
            Some(e) => cx.notify(Severity::Warning, format!("Re-clean failed ({e})"), 6.0),
            None => {
                self.recleaned = true;
                let msg = if *saved {
                    "Re-cleaned and saved to history — press y or enter to copy"
                } else {
                    "Re-cleaned — press y or enter to copy"
                };
                cx.notify(Severity::Info, msg, 4.0);
            }
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![binding("esc", "Close"), binding("y", "Copy"), binding("r", "Copy raw"), binding("c", "Re-clean")]
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};

    use super::super::testing::Setup;
    use crate::cleanup::CleanupResult;
    use crate::engine::tests::{FakeWorld, usage};
    use crate::engine::{Dictation, Event};

    fn raw_dictation(text: &str) -> Event {
        Event::Dictation(Box::new(Dictation {
            raw: text.into(),
            text: text.into(),
            seconds: 1.0,
            model: "stt/model".into(),
            stt_cost: Some(0.001),
            inserted: true,
            ..Dictation::default()
        }))
    }

    #[test]
    fn closing_and_reopening_while_reclean_is_in_flight_still_updates() {
        use std::sync::atomic::AtomicUsize;

        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let world = FakeWorld {
            cleanup: Box::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
                CleanupResult {
                    text: "Freshly cleaned.".into(),
                    usage: usage(0.0003),
                    provider: Some("DeepInfra".into()),
                    ..CleanupResult::default()
                }
            }),
            ..FakeWorld::default()
        };
        let mut r = Setup { world, ..Setup::default() }.start(|_, _| {});
        r.engine(raw_dictation("um raw text"));
        r.press(&["v", "c"]);
        entered_rx.recv().unwrap();
        // Close and reopen the same entry while re-clean is still running: it stays busy and
        // pressing c again must not start an overlapping second request.
        r.press(&["esc", "v"]);
        r.sees("Re-cleaning raw transcript…");
        r.press(&["c"]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        release_tx.send(()).unwrap();
        r.wait_for("Freshly cleaned.");
        r.sees("Re-cleaned");
        r.sees("Re-cleaned and saved to history");
        r.sees("um raw text");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_panic_during_reclean_clears_busy_and_allows_retry() {
        let should_panic = Arc::new(AtomicBool::new(true));
        let flag = should_panic.clone();
        let world = FakeWorld {
            cleanup: Box::new(move |_| {
                if flag.swap(false, Ordering::SeqCst) {
                    panic!("cleanup boom");
                }
                CleanupResult { text: "Recovered.".into(), usage: usage(0.0002), ..CleanupResult::default() }
            }),
            ..FakeWorld::default()
        };
        let mut r = Setup { world, ..Setup::default() }.start(|_, _| {});
        r.engine(raw_dictation("um raw text"));
        r.press(&["v", "c"]);
        r.wait_for("Re-clean fallback: re-clean stopped unexpectedly");
        r.sees_not("Re-cleaning raw transcript…");

        // Busy was cleared, so pressing c again works.
        r.press(&["c"]);
        r.wait_for("Recovered.");
    }
}
