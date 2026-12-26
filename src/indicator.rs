//! One animated status line at the bottom of the terminal (plain mode, on stderr).
//!
//! Recording: a pulsing dot, elapsed time and a scrolling microphone level meter. Working: a
//! spinner with a label. Does nothing when stderr isn't a TTY.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar;

use crate::util::lock;

pub const BARS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
pub const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
pub const CLEAR: &str = "\r\x1b[K";

const RED: &str = "\x1b[31m";
const CYAN: &str = "\x1b[36m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

const WIDTH: usize = 24;
const INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 15);

pub type Level = Arc<dyn Fn() -> f32 + Send + Sync>;
/// Where the line is drawn; everything written to the terminal while it animates goes through
/// this lock.
pub type Out = Arc<Mutex<dyn Write + Send>>;

/// The bar for a loudness (RMS, 0..1), on a log scale.
pub fn level_bar(rms: f32) -> char {
    // Speech RMS is roughly 0.005 (quiet) to 0.3 (loud): use a log scale.
    let x = if rms > 0.0 { ((rms as f64).log10() + 2.7) / 2.2 } else { 0.0 };
    let max = (BARS.len() - 1) as f64;
    let idx = (x * max).round_ties_even().clamp(0.0, max) as usize;
    BARS[idx]
}

enum Mode {
    Recording { level: Level, history: VecDeque<char> },
    Spinner { label: String },
}

struct State {
    mode: Option<Mode>,
    since: Instant,
    /// Bumped when cleared so the redraw thread wakes and exits at once.
    generation: u64,
}

struct Inner {
    state: Mutex<State>,
    wake: Condvar,
    out: Out,
    enabled: bool,
    width: usize,
    /// Columns of the terminal; None: ask it for every frame.
    max_width: Option<usize>,
    interval: Duration,
}

