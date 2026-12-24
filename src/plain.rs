//! Plain terminal front end: turns engine events into log lines plus one animated status line
//! (recording meter, transcribing/cleanup spinner).

use std::io::{self, IsTerminal};
use std::sync::{Arc, LazyLock, Mutex};

use crate::engine::{Dictation, Event, Phase};
use crate::indicator::{CLEAR, Level, Out, StatusLine};
use crate::util::lock;

/// Shared stderr handle so `log()` and `PlainUi::new()`'s status line never interleave.
static STDERR: LazyLock<Out> = LazyLock::new(|| Arc::new(Mutex::new(io::stderr())));

/// "whisperer: MSG" on stderr, wiping a half-drawn status line so the two don't mix.
pub fn log(msg: &str) {
    // CLEAR wipes a half-drawn status line so the two don't mix.
    let clear = if io::stderr().is_terminal() { CLEAR } else { "" };
    let mut out = lock(&STDERR);
    let _ = writeln!(out, "{clear}whisperer: {msg}");
    let _ = out.flush();
}

fn fmt_cost(cost: Option<f64>) -> String {
    match cost {
        None => "n/a".into(),
        Some(c) => format!("${c:.5}"),
    }
}

pub fn cost_line(d: &Dictation) -> String {
    let total = fmt_cost(d.cost());
    let line = if d.cleanup_model.is_none() {
        format!("cost {total}")
    } else {
        format!("cost {total} (transcription {} + cleanup {})", fmt_cost(d.stt_cost), fmt_cost(d.cleanup_cost))
    };
    let timing = d.timing_text();
    if timing.is_empty() { line } else { format!("{line}, took {timing}") }
}

pub struct PlainUi {
    status: StatusLine,
    level: Level,
    opts: PlainOptions,
    session_cost: Mutex<f64>,
}

pub struct PlainOptions {
    pub show_session_cost: bool,
    /// False when the caller prints the text itself.
    pub echo_text: bool,
}

impl PlainUi {
    /// On stderr.
    pub fn new(level: Level, opts: PlainOptions) -> Self {
        Self::with_out(STDERR.clone(), io::stderr().is_terminal(), level, opts)
    }

    pub fn with_out(out: Out, is_tty: bool, level: Level, opts: PlainOptions) -> Self {
        PlainUi { status: StatusLine::new(out, is_tty), level, opts, session_cost: Mutex::new(0.0) }
    }

    /// Called from the engine's threads.
    pub fn handle(&self, event: &Event) {
        match event {
            Event::RecordingStarted => {
                if self.status.enabled() {
                    self.status.recording(self.level.clone());
                } else {
                    self.log("recording…");
                }
            }
            Event::RecordingStopped { seconds, accepted } => {
                self.status.clear();
                if *accepted {
                    self.log(&format!("captured {seconds:.1}s"));
                } else {
                    self.log(&format!("too short ({seconds:.2}s), ignored"));
                }
            }
            Event::PhaseChanged { phase, model, queued } => {
                if *phase == Phase::Idle {
                    self.status.clear();
                } else {
                    let model = model.as_deref().unwrap_or("");
                    let label = if *queued > 0 {
                        format!("{} with {model}… ({queued} queued)", phase.as_str())
                    } else {
                        format!("{} with {model}…", phase.as_str())
                    };
                    if self.status.enabled() {
                        self.status.spinner(&label);
                    } else {
                        self.log(&label);
                    }
                }
            }
            Event::Dictation(d) => {
                if d.cleanup_model.as_deref().is_some_and(|m| !m.is_empty()) && d.text != d.raw {
                    self.log(&format!("raw: {}", d.raw));
                }
                if self.opts.echo_text {
                    if d.inserted {
                        self.log(&format!("→ {}", d.text));
                    } else {
                        self.log(&format!("NOT INSERTED: {}", d.text));
                    }
                }
                let session = {
                    let mut total = lock(&self.session_cost);
                    *total += d.cost().unwrap_or(0.0);
                    *total
                };
                let mut line = cost_line(d);
                if self.opts.show_session_cost {
                    line.push_str(&format!(", session ${session:.4}"));
                }
                self.log(&line);
            }
            Event::Notice { message, .. } => {
                self.log(message);
            }
        }
    }

    pub fn close(&self) {
        self.status.clear();
    }

