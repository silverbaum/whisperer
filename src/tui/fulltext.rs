//! Full text of one history entry ("show more" for the one-line table rows).

use ratatui::layout::Rect;
use ratatui::text::{Line, Text};

use super::ui::{Binding, Canvas, Input, Severity, Widget, binding, bold, dim, is_key, modal, percent, styled};
use super::views::money;
use super::widgets::ScrollText;
use super::{Cx, Message, Recleaned, Screen};
use crate::engine::timing_text;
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
    pub fn new(entry: Entry) -> Self {
        FullText { entry, body: ScrollText::default(), recleaned: false, busy: false, problem: None }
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
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        let (entry, world, request) = (self.entry.clone(), cx.world.clone(), cx.settings().cleanup_request());
        cx.spawn("reclean", move |mailbox| {
            let started = std::time::Instant::now();
            let result = world.cleanup(&entry.raw, &request);
            let recleaned = Recleaned {
                text: result.text,
                error: result.problem,
                model: request.model,
                cost: usage_cost(&result.usage),
                provider: result.provider,
                seconds: started.elapsed().as_secs_f64(),
            };
            mailbox.send(Message::Recleaned(Box::new(entry), recleaned));
        });
    }

    fn copy(&self, cx: &mut Cx) {
        cx.copy(&self.entry.text, "the transcript");
    }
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
        let Message::EntryUpdated(entry, result) = message else { return };
        // Of another entry, opened before this one: no.
        let same = (entry.when(), &entry.raw) == (self.entry.when(), &self.entry.raw);
        if !same || !std::mem::take(&mut self.busy) {
            return;
        }
        self.entry = (**entry).clone();
        self.problem.clone_from(&result.error);
        match &result.error {
            Some(e) => cx.notify(Severity::Warning, format!("Re-clean failed ({e})"), 6.0),
            None => {
                self.recleaned = true;
                cx.notify(Severity::Info, "Re-cleaned and saved to history — press y or enter to copy", 4.0);
            }
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![binding("esc", "Close"), binding("y", "Copy"), binding("r", "Copy raw"), binding("c", "Re-clean")]
    }
}