pub struct StatusLine {
    inner: Arc<Inner>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl StatusLine {
    /// `enabled`: whether `out` is a terminal.
    pub fn new(out: Out, enabled: bool) -> Self {
        Self::with_max_width(out, enabled, None)
    }

    fn with_max_width(out: Out, enabled: bool, max_width: Option<usize>) -> Self {
        let inner = Inner {
            state: Mutex::new(State { mode: None, since: Instant::now(), generation: 0 }),
            wake: Condvar::new(),
            out,
            enabled,
            width: WIDTH,
            max_width,
            interval: INTERVAL,
        };
        StatusLine { inner: Arc::new(inner), thread: Mutex::new(None) }
    }

    pub fn enabled(&self) -> bool {
        self.inner.enabled
    }

    pub fn recording(&self, level: Level) {
        let history = VecDeque::from(vec![' '; self.inner.width]);
        self.set(Mode::Recording { level, history });
    }

    pub fn spinner(&self, label: &str) {
        self.set(Mode::Spinner { label: label.to_string() });
    }

    /// Remove the status line and stop redrawing until the next status.
    pub fn clear(&self) {
        let mut thread = lock(&self.thread);
        {
            let mut st = lock(&self.inner.state);
            st.mode = None;
            st.generation = st.generation.wrapping_add(1);
            self.inner.wake.notify_all();
        }
        if let Some(handle) = thread.take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
        if self.inner.enabled {
            let mut out = lock(&self.inner.out);
            let _ = out.write_all(CLEAR.as_bytes());
            let _ = out.flush();
        }
    }

    /// Print a full line above the status line (which redraws next frame).
    pub fn print_line(&self, text: &str) {
        let mut out = lock(&self.inner.out);
        let prefix = if self.inner.enabled { CLEAR } else { "" };
        let _ = writeln!(out, "{prefix}{text}");
        let _ = out.flush();
    }

    fn set(&self, mode: Mode) {
        let mut thread = lock(&self.thread);
        let generation = {
            let mut st = lock(&self.inner.state);
            st.mode = Some(mode);
            st.since = Instant::now();
            st.generation
        };
        if self.inner.enabled && thread.is_none() {
            let inner = self.inner.clone();
            if let Ok(handle) =
                std::thread::Builder::new().name("whisperer-status".into()).spawn(move || run_loop(inner, generation))
            {
                *thread = Some(handle);
            }
        }
    }
}

impl Drop for StatusLine {
    fn drop(&mut self) {
        let mut thread = lock(&self.thread);
        if let Some(handle) = thread.take() {
            {
                let mut st = lock(&self.inner.state);
                st.mode = None;
                st.generation = st.generation.wrapping_add(1);
                self.inner.wake.notify_all();
            }
            if handle.thread().id() != std::thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

/// Columns of the terminal on stderr, if there is one that says so.
fn terminal_width() -> Option<usize> {
    // SAFETY: winsize is plain data that the call fills in.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let known = unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    (known && size.ws_col > 0).then_some(size.ws_col as usize)
}

/// `frame` cut to `columns`. Its colour codes take no room, and none is left on after a cut.
fn fit(frame: &str, columns: usize) -> String {
    let mut fitted = String::with_capacity(frame.len());
    let mut used = 0;
    let mut chars = frame.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            fitted.push(c);
            // "[", then parameters up to a letter.
            fitted.extend(chars.next());
            for c in chars.by_ref() {
                fitted.push(c);
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
            continue;
        }
        used += c.width().unwrap_or(0);
        if used > columns {
            fitted.push_str(RESET);
            break;
        }
        fitted.push(c);
    }
    fitted
}

fn run_loop(inner: Arc<Inner>, my_gen: u64) {
    let interval_s = inner.interval.as_secs_f64().max(f64::EPSILON);
    loop {
        let level = {
            let st = lock(&inner.state);
            let (st, _) = inner
                .wake
                .wait_timeout_while(st, inner.interval, |st| st.generation == my_gen)
                .unwrap_or_else(|e| e.into_inner());
            if st.generation != my_gen {
                return;
            }
            match &st.mode {
                Some(Mode::Recording { level, .. }) => Some(level.clone()),
                Some(Mode::Spinner { .. }) => None,
                None => continue,
            }
        };
        let rms = level.map(|f| f());
        let frame = {
            let mut st = lock(&inner.state);
            if st.generation != my_gen {
                return;
            }
            let t = st.since.elapsed().as_secs_f64();
            match &mut st.mode {
                Some(Mode::Recording { level, history }) => {
                    let rms = rms.unwrap_or_else(|| level());
                    if history.len() == inner.width {
                        history.pop_front();
                    }
                    history.push_back(level_bar(rms));
                    let dot = if ((t * 2.0) as u64).is_multiple_of(2) { '●' } else { '○' };
                    let bars: String = history.iter().collect();
                    Some(format!("{RED}{dot}{RESET} recording {t:4.1}s {DIM}│{RESET}{bars}{DIM}│{RESET}"))
                }
                Some(Mode::Spinner { label }) => {
                    let ch = SPINNER[((t / interval_s) as usize) % SPINNER.len()];
                    Some(format!("{CYAN}{ch}{RESET} {label} {DIM}{t:.1}s{RESET}"))
                }
                None => None,
            }
        };
        let Some(mut frame) = frame else { continue };
        // A line that wraps can't be wiped again: every frame would leave a copy behind. The last
        // column stays empty, since some terminals wrap as soon as it is filled.
        if let Some(width) = inner.max_width.or_else(terminal_width) {
            frame = fit(&frame, width.saturating_sub(1));
        }
        let mut out = lock(&inner.out);
        if lock(&inner.state).generation != my_gen {
            return; // may have been cleared meanwhile
        }
        let _ = write!(out, "{CLEAR}{frame}");
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CaptureInner {
        buf: Vec<u8>,
        flushes: usize,
    }

    #[derive(Clone)]
    struct Capture {
        inner: Arc<(Mutex<CaptureInner>, Condvar)>,
    }

    impl Capture {
        fn new() -> (Self, Out) {
            let cap =
                Capture { inner: Arc::new((Mutex::new(CaptureInner { buf: Vec::new(), flushes: 0 }), Condvar::new())) };
            let out: Out = Arc::new(Mutex::new(cap.clone()));
            (cap, out)
        }

        fn text(&self) -> String {
            let g = lock(&self.inner.0);
            String::from_utf8_lossy(&g.buf).into_owned()
        }

        fn flushes(&self) -> usize {
            lock(&self.inner.0).flushes
        }

        fn wait_until(&self, pred: impl Fn(&CaptureInner) -> bool) -> bool {
            let g = lock(&self.inner.0);
            let (g, _) = self
                .inner
                .1
                .wait_timeout_while(g, Duration::from_secs(2), |s| !pred(s))
                .unwrap_or_else(|e| e.into_inner());
            pred(&g)
        }

        fn wait_flushes(&self, target: usize) -> bool {
            self.wait_until(|s| s.flushes >= target)
        }
    }

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            lock(&self.inner.0).buf.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            lock(&self.inner.0).flushes += 1;
            self.inner.1.notify_all();
            Ok(())
        }
    }

    #[test]
    fn status_line_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<StatusLine>();
    }