    fn log(&self, msg: &str) {
        self.status.print_line(&format!("whisperer: {msg}"));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Condvar;
    use std::time::Duration;

    use crate::engine::Severity;

    use super::*;

    #[derive(Clone)]
    struct Capture {
        inner: Arc<(Mutex<Vec<u8>>, Condvar)>,
    }

    impl Capture {
        fn new() -> (Self, Out) {
            let cap = Capture { inner: Arc::new((Mutex::new(Vec::new()), Condvar::new())) };
            let out: Out = Arc::new(Mutex::new(cap.clone()));
            (cap, out)
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&lock(&self.inner.0)).into_owned()
        }

        fn wait_contains(&self, needle: &str) -> bool {
            let g = lock(&self.inner.0);
            let (g, _) = self
                .inner
                .1
                .wait_timeout_while(g, Duration::from_secs(2), |b| !String::from_utf8_lossy(b).contains(needle))
                .unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&g).contains(needle)
        }
    }

    impl io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            lock(&self.inner.0).extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.1.notify_all();
            Ok(())
        }
    }

    fn sample_dictation() -> Dictation {
        Dictation {
            raw: "um hi".into(),
            text: "Hi.".into(),
            seconds: 1.0,
            model: "stt".into(),
            cleanup_model: Some("chat".into()),
            stt_cost: Some(0.001),
            cleanup_cost: Some(0.0002),
            inserted: true,
            ..Dictation::default()
        }
    }

    fn run_plain(events: &[Event], opts: PlainOptions) -> String {
        let (cap, out) = Capture::new();
        let ui = PlainUi::with_out(out, false, Arc::new(|| 0.0), opts);
        for e in events {
            ui.handle(e);
        }
        ui.close();
        cap.text()
    }

    fn default_opts() -> PlainOptions {
        PlainOptions { show_session_cost: true, echo_text: true }
    }

    #[test]
    fn plain_ui_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PlainUi>();
    }

    #[test]
    fn dictation_with_cleanup() {
        let err = run_plain(&[Event::Dictation(Box::new(sample_dictation()))], default_opts());
        assert_eq!(
            err,
            "whisperer: raw: um hi\n\
             whisperer: → Hi.\n\
             whisperer: cost $0.00120 (transcription $0.00100 + cleanup $0.00020), session $0.0012\n"
        );
    }

    #[test]
    fn dictation_with_unchanged_cleanup_omits_raw() {
        let mut d = sample_dictation();
        d.text = d.raw.clone();
        let err = run_plain(&[Event::Dictation(Box::new(d))], default_opts());
        assert!(!err.contains("raw:"));
        assert!(err.contains("whisperer: → um hi\n"));
        assert!(err.contains("cost $0.00120 (transcription $0.00100 + cleanup $0.00020), session $0.0012"));
    }

    #[test]
    fn dictation_without_cleanup_has_simple_cost() {
        let mut d = sample_dictation();
        d.text = "um hi".into();
        d.cleanup_model = None;
        d.cleanup_cost = None;
        let err = run_plain(&[Event::Dictation(Box::new(d))], default_opts());
        assert!(!err.contains("raw:"));
        assert!(err.contains("whisperer: cost $0.00100, session $0.0010\n"));
    }

    #[test]
    fn unknown_cost_and_session_total() {
        let mut first = sample_dictation();
        first.stt_cost = None;
        first.cleanup_cost = None;
        let err = run_plain(
            &[Event::Dictation(Box::new(first)), Event::Dictation(Box::new(sample_dictation()))],
            default_opts(),
        );
        assert!(err.contains("cost n/a (transcription n/a + cleanup n/a), session $0.0000"));
        assert!(err.contains("session $0.0012"));
    }

    #[test]
    fn phases_recording_and_notices_without_tty() {
        let err = run_plain(
            &[
                Event::RecordingStarted,
                Event::RecordingStopped { seconds: 1.24, accepted: true },
                Event::RecordingStopped { seconds: 0.1, accepted: false },
                Event::PhaseChanged { phase: Phase::Transcribing, model: Some("stt".into()), queued: 0 },
                Event::PhaseChanged { phase: Phase::Cleaning, model: Some("chat".into()), queued: 2 },
                Event::PhaseChanged { phase: Phase::Idle, model: None, queued: 0 },
                Event::Notice {
                    message: "cleanup timed out; using raw transcript".into(),
                    level: Severity::Warn,
                    retryable: true,
                },
            ],
            default_opts(),
        );
        assert_eq!(
            err,
            "whisperer: recording…\n\
             whisperer: captured 1.2s\n\
             whisperer: too short (0.10s), ignored\n\
             whisperer: transcribing with stt…\n\
             whisperer: cleaning up with chat… (2 queued)\n\
             whisperer: cleanup timed out; using raw transcript\n"
        );
        assert!(!err.contains("shift+r"));
    }

    #[test]
    fn text_that_was_not_pasted_says_so() {
        let mut d = sample_dictation();
        d.inserted = false;
        let err = run_plain(&[Event::Dictation(Box::new(d))], default_opts());
        assert!(err.contains("whisperer: NOT INSERTED: Hi.\n"));
    }

    #[test]
    fn options_disable_echo_and_session_cost() {
        let err = run_plain(
            &[Event::Dictation(Box::new(sample_dictation()))],
            PlainOptions { show_session_cost: false, echo_text: false },
        );
        assert_eq!(
            err,
            "whisperer: raw: um hi\n\
             whisperer: cost $0.00120 (transcription $0.00100 + cleanup $0.00020)\n"
        );
    }

    #[test]
    fn cost_line_includes_timing() {
        let mut d = sample_dictation();
        d.total_s = Some(1.42);
        d.queue_s = Some(0.04); // below 0.05s threshold, omitted
        d.stt_s = Some(0.91);
        d.cleanup_s = Some(0.38);
        d.insert_s = Some(0.13);
        assert_eq!(
            cost_line(&d),
            "cost $0.00120 (transcription $0.00100 + cleanup $0.00020), took 1.42 s (transcribe 0.91 · cleanup 0.38 · paste 0.13)"
        );

        let err = run_plain(&[Event::Dictation(Box::new(d.clone()))], default_opts());
        assert!(err.contains("took 1.42 s (transcribe 0.91 · cleanup 0.38 · paste 0.13), session $0.0012"));

        d.queue_s = Some(0.05);
        d.total_s = Some(1.47);
        assert_eq!(
            cost_line(&d),
            "cost $0.00120 (transcription $0.00100 + cleanup $0.00020), took 1.47 s (queue 0.05 · transcribe 0.91 · cleanup 0.38 · paste 0.13)"
        );

        // Partial cost with cleanup on, and total_s without per-stage timings.
        let partial = Dictation {
            cleanup_model: Some("chat".into()),
            stt_cost: Some(0.001),
            cleanup_cost: None,
            total_s: Some(1.5),
            ..Dictation::default()
        };
        assert_eq!(cost_line(&partial), "cost $0.00100 (transcription $0.00100 + cleanup n/a), took 1.50 s");
    }

    #[test]
    fn tty_mode_animates_status_and_clears_on_stop() {
        let (cap, out) = Capture::new();
        let ui = PlainUi::with_out(out, true, Arc::new(|| 0.2), default_opts());
        ui.handle(&Event::RecordingStarted);
        assert!(cap.wait_contains("recording "));
        ui.handle(&Event::RecordingStopped { seconds: 1.5, accepted: true });
        ui.handle(&Event::PhaseChanged { phase: Phase::Transcribing, model: Some("stt".into()), queued: 1 });
        assert!(cap.wait_contains("transcribing with stt… (1 queued)"));
        ui.handle(&Event::PhaseChanged { phase: Phase::Idle, model: None, queued: 0 });
        ui.close();

        let text = cap.text();
        assert!(!text.contains("whisperer: recording…"));
        assert!(!text.contains("whisperer: transcribing"));
        assert!(text.contains(&format!("{CLEAR}whisperer: captured 1.5s\n")));
        assert!(text.ends_with(CLEAR));
    }

    #[test]
    fn concurrent_events_from_multiple_threads_do_not_interleave() {
        let (cap, out) = Capture::new();
        let ui = Arc::new(PlainUi::with_out(out, true, Arc::new(|| 0.1), default_opts()));
        ui.handle(&Event::PhaseChanged { phase: Phase::Transcribing, model: Some("stt".into()), queued: 0 });
        assert!(cap.wait_contains("transcribing with stt…"));

        std::thread::scope(|s| {
            for i in 0..4 {
                let ui = ui.clone();
                s.spawn(move || {
                    for j in 0..5 {
                        ui.handle(&Event::Notice {
                            message: format!("thread-{i}-msg-{j}"),
                            level: Severity::Info,
                            retryable: false,
                        });
                    }
                    let mut d = sample_dictation();
                    d.cleanup_model = None;
                    d.cleanup_cost = None;
                    d.stt_cost = Some(0.001);
                    d.text = format!("text-{i}");
                    ui.handle(&Event::Dictation(Box::new(d)));
                });
            }
        });
        ui.close();

        let text = cap.text();
        for i in 0..4 {
            for j in 0..5 {
                let expected = format!("{CLEAR}whisperer: thread-{i}-msg-{j}\n");
                assert!(text.contains(&expected), "missing intact line {expected:?}");
            }
            assert!(text.contains(&format!("{CLEAR}whisperer: → text-{i}\n")));
        }
        assert!(text.contains("session $0.0040"));
        assert!(text.ends_with(CLEAR));
    }
}