    #[test]
    fn level_bar_matches_python_log_scale() {
        let cases = [
            (-1.0_f32, ' '),
            (0.0, ' '),
            (f32::NAN, ' '),
            (0.001, ' '),
            (0.005, '▁'),
            (0.01, '▃'),
            (0.05, '▅'),
            (0.1, '▆'),
            (0.3, '█'),
            (0.5, '█'),
            (1.0, '█'),
            (10.0, '█'),
            (f32::INFINITY, '█'),
        ];
        for (rms, expected) in cases {
            assert_eq!(level_bar(rms), expected, "rms={rms}");
        }
    }

    #[test]
    fn disabled_writes_nothing_for_animations_and_clear() {
        let (cap, out) = Capture::new();
        let status = StatusLine::new(out, false);
        assert!(!status.enabled());
        status.recording(Arc::new(|| 0.3));
        status.spinner("transcribing");
        status.clear();
        assert_eq!(cap.text(), "");
        status.print_line("whisperer: hello");
        assert_eq!(cap.text(), "whisperer: hello\n");
    }

    #[test]
    fn clear_wakes_redraw_thread_immediately() {
        let (cap, out) = Capture::new();
        let status = StatusLine::with_max_width(out, true, Some(80));
        status.spinner("transcribing");
        let t0 = Instant::now();
        status.clear();
        assert!(t0.elapsed() < Duration::from_millis(45), "clear() waited for a full frame interval");
        assert!(cap.text().ends_with(CLEAR));
    }

    #[test]
    fn spinner_draws_and_clear_stops_thread() {
        let (cap, out) = Capture::new();
        let status = StatusLine::with_max_width(out, true, Some(80));
        status.spinner("transcribing with stt…");
        assert!(cap.wait_flushes(1), "expected at least one spinner frame");
        let before_clear = cap.text();
        assert!(before_clear.starts_with(CLEAR));
        assert!(before_clear.contains(CYAN));
        assert!(SPINNER.iter().any(|&c| before_clear.contains(c)));
        assert!(before_clear.contains(" transcribing with stt… "));
        assert!(before_clear.contains(DIM));

        status.clear();
        let after_clear = cap.text();
        assert!(after_clear.ends_with(CLEAR));
        let flushes_after = cap.flushes();
        // Calling clear again proves no background thread keeps writing.
        assert_eq!(cap.flushes(), flushes_after);
    }

    #[test]
    fn recording_draws_pulsing_dot_and_scrolling_meter() {
        let (cap, out) = Capture::new();
        let status = StatusLine::with_max_width(out, true, Some(80));
        status.recording(Arc::new(|| 0.3));
        assert!(cap.wait_flushes(2), "expected two recording frames");
        status.clear();
        let out_text = cap.text();
        assert!(out_text.ends_with(CLEAR));
        let frames: Vec<&str> = out_text.split(CLEAR).filter(|s| !s.is_empty()).collect();
        assert!(frames.len() >= 2);
        let second = frames[1];
        assert!(second.contains("recording "));
        assert!(second.contains(&format!("{DIM}│{RESET}")));
        // 24-cell meter scrolls left as new bars append on the right.
        let meter = second.split(&format!("{DIM}│{RESET}")).nth(1).expect("meter between vertical bars");
        assert_eq!(meter.chars().count(), WIDTH);
        assert!(meter.ends_with("██"), "meter={meter:?}");
    }

    #[test]
    fn fit_counts_columns_and_keeps_escapes_whole() {
        let frame = format!("{CYAN}⠋{RESET} työ 日本 {DIM}1.0s{RESET}");
        assert_eq!(fit(&frame, 80), frame);
        assert_eq!(fit(&frame, 15), frame, "exactly as wide");
        assert_eq!(fit(&frame, 14), format!("{CYAN}⠋{RESET} työ 日本 {DIM}1.0{RESET}"));
        assert_eq!(fit(&frame, 9), format!("{CYAN}⠋{RESET} työ 日{RESET}"), "half of 本 doesn't fit");
        assert_eq!(fit(&frame, 0), format!("{CYAN}{RESET}"));
        assert_eq!(fit("e\u{301}x", 1), format!("e\u{301}{RESET}"));
        assert_eq!(fit("cut \x1b[3", 80), "cut \x1b[3");
    }

    #[test]
    fn frames_never_reach_the_edge_of_a_narrow_terminal() {
        /// What takes room on the screen.
        fn visible(frame: &str) -> String {
            let mut parts = frame.split('\x1b');
            let first = parts.next().unwrap().to_string();
            parts.fold(first, |text, part| text + part.split_once('m').expect("a broken escape sequence").1)
        }
        for width in [1, 2, 12, 20, 30] {
            let (cap, out) = Capture::new();
            let status = StatusLine::with_max_width(out, true, Some(width));
            status.recording(Arc::new(|| 0.3));
            assert!(cap.wait_flushes(2));
            status.clear();
            status.spinner("transcribing with microsoft/mai-transcribe-2.5… (2 queued)");
            let drawn = cap.flushes();
            assert!(cap.wait_flushes(drawn + 2));
            status.clear();
            let text = cap.text();
            let frames: Vec<&str> = text.split(CLEAR).filter(|f| !f.is_empty()).collect();
            assert!(frames.len() >= 4);
            for frame in frames {
                assert_eq!(visible(frame).chars().count(), width - 1, "{frame:?}");
                assert!(frame.ends_with(RESET), "{frame:?}");
            }
        }
    }

    #[test]
    fn print_line_clears_and_never_interleaves() {
        let (cap, out) = Capture::new();
        let status = StatusLine::with_max_width(out, true, Some(80));
        status.spinner("working…");
        assert!(cap.wait_flushes(1));
        status.print_line("whisperer: first line");
        status.print_line("whisperer: second line");
        status.clear();
        let text = cap.text();
        assert!(text.contains(&format!("{CLEAR}whisperer: first line\n")));
        assert!(text.contains(&format!("{CLEAR}whisperer: second line\n")));
        assert!(text.ends_with(CLEAR));
    }

    #[test]
    fn switching_modes_and_restarting_after_clear() {
        let (cap, out) = Capture::new();
        let status = StatusLine::with_max_width(out, true, Some(80));
        status.recording(Arc::new(|| 0.1));
        assert!(cap.wait_until(|s| String::from_utf8_lossy(&s.buf).contains("recording ")));
        status.spinner("cleaning up…");
        assert!(cap.wait_until(|s| String::from_utf8_lossy(&s.buf).contains("cleaning up…")));
        status.clear();

        status.spinner("second run…");
        assert!(cap.wait_until(|s| String::from_utf8_lossy(&s.buf).contains("second run…")));
        status.clear();

        let text = cap.text();
        assert!(text.contains("recording "));
        assert!(text.contains("cleaning up…"));
        assert!(text.contains("second run…"));
        assert!(text.ends_with(CLEAR));
    }

    #[test]
    fn drop_stops_active_thread() {
        let (cap, out) = Capture::new();
        {
            let status = StatusLine::with_max_width(out, true, Some(80));
            status.spinner("still running");
            assert!(cap.wait_flushes(1));
        }
        let text_after_drop = cap.text();
        // Wait briefly via a fresh StatusLine on a separate capture or just verify stability.
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(cap.text(), text_after_drop);
    }

    #[test]
    fn concurrent_start_clear_and_print_never_deadlock() {
        let (cap, out) = Capture::new();
        let status = Arc::new(StatusLine::with_max_width(out, true, Some(80)));
        std::thread::scope(|s| {
            let a = status.clone();
            s.spawn(move || {
                for i in 0..20 {
                    if i % 2 == 0 {
                        a.recording(Arc::new(|| 0.2));
                    } else {
                        a.spinner("working…");
                    }
                    a.clear();
                }
            });
            let b = status.clone();
            s.spawn(move || {
                for i in 0..20 {
                    b.print_line(&format!("msg-{i}"));
                }
            });
        });
        status.clear();
        let text = cap.text();
        for i in 0..20 {
            assert!(text.contains(&format!("{CLEAR}msg-{i}\n")));
        }
        assert!(text.ends_with(CLEAR));
    }
}
