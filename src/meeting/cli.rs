//! `whisperer meetings`: record (`start`), browse, re-run and delete meetings.

use std::io::{self, BufRead, BufReader, IsTerminal, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeDelta, Timelike};
use regex::Regex;
use serde_json::{Value, json};

use super::capture::{self, Capture, End, Health, LiveCapture, OnBuffer, UNRESPONSIVE};
use super::chunker::{Chunker, ChunkerOptions};
use super::cleanup::{self, CleanRequest};
use super::pipeline::{Pipeline, SharedMeeting, Status};
use super::query::{self, Attention, FixAction};
use super::session::MessageLevel::{self, Error, Info, Warning};
use super::speakers::{self, words};
use super::store::{self, ChunkStatus, Meeting};
use super::summary::{self, SummaryRequest};
use super::{Chunks, Pair, Side, labels, voices};
use crate::config::{Config, ConfigError, Paths};
use crate::credentials::Credentials;
use crate::devices::{self, InputDevice};
use crate::openrouter::{Api, DiarizeRequest, Remote, usage_cost};
use crate::permissions::{self, Permission};
use crate::sounds::{self, Sound};
use crate::util::{guarded, in_guarded, lock, py_repr, write_atomic};
use crate::world::instance_lock;

const STATUS_EVERY: Duration = Duration::from_secs(2);
const CHECKPOINT_EVERY: Duration = Duration::from_secs(20); // how often the chunk being recorded is saved
const MIN_CHUNK_S: f64 = 180.0; // longer chunks: fewer speaker labels to merge, better diarization
const STALL_AFTER_S: f64 = 10.0; // no audio buffer for this long: say so on the status line
const SALVAGE_TIMEOUT: Duration = Duration::from_secs(5); // for saving the open chunk when told to quit

const KEYTERMS_REFUSED: &str =
    "doesn't accept key terms; transcribing without them (they still guide the cleanup and the summary)";

/// The arguments of `whisperer meetings`.
#[derive(clap::Args, Debug)]
#[command(
    about = "record, list, read, re-run or delete meetings",
    long_about = "Without an action, list recorded meetings.",
    subcommand_value_name = "ACTION",
    subcommand_help_heading = "actions",
    disable_help_subcommand = true
)]
pub struct MeetingsArgs {
    #[command(subcommand)]
    action: Option<Action>,
}

const N_HELP: &str = "meeting number from the list (or its id)";
const SINCE_HELP: &str = "only meetings started since WHEN: 7d, 24h, 30m or YYYY-MM-DD";

#[derive(clap::Subcommand, Debug, PartialEq)]
enum Action {
    #[command(about = "record microphone + system audio, then write transcript and summary (Ctrl-C stops)")]
    Start {
        #[arg(long, help = "a title for this meeting")]
        title: Option<String>,
        #[arg(short, long, help = "microphone for this meeting (default: the one set for whisperer)")]
        device: Option<String>,
        #[arg(long, help = "for front ends: print JSON events, stop on \"stop\" or end of file on stdin")]
        events: bool,
    },
    #[command(about = "list meetings: number, date, length, cost, title (default)")]
    List {
        #[arg(long, value_name = "WHEN", help = SINCE_HELP)]
        since: Option<String>,
    },
    #[command(about = "print transcript turns for a meeting, optionally from a point in the call")]
    Show {
        #[arg(value_name = "n", help = "meeting number from the list, its id, or `latest`")]
        n: Option<String>,
        #[arg(long, value_name = "TIME", help = "start offset into the call: M:SS or H:MM:SS")]
        from: Option<String>,
        #[arg(long, value_name = "TIME", help = "end offset into the call: M:SS or H:MM:SS")]
        to: Option<String>,
        #[arg(long, value_name = "NAME", help = "only turns by this speaker (case-insensitive)")]
        speaker: Option<String>,
    },
    #[command(about = "search across meetings' transcripts and summaries")]
    Search {
        #[arg(required = true, value_name = "query", help = "words to search for (all must match)")]
        query: Vec<String>,
        #[arg(long, value_name = "WHEN", help = SINCE_HELP)]
        since: Option<String>,
        #[arg(
            long,
            value_name = "N",
            default_value_t = 10,
            allow_negative_numbers = true,
            help = "most matches to show (default 10)",
            hide_default_value = true
        )]
        limit: i64,
    },
    #[command(about = "print the summary: N is the meeting number from the list")]
    Summary {
        #[arg(value_name = "n", help = N_HELP)]
        n: Option<String>,
    },
    #[command(about = "print the transcript: N is the meeting number from the list")]
    Transcript {
        #[arg(value_name = "n", help = N_HELP)]
        n: Option<String>,
    },
    #[command(about = "redo the LLM cleanup of the transcript: N is the meeting number from the list")]
    Clean {
        #[arg(value_name = "n", help = N_HELP)]
        n: Option<String>,
    },
    #[command(about = "redo the summary from the existing transcript: N is the meeting number from the list")]
    Summarize {
        #[arg(value_name = "n", help = N_HELP)]
        n: Option<String>,
    },
    #[command(
        about = "retry failed chunks, then redo transcript, cleanup and summary: N is the meeting number from the list"
    )]
    Finalize {
        #[arg(value_name = "n", help = N_HELP)]
        n: Option<String>,
    },
    #[command(about = "delete the meeting folder, audio included: N is the meeting number from the list")]
    Delete {
        #[arg(value_name = "n", help = N_HELP)]
        n: Option<String>,
        #[arg(short, long, help = "delete without asking")]
        yes: bool,
    },
    #[command(about = "say which speaker is you, or `none`; without SPEAKER, show the choices")]
    You {
        #[arg(value_name = "n", help = N_HELP)]
        n: Option<String>,
        #[arg(value_name = "SPEAKER", help = "e.g. 2 or \"Speaker 2\" (several: 1 3), or none")]
        speaker: Vec<String>,
    },
    #[command(about = "explain what each action does: `meetings help finalize`")]
    Help {
        #[arg(value_name = "ACTION", help = "the action to explain (default: all)")]
        action: Option<String>,
    },
}

/// Runs the action and returns the exit code.
pub fn run(config: &Config, args: MeetingsArgs) -> i32 {
    let action = args.action.unwrap_or(Action::List { since: None });
    let events = matches!(action, Action::Start { events: true, .. });
    if events {
        hide_caught_panics();
    }
    let control = Arc::new(Control::default());
    let tty = io::stdout().is_terminal();
    let console = Arc::new(Console::new(Box::new(write_stdout), tty, events, control.clone()));
    let mut runner = Runner::live(config, control, console);
    if matches!(action, Action::Start { .. }) {
        watch(&config.paths, &runner.control, &runner.console, events);
    }
    runner.meetings(action)
}

/// Whoever catches a panic with `guarded` reports it in an event; on stderr it would look like a crash
/// to the front end. Others are printed as before.
fn hide_caught_panics() {
    let print = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if !in_guarded() {
            print(panic);
        }
    }));
}

// ---------------------------------------------------------------- stopping

/// What signals and the lifeline on stdin ask of a recording. They only change this; the loop and
/// the finishing steps react to it.
#[derive(Default)]
struct Control {
    asked: Mutex<Asked>,
    woken: Condvar,
    /// Set together with `Asked::stop`, for the capture: the loop may notice only much later.
    end: End,
    /// The terminal or front end is gone: nothing more is written.
    gone: AtomicBool,
    /// The meeting's folder, while there is one.
    meeting: Mutex<Option<Meeting>>,
    /// Saves what is only in memory, while something is.
    salvage: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
struct Asked {
    stop: bool,
    /// Stop, and delete what was recorded.
    discard: bool,
    terminated: bool,
    /// Waiting for the user to type an answer.
    prompting: bool,
    skip_prompt: bool,
}

/// What a signal calls for, besides what `Control` already noted.
#[derive(Debug, PartialEq)]
enum Act {
    Nothing,
    SayFinishing,
    Detach,
    Quit,
}

impl Control {
    fn signal(&self, signal: i32) -> Act {
        let mut asked = lock(&self.asked);
        let act = match signal {
            // At a prompt everything is already saved: only the question is given up, after SIGTERM
            // with those that would follow.
            libc::SIGINT if asked.prompting => {
                asked.skip_prompt = true;
                Act::Nothing
            }
            libc::SIGTERM if asked.prompting => {
                asked.skip_prompt = true;
                asked.terminated = true;
                self.end(&mut asked);
                Act::Nothing
            }
            libc::SIGINT if asked.stop => Act::Quit,
            libc::SIGINT => {
                self.end(&mut asked);
                Act::SayFinishing
            }
            // Logout, shutdown, `kill`: finish; asked twice, quit now.
            libc::SIGTERM if asked.terminated => Act::Quit,
            libc::SIGTERM => {
                asked.terminated = true;
                self.end(&mut asked);
                Act::Nothing
            }
            libc::SIGHUP => {
                drop(asked);
                return self.hang_up();
            }
            _ => Act::Nothing,
        };
        drop(asked);
        self.woken.notify_all();
        act
    }

    fn stop(&self) {
        self.end(&mut lock(&self.asked));
        self.woken.notify_all();
    }

    fn end(&self, asked: &mut Asked) {
        self.end.now();
        asked.stop = true;
    }

    /// Stop and keep nothing; too late once the recording was told to stop.
    fn discard(&self) {
        let mut asked = lock(&self.asked);
        asked.discard |= !asked.stop;
        self.end(&mut asked);
        drop(asked);
        self.woken.notify_all();
    }

    fn discarded(&self) -> bool {
        lock(&self.asked).discard
    }

    /// The terminal or front end is gone: finish without it.
    fn hang_up(&self) -> Act {
        self.gone.store(true, Ordering::SeqCst);
        lock(&self.asked).skip_prompt = true;
        self.stop();
        Act::Detach
    }

    fn gone(&self) -> bool {
        self.gone.load(Ordering::SeqCst)
    }

    fn terminated(&self) -> bool {
        lock(&self.asked).terminated
    }

    fn stopped(&self) -> bool {
        lock(&self.asked).stop
    }

    /// Sleep for `timeout`, or less if the recording is told to stop.
    fn wait(&self, timeout: Duration) {
        let asked = lock(&self.asked);
        let _ = self.woken.wait_timeout_while(asked, timeout, |a| !a.stop);
    }

    fn prompting(&self, on: bool) {
        let mut asked = lock(&self.asked);
        asked.prompting = on;
        // A signal that came just before the question counts too.
        asked.skip_prompt = asked.terminated || self.gone();
    }

    fn skip_prompt(&self) -> bool {
        lock(&self.asked).skip_prompt
    }

    /// Before quitting at once: save the open chunk and say where the meeting is.
    fn abandon(&self, paths: &Paths) -> String {
        let mut all_saved = true;
        if let Some(salvage) = lock(&self.salvage).take() {
            // On a thread of its own: a disk that hangs must not keep the user from quitting.
            let (done, saved) = mpsc::channel();
            std::thread::spawn(move || {
                salvage();
                let _ = done.send(());
            });
            all_saved = saved.recv_timeout(SALVAGE_TIMEOUT).is_ok();
        }
        match lock(&self.meeting).as_ref() {
            None => "stopped".into(),
            Some(m) if all_saved && store::load_meta(&m.path).is_ok_and(|m| m.chunks.is_empty()) => {
                let _ = store::delete(m);
                "stopped; nothing was recorded".into()
            }
            Some(m) => {
                let n = number(paths, &m.id).map_or("N".into(), |n| n.to_string());
                format!("stopped; audio kept in {}, run `whisperer meetings finalize {n}`", m.path.display())
            }
        }
    }
}

/// The write end of the pipe on which the signal handler reports.
static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signal: libc::c_int) {
    let byte = signal as u8;
    // SAFETY: write is async-signal-safe; errno is kept for whatever was interrupted.
    unsafe {
        let errno = *libc::__error();
        libc::write(SIGNAL_PIPE.load(Ordering::SeqCst), (&raw const byte).cast(), 1);
        *libc::__error() = errno;
    }
}

/// The write end never blocks: a signal handler that waits for a full pipe would hang the program.
fn signal_pipe() -> io::Result<(PipeReader, PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    // SAFETY: the descriptor is open.
    if unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok((reader, writer))
}

/// Have `handle` called, on a thread of its own, for every SIGINT, SIGTERM and SIGHUP.
fn catch_signals(handle: impl Fn(i32) + Send + 'static) -> io::Result<()> {
    let (mut reader, writer) = signal_pipe()?;
    std::thread::Builder::new().name("whisperer-meeting-signals".into()).spawn(move || {
        let mut byte = [0];
        while reader.read_exact(&mut byte).is_ok() {
            handle(i32::from(byte[0]));
        }
    })?;
    SIGNAL_PIPE.store(writer.into_raw_fd(), Ordering::SeqCst);
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only does async-signal-safe things.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// Point stdin, stdout and stderr at /dev/null: writing to a closed terminal fails.
fn detach_std() {
    if let Ok(null) = std::fs::OpenOptions::new().read(true).write(true).open("/dev/null") {
        for fd in 0..3 {
            // SAFETY: both are open descriptors.
            unsafe { libc::dup2(null.as_raw_fd(), fd) };
        }
    }
}

/// A line "stop" on the lifeline ends the recording, "discard" also deletes it; its end means the
/// front end is gone.
fn follow_lifeline(input: impl Read, control: &Control) -> Act {
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    loop {
        // Retries by itself when interrupted. At the end the last line may lack its newline.
        let more = matches!(input.read_until(b'\n', &mut line), Ok(n) if n > 0);
        match line.trim_ascii() {
            b"stop" => control.stop(),
            b"discard" => control.discard(),
            _ => {}
        }
        line.clear();
        if !more {
            return control.hang_up();
        }
    }
}

/// Listen for signals, and with `events` for the front end on stdin.
fn watch(paths: &Paths, control: &Arc<Control>, console: &Arc<Console>, events: bool) {
    let (paths, theirs, say) = (paths.clone(), control.clone(), console.clone());
    let caught = catch_signals(move |signal| match theirs.signal(signal) {
        Act::Nothing => {}
        Act::SayFinishing => say.say("finishing… (Ctrl-C again to quit now)"),
        Act::Detach => detach_std(),
        Act::Quit => {
            say.report(Error, &theirs.abandon(&paths)); // unfinished
            std::process::exit(130);
        }
    });
    if let Err(e) = caught {
        console.report(Warning, &format!("warning: could not handle signals: {e}"));
    }
    if events {
        let control = control.clone();
        let spawned = std::thread::Builder::new().name("whisperer-meeting-stdin".into()).spawn(move || {
            if follow_lifeline(io::stdin(), &control) == Act::Detach {
                detach_std();
            }
        });
        if let Err(e) = spawned {
            console.report(Warning, &format!("warning: could not watch stdin: {e}"));
        }
    }
}

// ---------------------------------------------------------------- output

type Writer = Box<dyn FnMut(&str) + Send>;

/// Everything that is shown: text, or with `events` one JSON object per line.
struct Console {
    /// The writer, and whether a status line is on screen without its newline.
    out: Mutex<(Writer, bool)>,
    tty: bool,
    events: bool,
    control: Arc<Control>,
}

/// The terminal (or front end) may be gone; the meeting matters more.
fn write_stdout(text: &str) {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes()).and_then(|()| stdout.flush());
}

impl Console {
    fn new(write: Writer, tty: bool, events: bool, control: Arc<Control>) -> Self {
        Console { out: Mutex::new((write, false)), tty, events, control }
    }

    fn say(&self, message: &str) {
        self.report(Info, message);
    }

    /// Text says how bad it is in words ("warning: "), if at all; events have the level instead.
    fn report(&self, level: MessageLevel, message: &str) {
        if self.events {
            let message = message.strip_prefix("warning: ").unwrap_or(message);
            let level = match level {
                Info => "info",
                Warning => "warning",
                Error => "error",
            };
            return self.event(json!({"event": "message", "level": level, "text": message}));
        }
        if self.control.gone() {
            return;
        }
        let (write, inplace) = &mut *lock(&self.out);
        if std::mem::take(inplace) {
            write("\n");
        }
        write(&format!("{message}\n"));
    }

    /// Only with `events`.
    fn event(&self, event: Value) {
        if self.events && !self.control.gone() {
            (lock(&self.out).0)(&format!("{event}\n"));
        }
    }

    fn status(&self, line: &str) {
        if self.control.gone() {
            return;
        }
        let (write, inplace) = &mut *lock(&self.out);
        if self.tty {
            // Redraw in place instead of scrolling every 2 s.
            write(&format!("\r{line}\x1b[K"));
            *inplace = true;
        } else {
            write(&format!("{line}\n"));
        }
    }

    fn inplace(&self) -> bool {
        lock(&self.out).1
    }
}

/// Ask on the terminal; None at the end of input or when told to give up the question.
fn ask_terminal(control: &Control, question: &str) -> Option<String> {
    control.prompting(true);
    write_stdout(question);
    let answer = read_line_from(libc::STDIN_FILENO, control);
    control.prompting(false);
    answer
}

/// Not `stdin().read_line`, which carries on after a signal: poll, so that Ctrl-C can end it.
/// One byte at a time: what follows the line is for the next question.
fn read_line_from(fd: RawFd, control: &Control) -> Option<String> {
    use io::ErrorKind::{Interrupted, WouldBlock};
    let again = || matches!(io::Error::last_os_error().kind(), Interrupted | WouldBlock);
    let mut line = Vec::new();
    while !control.skip_prompt() {
        let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        match unsafe { libc::poll(&mut ready, 1, 100) } {
            0 => continue,
            -1 if again() => continue,
            -1 => return None,
            _ => {}
        }
        let mut byte = 0u8;
        // SAFETY: the buffer is one byte, as said.
        match unsafe { libc::read(fd, (&raw mut byte).cast(), 1) } {
            1 if byte == b'\n' => return Some(String::from_utf8_lossy(&line).into_owned()),
            1 => line.push(byte),
            -1 if again() => {}
            _ => return None,
        }
    }
    None
}

// ---------------------------------------------------------------- settings

/// How `finalize` turns recorded chunks into a transcript and a summary.
#[derive(Clone, Debug)]
pub struct FinalizeOptions {
    /// The diarizing STT model.
    pub model: String,
    pub data_policy: String,
    pub language: Option<String>,
    pub keyterms: Vec<String>,
    pub summary_model: String,
    pub summary_instructions: Option<String>,
    /// None: the transcript is not cleaned.
    pub cleanup_model: Option<String>,
    pub cleanup_instructions: Option<String>,
    pub cleanup_reasoning: String,
    pub cleanup_routing: String,
}

impl FinalizeOptions {
    fn diarize_request(&self) -> DiarizeRequest {
        DiarizeRequest {
            language: self.language.clone(),
            keyterms: self.keyterms.clone(),
            ..DiarizeRequest::new(&self.model, &self.data_policy)
        }
    }
}

struct Settings {
    /// Set even when `options` has none because meetings aren't cleaned by themselves:
    /// `meetings clean` works either way.
    cleanup_model: String,
    options: FinalizeOptions,
}

impl Settings {
    fn load(config: &Config) -> Result<Self, ConfigError> {
        let text = |key| Ok::<_, ConfigError>(config.str(key)?.unwrap_or_default());
        let keyterms = if config.bool("use_keyterms")? { config.keyterms()? } else { vec![] };
        let cleanup = config.bool("meeting_cleanup")?;
        let cleanup_model = match config.str("meeting_cleanup_model")?.filter(|m| !m.is_empty()) {
            Some(model) => model,
            None => text("cleanup_model")?,
        };
        let options = FinalizeOptions {
            model: text("meeting_model")?,
            data_policy: text("data_policy")?,
            language: config.str("language")?,
            keyterms,
            summary_model: text("meeting_summary_model")?,
            summary_instructions: config.str("meeting_summary_instructions")?,
            cleanup_model: cleanup.then(|| cleanup_model.clone()),
            cleanup_instructions: config.str("cleanup_instructions")?,
            cleanup_reasoning: text("cleanup_reasoning")?,
            cleanup_routing: text("cleanup_routing")?,
        };
        Ok(Settings { cleanup_model, options })
    }
}

// ---------------------------------------------------------------- the passes over a meeting

/// Where the search for a pause to cut at starts; never so late that there is none.
fn min_chunk_s(max_s: f64) -> f64 {
    MIN_CHUNK_S.min(max_s / 2.0)
}

fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    let (m, s) = (s / 60, s % 60);
    if m < 100 { format!("{m}:{s:02}") } else { format!("{}:{:02}:{s:02}", m / 60, m % 60) }
}

/// Python's `datetime.isoformat()`.
fn isoformat(t: NaiveDateTime) -> String {
    let base = t.format("%Y-%m-%dT%H:%M:%S").to_string();
    match t.nanosecond() / 1000 {
        0 => base,
        micros => format!("{base}.{micros:06}"),
    }
}

fn now() -> NaiveDateTime {
    Local::now().naive_local()
}

/// Where the passes over a meeting say what went wrong, and how bad it is.
type Report<'a> = &'a mut dyn FnMut(MessageLevel, &str);

fn save_meta(meeting: &Meeting, out: Report) -> bool {
    store::save_meta(meeting).inspect_err(|e| out(Error, &format!("warning: could not save meta.json: {e}"))).is_ok()
}

fn has_speech(transcript: &str) -> bool {
    static TURN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\*\*[^*\n]+\*\* \(").expect("valid regex"));
    TURN.is_match(transcript)
}

/// Write summary.md from `transcript`; false (with the reason in meta) if that didn't work.
fn summarize_into(
    meeting: &mut Meeting,
    transcript: &str,
    options: &FinalizeOptions,
    remote: &dyn Remote,
    out: Report,
) -> bool {
    if !has_speech(transcript) {
        // Nothing said: don't pay for a call.
        meeting.summary_status = Some("failed: no speech transcribed".into());
        out(Error, "no speech was transcribed; skipped the summary");
        return false;
    }
    let request = SummaryRequest {
        model: &options.summary_model,
        instructions: options.summary_instructions.as_deref(),
        keyterms: &options.keyterms,
        data_policy: &options.data_policy,
    };
    let written =
        summary::summarize(transcript, &request, remote).map_err(|e| e.to_string()).and_then(|(markdown, usage)| {
            meeting.cost_summary += usage_cost(&usage).unwrap_or(0.0); // billed even if not saved
            let (title, mut text) = summary::split_title(&markdown);
            // Never replace a name the user gave.
            if title.is_some() && meeting.title.as_deref().is_none_or(str::is_empty) {
                meeting.title = title;
            }
            if !text.ends_with('\n') {
                text.push('\n');
            }
            write_atomic(&meeting.summary_path(), text.as_bytes()).map_err(|e| e.to_string())
        });
    match written {
        Ok(()) => {
            meeting.summary_status = Some("ok".into());
            meeting.summary_model = options.summary_model.clone();
            true
        }
        Err(e) => {
            meeting.summary_status = Some(format!("failed: {e}"));
            out(Error, &format!("summary failed: {e} (retry with `whisperer meetings summarize {}`)", meeting.id));
            false
        }
    }
}

/// LLM-clean `transcript`; write transcript.md and return its text if any turn could be cleaned,
/// else keep transcript.md as it is and return None.
fn clean_into(
    meeting: &mut Meeting,
    transcript: &str,
    model: &str,
    options: &FinalizeOptions,
    remote: &dyn Remote,
    out: Report,
) -> Option<String> {
    let request = CleanRequest {
        model,
        instructions: options.cleanup_instructions.as_deref(),
        keyterms: &options.keyterms,
        reasoning: &options.cleanup_reasoning,
        routing: &options.cleanup_routing,
        data_policy: &options.data_policy,
    };
    let result = cleanup::clean_transcript(transcript, &request, remote);
    meeting.cost_cleanup += result.cost;
    let problem = result.problem.unwrap_or_else(|| "None".into());
    let failure = if result.kept == result.turns {
        Some(problem.clone())
    } else {
        write_atomic(&meeting.transcript_path(), result.text.as_bytes()).err().map(|e| e.to_string())
    };
    if let Some(why) = failure {
        meeting.cleanup_status = Some(format!("failed: {why}"));
        out(
            Warning,
            &format!(
                "transcript cleanup failed: {why}; kept transcript.md as it was (retry with `whisperer meetings clean {}`)",
                meeting.id
            ),
        );
        return None;
    }
    meeting.cleanup_model = Some(model.to_owned());
    if result.kept > 0 {
        let note = format!("{} of {} turns kept as transcribed ({problem})", result.kept, result.turns);
        meeting.cleanup_status = Some(format!("partial: {note}"));
        out(Warning, &format!("transcript cleanup: {note}"));
    } else {
        meeting.cleanup_status = Some("ok".into());
    }
    Some(result.text)
}

/// The meeting-wide label of every (chunk, speaker), in the order they first spoke.
fn speaker_map(segments: &Chunks, mapping: &std::collections::HashMap<Pair, String>) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = vec![];
    for (&chunk, turns) in segments {
        for turn in turns {
            let key = format!("c{chunk}:{}", turn.speaker);
            if let Some(who) = mapping.get(&(chunk, turn.speaker))
                && !found.iter().any(|(k, _)| *k == key)
            {
                found.push((key, who.clone()));
            }
        }
    }
    found
}

/// transcript.raw.md rebuilt from meta, so retried chunks don't leave stale GAP lines.
fn raw_transcript(meeting: &Meeting) -> String {
    let mut text = String::new();
    for c in &meeting.chunks {
        if c.status == ChunkStatus::Done {
            for s in &c.segments {
                text.push_str(&format!("[c{} sp{}] {}\n", c.index, s.speaker, s.text));
            }
        } else {
            text.push_str(&format!("[c{} GAP] {}\n", c.index, why_missing(c)));
        }
    }
    text
}

fn why_missing(chunk: &store::ChunkMeta) -> &str {
    chunk.error.as_deref().filter(|e| !e.is_empty()).unwrap_or(chunk.status.as_str())
}

/// Re-transcribe chunks that are not done (from their audio on disk), merge speakers, write
/// transcript.md (LLM-cleaned when `cleanup_model` is set) and summary.md. Returns 1 if a chunk or
/// the summary still failed, or something could not be saved.
pub fn finalize(
    meeting: &mut Meeting,
    options: &FinalizeOptions,
    remote: &Arc<dyn Remote>,
    out: &mut dyn FnMut(&str),
) -> i32 {
    finalize_reporting(meeting, options, remote, &mut |_, message| out(message))
}

/// `finalize`, telling how bad each message is: an error if it is why the result is 1.
fn finalize_reporting(meeting: &mut Meeting, options: &FinalizeOptions, remote: &Arc<dyn Remote>, out: Report) -> i32 {
    let mut ok = true;
    if meeting.ended.is_none() && !meeting.chunks.is_empty() {
        // A crashed run never recorded its length or end.
        meeting.duration_s = meeting.chunks.iter().map(|c| c.offset_s + c.duration_s).fold(0.0, f64::max);
        let start = NaiveDateTime::parse_from_str(&meeting.started, "%Y-%m-%dT%H:%M:%S%.f");
        let length = TimeDelta::microseconds((meeting.duration_s * 1e6).round_ties_even() as i64);
        if let Some(end) = start.ok().and_then(|s| s.checked_add_signed(length)) {
            meeting.ended = Some(isoformat(end));
        }
        ok &= save_meta(meeting, out);
    }
    let todo: Vec<i64> = meeting.chunks.iter().filter(|c| c.status != ChunkStatus::Done).map(|c| c.index).collect();
    if !todo.is_empty() {
        out(Info, &format!("transcribing {} chunk(s) again…", todo.len()));
        let shared: SharedMeeting = Arc::new(Mutex::new(meeting.clone()));
        let pipe = Pipeline::new(shared.clone(), remote.clone(), options.diarize_request());
        for index in todo {
            pipe.retry(index);
        }
        pipe.join();
        if pipe.status().keyterms_refused {
            out(Warning, &format!("{} {KEYTERMS_REFUSED}", options.model));
        }
        *meeting = lock(&shared).clone();
    }
    for c in &meeting.chunks {
        if c.status != ChunkStatus::Done {
            ok = false;
            out(
                Error,
                &format!(
                    "chunk {} ({}) is missing from the transcript: {}",
                    c.index,
                    clock(c.offset_s),
                    why_missing(c)
                ),
            );
        }
    }
    let segments = labels::segments(meeting);
    let sides = labels::sides(meeting);
    let roll_call = DiarizeRequest::new(&options.model, &options.data_policy);
    let load = |index| store::chunk_samples(meeting, index);
    let (mapping, merged) = match voices::match_voices(&segments, &load, &sides, remote.as_ref(), &roll_call) {
        Ok((found, cost)) => {
            meeting.cost_stt += cost;
            (speakers::by_voice(&segments, &found), true)
        }
        Err(e) => {
            // Never lose the transcript over this.
            out(
                Warning,
                &format!("could not match the speakers by voice ({e}); going by what they say, which is less reliable"),
            );
            let merge =
                speakers::reconcile(&segments, &sides, &options.summary_model, &options.data_policy, remote.as_ref());
            meeting.cost_summary += usage_cost(&merge.usage).unwrap_or(0.0);
            (merge.mapping, merge.ok)
        }
    };
    if !merged {
        out(Warning, "speaker merge failed; kept per-chunk labels");
    }
    let before = std::mem::replace(&mut meeting.speakers, speaker_map(&segments, &mapping));
    labels::carry_over(meeting, &before);
    let mut transcript = labels::render(meeting);
    if let Err(e) = write_atomic(&meeting.transcript_path(), transcript.as_bytes()) {
        out(Error, &format!("warning: could not write transcript.md: {e}"));
        ok = false;
    }
    meeting.cleanup_model = None;
    meeting.cleanup_status = None;
    if segments.values().any(|s| !s.is_empty()) {
        if let Some(model) = options.cleanup_model.as_deref().filter(|m| !m.is_empty())
            && let Some(cleaned) = clean_into(meeting, &transcript, model, options, remote.as_ref(), out)
        {
            transcript = cleaned;
        }
        ok &= summarize_into(meeting, &transcript, options, remote.as_ref(), out);
    } else {
        meeting.summary_status = Some("failed: no speech in the transcript".into());
        out(Error, "no speech was transcribed; skipped the summary");
        ok = false;
    }
    if let Err(e) = write_atomic(&meeting.raw_transcript_path(), raw_transcript(meeting).as_bytes()) {
        out(Error, &format!("warning: could not write transcript.raw.md: {e}"));
        ok = false;
    }
    ok &= save_meta(meeting, out);
    if ok { 0 } else { 1 }
}

// ---------------------------------------------------------------- status line

/// When the recording started, and now.
type Span = (Instant, Instant);

fn problems(st: &Status, (started, now): Span, health: &Health, skew_dropped: u64) -> Vec<String> {
    let mut found = vec![];
    if let Some(error) = st.error.as_deref().filter(|e| !e.is_empty()) {
        found.push(format!("error: {error}"));
    }
    // Side and seconds within 19 columns: the dashboard has no room for more in an 80-column terminal.
    for (name, channel) in [("mic", &health.mic), ("app", &health.system)] {
        let stall_s = now.saturating_duration_since(channel.last_buffer.unwrap_or(started)).as_secs_f64();
        if stall_s >= STALL_AFTER_S {
            let why = channel.problem.as_ref().map(|p| format!(" ({p})")).unwrap_or_default();
            found.push(format!("no {name} audio: {}s{why}", stall_s as u64));
        } else if let Some(problem) = channel.problem.as_deref().filter(|p| p.starts_with(UNRESPONSIVE)) {
            // Other problems can wait for that; with this one no device is opened again.
            found.push(format!("{name}: {problem}"));
        }
    }
    if health.deaf {
        found.push(format!("apps are silent (check {})", Permission::ScreenRecording.name()));
    }
    if health.mute {
        found.push("mic silent (muted?)".into());
    }
    if health.callback_errors > 0 {
        found.push(format!("capture errors: {} (last: {})", health.callback_errors, health.callback_error));
    }
    if skew_dropped > 0 {
        found.push(format!("{:.1}s of late audio dropped", skew_dropped as f64 / 16000.0));
    }
    found
}

/// Compact warning labels for the dashboard's narrow meeting bar. The fixed ones take at most 16 columns,
/// "no mic audio: 3600s" takes 19; one with a larger number is wider, and the bar of an 80-column
/// terminal may cut it. Full reasons are delivered via one-shot Warning message events.
fn bar_problems(st: &Status, (started, now): Span, health: &Health, skew_dropped: u64) -> Vec<String> {
    let mut found = vec![];
    if st.error.as_deref().is_some_and(|e| !e.is_empty()) {
        found.push("chunk error".into());
    }
    for (name, channel) in [("mic", &health.mic), ("app", &health.system)] {
        let stall_s = now.saturating_duration_since(channel.last_buffer.unwrap_or(started)).as_secs_f64();
        if stall_s >= STALL_AFTER_S {
            found.push(format!("no {name} audio: {}s", stall_s as u64));
        } else if channel.problem.as_deref().is_some_and(|p| p.starts_with(UNRESPONSIVE)) {
            found.push(format!("{name} unresponsive"));
        }
    }
    if health.deaf {
        found.push("apps silent".into());
    }
    if health.mute {
        found.push("mic muted?".into());
    }
    if health.callback_errors > 0 {
        let s = if health.callback_errors == 1 { "" } else { "s" };
        found.push(format!("{} capture error{s}", health.callback_errors));
    }
    if skew_dropped > 0 {
        found.push(format!("{:.1}s audio dropped", skew_dropped as f64 / 16000.0));
    }
    found
}

/// The problem there is now, unless it was `seen` the last time. Once it is gone, the same one is new again.
fn newly<'a>(seen: &mut Option<String>, now: Option<&'a str>) -> Option<&'a str> {
    if seen.as_deref() == now {
        return None;
    }
    *seen = now.map(str::to_owned);
    now
}

/// What has been told of what is wrong with a recording, so that each problem is told when it begins and
/// not at every look. Without `events` the status line shows them all; only `deaf` needs advice, too.
struct RecordingAlerts {
    events: bool,
    host: fn() -> &'static str,
    started: Instant,
    /// As of the last look.
    deaf: bool,
    mute: bool,
    /// Of the microphone and of the system audio.
    problems: [Option<String>; 2],
    callback_error: Option<String>,
    /// How many errors of the pipeline and of the chunker have been seen.
    chunk_errors: [u64; 2],
}

impl RecordingAlerts {
    fn new(events: bool, host: fn() -> &'static str, started: Instant) -> Self {
        RecordingAlerts {
            events,
            host,
            started,
            deaf: false,
            mute: false,
            problems: [None, None],
            callback_error: None,
            chunk_errors: [0, 0],
        }
    }

    /// What is new in the capture's health.
    fn of_health(&mut self, health: &Health, now: Instant) -> Vec<String> {
        let mut new = vec![];
        if health.deaf && !self.deaf {
            new.push(deaf_advice((self.host)()));
        }
        self.deaf = health.deaf;
        if !self.events {
            return new;
        }
        if health.mute && !self.mute {
            new.push("microphone is silent (muted, or closed lid?)".into());
        }
        self.mute = health.mute;
        let sides = [("microphone", &health.mic), ("system audio", &health.system)];
        for ((label, channel), seen) in sides.into_iter().zip(&mut self.problems) {
            let quiet_for = now.saturating_duration_since(channel.last_buffer.unwrap_or(self.started));
            let stalled = quiet_for.as_secs_f64() >= STALL_AFTER_S;
            let problem = channel.problem.as_deref();
            let active = problem.filter(|p| !p.is_empty() && (stalled || p.starts_with(UNRESPONSIVE)));
            if let Some(problem) = newly(seen, active) {
                new.push(format!("{label}: {problem}"));
            }
        }
        // One that comes back is not told again: `callback_error` stays when the errors stop.
        let error = Some(health.callback_error.as_str()).filter(|e| health.callback_errors > 0 && !e.is_empty());
        if error.is_some()
            && let Some(error) = newly(&mut self.callback_error, error)
        {
            new.push(format!("capture error: {error}"));
        }
        new
    }

    /// What is new of the pipeline's and the chunker's errors: how many there have been, and the latest.
    /// Counted because another chunk can fail in the same words.
    fn of_chunks(&mut self, pipeline: (u64, Option<&str>), chunker: (u64, Option<&str>)) -> Vec<String> {
        if !self.events {
            return vec![];
        }
        let mut new = vec![];
        for ((count, latest), seen) in [pipeline, chunker].into_iter().zip(&mut self.chunk_errors) {
            if count > *seen
                && let Some(error) = latest.filter(|e| !e.is_empty())
            {
                new.push(format!("chunk error: {error}"));
            }
            *seen = count;
        }
        new
    }
}

/// What to do about `Health::deaf`. For while it is so and for afterwards.
fn deaf_advice(host: &str) -> String {
    format!(
        "only silence came from other apps, although one was playing. If you could hear it, macOS kept it from \
         {host}: System Settings → Privacy & Security → {} (or System Audio Recording Only). If {host} is on there, \
         remove it with − and add it again.",
        Permission::ScreenRecording.name()
    )
}

fn not_connected(mic: &str) -> String {
    format!("{mic} isn't connected; using the system default until it is")
}

fn status_line(st: &Status, span: Span, health: &Health, skew_dropped: u64) -> String {
    let elapsed = span.1.saturating_duration_since(span.0).as_secs_f64();
    let mut line = format!("recording {} · chunks {} done, {} pending", clock(elapsed), st.done, st.pending);
    if st.failed > 0 {
        line.push_str(&format!(", {} failed", st.failed));
    }
    if st.lost > 0 {
        line.push_str(&format!(", {} LOST", st.lost));
    }
    if let Some((text, age)) = st.last_text.as_deref().filter(|t| !t.is_empty()).zip(st.last_age_s) {
        // One line, whatever the transcript holds.
        let text: String = words(text).collect::<Vec<_>>().join(" ").chars().take(60).collect();
        line.push_str(&format!(" · last {}s ago: \"{text}\"", age as u64));
    }
    for problem in problems(st, span, health, skew_dropped) {
        line.push_str(" · ");
        line.push_str(&problem);
    }
    line
}

// ---------------------------------------------------------------- speakers

/// Each speaker's label and the longest thing they said, to recognise them by.
fn quotes(meeting: &Meeting) -> Vec<(String, String)> {
    labels::voices(meeting, 1)
        .into_iter()
        .filter_map(|v| {
            let (_, said) = v.samples.into_iter().next()?;
            let quote = if said.chars().count() <= 100 {
                said
            } else {
                format!("{}…", said.chars().take(99).collect::<String>())
            };
            Some((v.label, format!("\"{quote}\"")))
        })
        .collect()
}

/// The speakers who used the microphone, each with a quote.
fn on_mic(meeting: &Meeting) -> Vec<(String, String)> {
    let who: Vec<&str> = labels::sides(meeting)
        .into_iter()
        .filter(|&(_, side)| side == Side::Mic)
        .filter_map(|((chunk, speaker), _)| meeting.speaker(chunk, speaker))
        .collect();
    quotes(meeting).into_iter().filter(|(name, _)| who.contains(&name.as_str())).collect()
}

/// Make the named speakers "You" in meta and in transcript.md, whose cleaned text stays. False if
/// nothing was changed.
fn set_you(meeting: &mut Meeting, chosen: &[String], out: &mut dyn FnMut(&str)) -> bool {
    let mut known = meeting.speaker_labels();
    let joined = chosen.join(" ").replace(',', " ");
    let mut wanted: Vec<String> = words(&joined).map(str::to_lowercase).filter(|w| w != "speaker").collect();
    let none = wanted == ["none"];
    let you: Vec<String> = known
        .iter()
        .filter(|label| {
            let label = label.to_lowercase();
            !none && wanted.iter().any(|w| w == label.strip_prefix("speaker ").unwrap_or(&label))
        })
        .map(|s| (*s).to_owned())
        .collect();
    wanted.sort();
    wanted.dedup();
    if !none && (wanted.is_empty() || you.len() != wanted.len()) {
        known.sort_unstable();
        out(&format!("no such speaker; choose from {}, or none", known.join(", ")));
        return false;
    }
    let names = meeting.names.clone();
    match labels::assign(meeting, Some(you), &names) {
        Ok(true) => true,
        Ok(false) => {
            out(&format!(
                "transcript.md has been edited, so its labels stay; `whisperer meetings clean {}` writes it again",
                meeting.id
            ));
            true
        }
        Err(e) => {
            out(&format!("warning: could not label the speakers: {e}"));
            false
        }
    }
}

// ---------------------------------------------------------------- help, list, show, search

/// (action, what it does, details)
const HELP: [(&str, &str, &str); 12] = [
    (
        "start",
        "record microphone + system audio until Ctrl-C, then write the transcript and summary.",
        "Records your microphone and the system audio until Ctrl-C, transcribing with speaker labels \
         in chunks as it goes. When you stop it merges speakers, writes transcript.md (LLM-cleaned) \
         and summary.md. Costs one STT request per chunk plus the speaker-merge, cleanup and summary calls.",
    ),
    (
        "list",
        "list meetings: number, date, length, cost, title (the default); --since 7d limits to recent ones.",
        "Lists recorded meetings with their number N, date, length, total cost and title or first summary line. \
         Use N with the other actions. `--since WHEN` shows only meetings started since WHEN: a relative \
         duration like 7d, 24h or 30m, or a date YYYY-MM-DD. Numbers stay the same as in the full list. \
         No network, no cost.",
    ),
    (
        "show",
        "print transcript turns for meeting N (or `latest`), optionally from --from TIME to --to TIME.",
        "Prints transcript turns for meeting N (or `latest`, the newest meeting) in the same format as \
         transcript.md. `--from TIME` and `--to TIME` limit it to a range of the call, as offsets from its \
         start (M:SS, H:MM:SS or seconds); `--speaker NAME` keeps only that speaker. Local only, no cost.",
    ),
    (
        "search",
        "search across meetings' transcripts and summaries.",
        "Searches every meeting's transcript and summary for the words given (all must match, fuzzy on \
         prefixes and one-letter typos) and prints the best matches with their meeting number, date, title \
         and snippets. `--since WHEN` limits to recent meetings, `--limit N` to N matches (default 10). \
         Local only, no cost.",
    ),
    (
        "summary",
        "print summary.md for meeting N.",
        "Prints summary.md (summary and action items) for meeting N. Local only, no cost.",
    ),
    (
        "transcript",
        "print the (cleaned) transcript.md for meeting N.",
        "Prints transcript.md for meeting N: speaker-labelled and LLM-cleaned (transcript.raw.md keeps \
         the untouched per-chunk record; if cleanup failed this is the uncleaned text). Local only, no cost.",
    ),
    (
        "clean",
        "redo the LLM cleanup of meeting N's transcript from the stored chunks.",
        "Re-renders the transcript from the chunks stored in meta.json and the saved speaker names, runs \
         the LLM cleanup again (meeting_cleanup_model, cleanup_instructions) and rewrites transcript.md. Use it \
         when cleanup failed or after changing the model. Does not re-transcribe or redo the summary. \
         Costs one chat request per ~6000 characters of transcript.",
    ),
    (
        "summarize",
        "redo the summary of meeting N from its current transcript.md.",
        "Writes summary.md again from the existing transcript.md. Use it after a failed summary or after \
         changing meeting_summary_model or its instructions. Costs one chat request over the transcript.",
    ),
    (
        "finalize",
        "retry failed chunks, then redo transcript, cleanup and summary.",
        "Re-transcribes chunks that failed or are missing, merges speakers, rewrites transcript.md \
         (LLM cleanup) and the summary. Costs one STT request per unfinished chunk plus the cleanup \
         and summary calls.",
    ),
    (
        "you",
        "say which speaker in meeting N is you (`you N 2`, `you N none`), or show the choices.",
        "Shows speaker 2 as \"You\" in meeting N's transcript (`meetings you N 2`; several: `1 3`), or nobody \
         (`none`). Without a speaker it lists them with a quote each. The summary \
         keeps its old labels until `meetings summarize N`. Local only, no cost.",
    ),
    (
        "delete",
        "delete meeting N's folder, audio included; asks first unless --yes.",
        "Deletes the whole meeting folder: transcript, summary and the audio. It cannot be undone, so it \
         asks first; `--yes` skips the question. No cost.",
    ),
    (
        "help",
        "explain the actions; `meetings help ACTION` gives details.",
        "`whisperer meetings help` lists every action; `whisperer meetings help ACTION` explains one. \
         Needs no API key.",
    ),
];

fn help(topic: Option<&str>, out: &mut dyn FnMut(&str)) -> i32 {
    let Some(topic) = topic.filter(|t| !t.is_empty()) else {
        for (name, text, _) in HELP {
            out(&format!("{name:<11} {text}"));
        }
        out("\nDetails: `whisperer meetings help ACTION`");
        return 0;
    };
    let Some((_, _, details)) = HELP.iter().find(|(name, ..)| *name == topic) else {
        let names: Vec<&str> = HELP.iter().map(|h| h.0).collect();
        out(&format!("unknown action {}; choose from: {}", py_repr(topic), names.join(", ")));
        return 1;
    };
    let n = if matches!(topic, "start" | "list" | "search" | "help") { "" } else { " N" };
    out(&format!("whisperer meetings {topic}{n}\n\n{details}"));
    0
}

/// Start of the --since window: a relative duration (7d, 24h, 30m, 90s, 2w) or YYYY-MM-DD.
fn since_cutoff(value: &str, now: NaiveDateTime) -> Result<NaiveDateTime, String> {
    static SINCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([0-9]+)([smhdw])$").expect("valid regex"));
    let v = value.trim().to_lowercase();
    let cutoff = match SINCE.captures(&v) {
        Some(m) => {
            let unit = match &m[2] {
                "s" => 1,
                "m" => 60,
                "h" => 3600,
                "d" => 86_400,
                _ => 7 * 86_400,
            };
            let seconds = m[1].parse::<i64>().ok().and_then(|n| n.checked_mul(unit));
            seconds.and_then(TimeDelta::try_seconds).and_then(|d| now.checked_sub_signed(d))
        }
        None => ["%Y-%m-%d", "%Y%m%d"]
            .into_iter()
            .filter(|f| v.len() == if f.contains('-') { 10 } else { 8 })
            .find_map(|f| NaiveDate::parse_from_str(&v, f).ok())
            .and_then(|day| day.and_hms_opt(0, 0, 0)),
    };
    cutoff.ok_or_else(|| format!("bad --since {}: use 7d, 24h, 30m or YYYY-MM-DD", py_repr(value)))
}

/// "2026-12-21 10:00" of an ISO time.
fn minute(started: &str) -> String {
    started.chars().take(16).collect::<String>().replace('T', " ")
}

/// A meeting's number in the list.
fn number(paths: &Paths, id: &str) -> Option<usize> {
    store::list_meetings(paths).iter().position(|m| m.id == id).map(|i| i + 1)
}

fn list(paths: &Paths, since: Option<&str>, out: &mut dyn FnMut(&str)) -> i32 {
    let meetings = store::list_meetings(paths);
    if meetings.is_empty() {
        out("no meetings yet; record one with `whisperer meetings start`");
        return 0;
    }
    let since = since.filter(|s| !s.is_empty());
    let cutoff = match since.map(|s| since_cutoff(s, now())).transpose() {
        Ok(cutoff) => cutoff,
        Err(e) => {
            out(&e);
            return 1;
        }
    };
    let mut shown = 0;
    for (i, m) in meetings.iter().enumerate() {
        let i = i + 1;
        if cutoff.is_some_and(|c| !query::started_since(m, c)) {
            continue;
        }
        let seconds = query::length_s(m) as u64;
        let note = query::attention(m).map_or_else(String::new, |Attention { note, action }| match action {
            Some(action) => format!("  ({note}: `whisperer meetings {} {i}`)", action.as_str()),
            None => format!("  ({note})"),
        });
        let line = format!(
            "{i:>3}  {}  {:02}:{:02}  ${:.2}  {}{note}",
            minute(&m.started),
            seconds / 60,
            seconds % 60,
            m.cost(),
            query::display_name(m)
        );
        out(line.trim_end());
        shown += 1;
    }
    if let Some(since) = since
        && shown == 0
    {
        out(&format!("no meetings since {since}"));
    }
    0
}

/// Offset into a call: M:SS, H:MM:SS or plain seconds.
fn offset_arg(value: &str) -> Result<f64, String> {
    let parts: Vec<&str> = value.trim().split(':').collect();
    let digits = |p: &&str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if parts.len() <= 3 && parts.iter().all(digits) {
        return Ok(parts.iter().fold(0.0, |total, p| total * 60.0 + p.parse::<f64>().unwrap_or(0.0)));
    }
    Err(format!("bad time {}: use M:SS, H:MM:SS or seconds", py_repr(value)))
}

fn show(
    meeting: &Meeting,
    from: Option<&str>,
    to: Option<&str>,
    speaker: Option<&str>,
    out: &mut dyn FnMut(&str),
) -> i32 {
    let offset = |value: Option<&str>| value.filter(|v| !v.is_empty()).map(offset_arg).transpose();
    let (from, to) = match (offset(from), offset(to)) {
        (Ok(from), Ok(to)) => (from, to),
        (Err(e), _) | (_, Err(e)) => {
            out(&e);
            return 1;
        }
    };
    let Ok(text) = std::fs::read(meeting.transcript_path()) else {
        out(&format!("{0} has no transcript.md yet; try `whisperer meetings finalize {0}`", meeting.id));
        return 1;
    };
    let mut turns = query::parse_transcript(&String::from_utf8_lossy(&text));
    turns.sort_by_key(|t| t.offset_s);
    let turns = query::select(turns, from, to, speaker, query::length_s(meeting));
    if turns.is_empty() {
        out(&format!("no turns in {} match", meeting.id));
        return 0;
    }
    for t in turns {
        match t.speaker {
            None => out(&format!("*[{}]*", t.text)),
            Some(who) => out(&format!("**{who}** ({}) {}", speakers::stamp(t.offset_s as f64), t.text)),
        }
    }
    0
}

fn search(paths: &Paths, text: &str, since: Option<&str>, limit: i64, out: &mut dyn FnMut(&str)) -> i32 {
    let found = since.filter(|s| !s.is_empty()).map(|s| since_cutoff(s, now())).transpose().and_then(|since| {
        let options = query::SearchOptions { limit, since, ..Default::default() };
        query::search(paths, text, &options).map_err(|e| e.to_string())
    });
    let hits = match found {
        Ok(hits) => hits,
        Err(e) => {
            out(&e);
            return 1;
        }
    };
    if hits.is_empty() {
        out(&format!("no matches for {}", py_repr(text)));
        return 0;
    }
    let listed = store::list_meetings(paths);
    for h in hits {
        let (n, name) = match listed.iter().position(|m| m.id == h.id) {
            Some(i) => ((i + 1).to_string(), query::display_name(&listed[i])),
            None => ("?".into(), h.title.clone().unwrap_or_default()),
        };
        out(format!("{n:>3}  {}  {name}", minute(&h.started)).trim_end());
        for s in h.snippets {
            let offset = s.offset.as_deref().and_then(|o| offset_arg(o).ok());
            let at = offset.map_or_else(String::new, |o| format!(" {}", speakers::stamp(o)));
            out(&format!("       [{}{at}] {}", s.source, s.text));
        }
    }
    0
}

// ---------------------------------------------------------------- running it

type Ask = Box<dyn FnMut(&str) -> Option<String>>;
type MakeCapture = Box<dyn FnMut(OnBuffer, Option<String>) -> Box<dyn Capture>>;
/// (model, data_policy) -> what is wrong with it.
type CheckModel = Box<dyn Fn(&str, &str) -> Option<String>>;

/// The actions, with everything they reach outside the meetings folder.
struct Runner<'a> {
    config: &'a Config,
    remote: Arc<dyn Remote>,
    console: Arc<Console>,
    control: Arc<Control>,
    key: Box<dyn Fn() -> Option<String>>,
    /// None without a terminal to ask on.
    ask: Option<Ask>,
    capture: MakeCapture,
    available: fn() -> bool,
    granted: Box<dyn Fn(Permission) -> bool>,
    request: Box<dyn Fn(Permission)>,
    host: fn() -> &'static str,
    model_problem: CheckModel,
    summary_warning: CheckModel,
    inputs: Box<dyn Fn() -> Vec<InputDevice>>,
    play: Box<dyn Fn(Sound)>,
    /// How long the recording loop sleeps between looks.
    tick: Duration,
    status_every: Duration,
    checkpoint_every: Duration,
}

/// A meeting while it is recorded.
struct Recording {
    /// As it was created; `shared` has what came since.
    meeting: Meeting,
    shared: SharedMeeting,
    pipe: Arc<Pipeline>,
    chunker: Arc<Mutex<Chunker>>,
    /// Of the loudest buffer since the last level event.
    level: Arc<Mutex<f32>>,
    /// When the first sample was recorded: opening the second device may take seconds, in which the first
    /// already delivers.
    began: Arc<OnceLock<Instant>>,
    capture: Box<dyn Capture>,
    sounds_on: bool,
}

/// Put the length and end of the recording into the meeting: up to `end`, however long ago that was.
fn save_end(meeting: &SharedMeeting, started: Instant, end: &End) -> io::Result<()> {
    let ended = end.instant().unwrap_or_else(Instant::now);
    let wall = end.wall().map_or_else(now, |t| DateTime::<Local>::from(t).naive_local());
    let mut meeting = lock(meeting);
    meeting.duration_s = ended.saturating_duration_since(started).as_secs_f64();
    meeting.ended = Some(isoformat(wall));
    store::save_meta(&meeting)
}

impl<'a> Runner<'a> {
    fn live(config: &'a Config, control: Arc<Control>, console: Arc<Console>) -> Self {
        let api = Arc::new(Api::live(config));
        let (problems, warnings) = (api.clone(), api.clone());
        let credentials = Credentials::live(config.env.clone());
        let cache_dir = config.paths.cache_dir.clone();
        let (theirs, end) = (control.clone(), control.end.clone());
        let ask: Option<Ask> =
            io::stdin().is_terminal().then(|| Box::new(move |q: &str| ask_terminal(&theirs, q)) as Ask);
        let tick = Duration::from_millis(if console.events { 100 } else { 200 });
        Runner {
            config,
            remote: api,
            console,
            control,
            key: Box::new(move || credentials.get()),
            ask,
            capture: Box::new(move |on_buffer, mic| Box::new(LiveCapture::new(on_buffer, mic, end.clone()))),
            available: capture::available,
            granted: Box::new(permissions::granted),
            request: Box::new(permissions::request),
            host: permissions::host_app,
            model_problem: Box::new(move |model, policy| problems.meeting_model_problem(model, policy)),
            summary_warning: Box::new(move |model, policy| warnings.summary_model_warning(model, policy)),
            inputs: Box::new(devices::list_inputs),
            play: Box::new(move |sound| sounds::play(&cache_dir, sound)),
            tick,
            status_every: STATUS_EVERY,
            checkpoint_every: CHECKPOINT_EVERY,
        }
    }

    fn say(&self, message: &str) {
        self.console.say(message);
    }

    fn warn(&self, message: &str) {
        self.console.report(Warning, message);
    }

    fn fail(&self, message: &str) {
        self.console.report(Error, message);
    }

    fn settings(&self) -> Option<Settings> {
        Settings::load(self.config).inspect_err(|e| self.fail(&e.0)).ok()
    }

    fn api_key(&self) -> bool {
        let found = (self.key)().is_some_and(|k| !k.is_empty());
        if !found {
            self.fail("no OpenRouter API key: run `whisperer key set`");
        }
        found
    }

    fn meetings(&mut self, action: Action) -> i32 {
        let console = self.console.clone();
        let out = &mut |m: &str| console.say(m);
        let paths = &self.config.paths;
        let (name, n) = match &action {
            Action::Start { title, device, .. } => return self.start(title.as_deref(), device.as_deref()),
            Action::Help { action } => return help(action.as_deref(), out),
            Action::List { since } => return list(paths, since.as_deref(), out),
            Action::Search { query, since, limit } => {
                return search(paths, &query.join(" "), since.as_deref(), *limit, out);
            }
            Action::Show { n, .. } => ("show", n.clone()),
            Action::Summary { n } => ("summary", n.clone()),
            Action::Transcript { n } => ("transcript", n.clone()),
            Action::Clean { n } => ("clean", n.clone()),
            Action::Summarize { n } => ("summarize", n.clone()),
            Action::Finalize { n } => ("finalize", n.clone()),
            Action::Delete { n, .. } => ("delete", n.clone()),
            Action::You { n, .. } => ("you", n.clone()),
        };
        let Some(n) = n.filter(|n| !n.is_empty()) else {
            out(&format!("`whisperer meetings {name}` needs a meeting number (see `whisperer meetings`)"));
            return 1;
        };
        let meeting = match store::resolve(paths, &n) {
            Ok(meeting) => meeting,
            Err(e) => {
                out(&e);
                return 1;
            }
        };
        match &action {
            Action::Show { from, to, speaker, .. } => {
                return show(&meeting, from.as_deref(), to.as_deref(), speaker.as_deref(), out);
            }
            Action::Summary { .. } | Action::Transcript { .. } => {
                let (path, fix) = match action {
                    Action::Summary { .. } => (meeting.summary_path(), FixAction::Summarize),
                    _ => (meeting.transcript_path(), FixAction::Finalize),
                };
                let Ok(text) = std::fs::read_to_string(&path) else {
                    let file = path.file_name().unwrap_or_default().to_string_lossy();
                    out(&format!("{} has no {file} yet; try `whisperer meetings {} {n}`", meeting.id, fix.as_str()));
                    return 1;
                };
                out(text.trim_end_matches('\n'));
                return 0;
            }
            Action::You { speaker, .. } if speaker.is_empty() => {
                for (who, quote) in quotes(&meeting) {
                    let name = labels::shown(&meeting, &who);
                    let shown = if name != who { format!(" ({name})") } else { String::new() };
                    out(&format!("{who}{shown}: {quote}"));
                }
                return 0;
            }
            _ => {}
        }
        let in_use = |out: &mut dyn FnMut(&str)| {
            let doing = if meeting.ended.is_some() { "being processed" } else { "recording" };
            out(&format!("meeting {n} is still {doing}"));
            1
        };
        if store::busy(&meeting) {
            return in_use(out);
        }
        if matches!(action, Action::Delete { yes: false, .. }) {
            let Some(ask) = &mut self.ask else {
                out("deleting can't be undone; add --yes to delete without being asked");
                return 1;
            };
            let name = query::display_name(&meeting);
            let name = if name.is_empty() { name } else { format!(" ({name})") };
            let question = format!("Delete the meeting of {}{name}, audio included? [y/N] ", minute(&meeting.started));
            let answer = ask(&question).unwrap_or_default().trim().to_lowercase();
            if answer != "y" && answer != "yes" {
                out("not deleted");
                return 1;
            }
        }
        // From here on nothing else may change it.
        let _held = match store::acquire(&meeting) {
            Ok(Some(held)) => held,
            Ok(None) => return in_use(out),
            Err(e) => {
                out(&format!("could not lock the meeting: {e}"));
                return 1;
            }
        };
        match store::load_meta(&meeting.path) {
            Ok(meeting) => self.change(action, meeting, &n),
            Err(e) => {
                out(&format!("could not read meta.json: {e}"));
                1
            }
        }
    }

    /// The actions that write to a meeting; the caller holds its lock.
    fn change(&mut self, action: Action, mut meeting: Meeting, n: &str) -> i32 {
        let console = self.console.clone();
        let out = &mut |m: &str| console.say(m);
        let report = &mut |level, m: &str| console.report(level, m);
        match &action {
            Action::You { speaker, .. } => {
                if meeting.speakers.is_empty() || !meeting.transcript_path().exists() {
                    out(&format!("{} has no transcript yet; try `whisperer meetings finalize {n}`", meeting.id));
                    return 1;
                }
                if !set_you(&mut meeting, speaker, out) {
                    return 1;
                }
                let who = meeting.you.unwrap_or_default().join(", ");
                let who = if who.is_empty() { "nobody" } else { &who };
                out(&format!("{who} is now You; `whisperer meetings summarize {n}` updates the summary too"));
                return 0;
            }
            Action::Delete { .. } => {
                return match store::delete(&meeting) {
                    Ok(()) => {
                        out(&format!("deleted {}", meeting.path.display()));
                        0
                    }
                    Err(e) => {
                        out(&format!("could not delete {}: {e}", meeting.path.display()));
                        1
                    }
                };
            }
            _ => {}
        }
        if !self.api_key() {
            return 1;
        }
        let Some(mut cfg) = self.settings() else { return 1 };
        match action {
            Action::Finalize { .. } => {
                if !meeting.model.is_empty() {
                    cfg.options.model = meeting.model.clone();
                }
                let rc = finalize(&mut meeting, &cfg.options, &self.remote, out);
                out(&format!("saved to {}", meeting.path.display()));
                rc
            }
            // Only the cleanup pass, over a fresh render of the chunks in meta.
            Action::Clean { .. } => {
                if !meeting.chunks.iter().any(|c| c.status == ChunkStatus::Done && !c.segments.is_empty()) {
                    out(&format!(
                        "{} has no transcribed speech to clean; run `whisperer meetings finalize {n}`",
                        meeting.id
                    ));
                    return 1;
                }
                let transcript = labels::render(&meeting);
                let remote = self.remote.as_ref();
                let done = clean_into(&mut meeting, &transcript, &cfg.cleanup_model, &cfg.options, remote, report);
                let saved = save_meta(&meeting, report);
                if done.is_some() {
                    out(&format!("saved to {}", meeting.transcript_path().display()));
                }
                if done.is_some() && saved { 0 } else { 1 }
            }
            // Summarize: only the summary pass, over the transcript as it is.
            _ => {
                let Ok(transcript) = std::fs::read_to_string(meeting.transcript_path()) else {
                    out(&format!(
                        "{} has no transcript.md yet; run `whisperer meetings finalize {n}` first",
                        meeting.id
                    ));
                    return 1;
                };
                let done = summarize_into(&mut meeting, &transcript, &cfg.options, self.remote.as_ref(), report);
                let saved = save_meta(&meeting, report);
                if done {
                    out(&format!("saved to {}", meeting.summary_path().display()));
                }
                if done && saved { 0 } else { 1 }
            }
        }
    }

    /// `meetings start`: checks, lock, recording, finishing, then the questions.
    fn start(&mut self, title: Option<&str>, device: Option<&str>) -> i32 {
        if !(self.available)() {
            self.fail("meetings need macOS 15 or newer");
            return 1;
        }
        if let Some(rc) = self.called_off() {
            return rc;
        }
        let Some(cfg) = self.settings() else { return 1 };
        let running = match instance_lock(self.config, "meeting.lock") {
            Ok(Some(held)) => held,
            Ok(None) => {
                self.fail("another meeting is already running");
                return 1;
            }
            Err(e) => {
                self.fail(&format!("could not lock meeting.lock: {e}"));
                return 1;
            }
        };
        if !self.api_key() {
            return 1;
        }
        // Only for a meeting that can start: checking may create a tap, and what is missing opens System
        // Settings.
        let missing = [Permission::ScreenRecording, Permission::Microphone].into_iter().find(|&p| !(self.granted)(p));
        if let Some(rc) = self.called_off() {
            return rc;
        }
        if let Some(needed) = missing {
            let setting = match needed {
                Permission::ScreenRecording => format!("{} (or System Audio Recording Only)", needed.name()),
                _ => needed.name().into(),
            };
            let retry =
                if self.console.events { "press shift+m again" } else { "run `whisperer meetings start` again" };
            self.fail(&format!(
                "{}: System Settings → Privacy & Security → {setting}, then {retry} \
                 (restart the terminal if it keeps failing)",
                permissions::summary((self.host)(), &[needed]),
            ));
            (self.request)(needed);
            return 1;
        }
        // These ask OpenRouter, which can take seconds.
        let options = &cfg.options;
        let problem = (self.model_problem)(&options.model, &options.data_policy);
        if let Some(rc) = self.called_off() {
            return rc;
        }
        if let Some(problem) = problem {
            self.fail(&problem);
            return 1;
        }
        let warning = (self.summary_warning)(&options.summary_model, &options.data_policy);
        if let Some(rc) = self.called_off() {
            return rc;
        }
        if let Some(warning) = warning {
            self.warn(&warning);
        }
        let (rc, meeting) = self.record(title, &cfg, device);
        drop(running);
        // Everything is written and unlocked; the name can wait for the user.
        let Some(meeting) = meeting else { return rc };
        let shown_name = |m: &Meeting| Some(query::display_name(m)).filter(|n| !n.is_empty()).unwrap_or(m.id.clone());
        if self.console.events {
            self.console.event(json!({
                "event": "finished", "id": meeting.id, "name": shown_name(&meeting),
                "you_open": meeting.you.is_none() && !on_mic(&meeting).is_empty(),
                "ok": rc == 0,
            }));
            return rc;
        }
        let name = self.name(&meeting, shown_name(&meeting));
        match store::load_meta(&meeting.path) {
            Ok(meeting) => self.ask_you(meeting),
            Err(e) => self.warn(&format!("warning: could not read meta.json: {e}")),
        }
        let n = number(&self.config.paths, &meeting.id).map_or("?".into(), |n| n.to_string());
        self.say(&format!("saved as meeting {n}: {name} (saved to {})", meeting.path.display()));
        rc
    }

    /// Told to stop before there was a recording: the exit code.
    fn called_off(&self) -> Option<i32> {
        if self.control.discarded() {
            self.console.event(json!({"event": "discarded"}));
            return Some(0);
        }
        self.control.stopped().then(|| {
            if self.console.events {
                self.console.event(json!({"event": "cancelled"}));
            } else {
                self.fail("stopped before recording started");
            }
            1
        })
    }

    /// The microphone to record (None for the system default): a missing one is taken when it comes.
    /// Then the names of the chosen one, if it is connected, and of the one to be used first.
    fn microphone(&self, spec: Option<&str>) -> (Option<String>, Option<String>, Option<String>) {
        let found = (self.inputs)();
        let spec = spec.filter(|s| !devices::is_default_spec(s));
        let chosen = spec.and_then(|s| devices::find(s, &found));
        if let (Some(spec), None) = (spec, chosen) {
            self.warn(&not_connected(spec));
        }
        let used = chosen.or_else(|| found.iter().find(|d| d.is_default));
        let mic = chosen.map(|d| d.uid.as_str()).filter(|u| !u.is_empty()).or(spec);
        (mic.map(str::to_owned), chosen.map(|d| d.name.clone()), used.map(|d| d.name.clone()))
    }

    /// Record until told to stop, then finalize. The meeting is None if none was kept.
    fn record(&mut self, title: Option<&str>, cfg: &Settings, device: Option<&str>) -> (i32, Option<Meeting>) {
        // Ctrl-C during the checks: no meeting folder yet.
        if let Some(rc) = self.called_off() {
            return (rc, None);
        }
        let config = self.config;
        let read = || {
            Ok::<_, ConfigError>((config.bool("sounds")?, config.int("meeting_chunk_seconds")?, config.str("device")?))
        };
        let (sounds_on, max_s, saved_device) = match read() {
            Ok(values) => values,
            Err(e) => {
                self.fail(&e.0);
                return (1, None);
            }
        };
        let device = device.filter(|d| !d.is_empty()).map(str::to_owned).or(saved_device);
        let (mic, chosen, used) = self.microphone(device.as_deref());
        let options = &cfg.options;
        let meeting = match store::create(&config.paths, now(), title, &options.model, &options.summary_model) {
            Ok(meeting) => meeting,
            Err(e) => {
                self.fail(&format!("could not create the meeting folder: {e}"));
                return (1, None);
            }
        };
        let _held = store::acquire(&meeting)
            .inspect_err(|e| self.warn(&format!("warning: could not lock the meeting: {e}")))
            .ok()
            .flatten();
        *lock(&self.control.meeting) = Some(meeting.clone());

        let mut rec = self.recording(meeting, options, max_s as f64, mic, sounds_on);
        let fallback = match rec.capture.start() {
            Ok(fallback) => fallback,
            Err(e) => {
                self.give_up(&rec, &e);
                return (1, None);
            }
        };
        let opened = rec.capture.microphone();
        self.sound(&rec, Sound::Start);
        let started = rec.began.get().copied().unwrap_or_else(Instant::now);
        let mic_name = self.microphone_in_use(fallback, opened, device.as_deref(), chosen, used);
        self.announce(&rec, started, mic_name.as_deref());

        let mut alerts = RecordingAlerts::new(self.console.events, self.host, started);
        let capture_error = guarded(|| self.watch_recording(&rec, started, &mut alerts)).unwrap_or_else(|e| {
            self.warn(&format!("warning: panic: {e}; finishing with what was recorded"));
            None
        });
        // Also when nobody asked for it. Closing the devices can take seconds, which aren't part of it.
        self.control.end.now();
        if self.control.discarded() {
            return (self.discard(&mut rec, capture_error.as_deref()), None);
        }
        self.console.event(json!({"event": "finishing"}));
        self.save_recording(&mut rec, started, capture_error.as_deref());
        if alerts.deaf {
            // Whoever was on a call wasn't looking at the terminal, and now is.
            self.warn(&deaf_advice((self.host)()));
        }
        let lost = self.report_losses(&rec, &options.model);
        self.finish(&rec, options, lost)
    }

    /// Everything a recording needs, with nothing opened yet.
    fn recording(
        &mut self,
        meeting: Meeting,
        options: &FinalizeOptions,
        max_s: f64,
        mic: Option<String>,
        sounds_on: bool,
    ) -> Recording {
        let shared: SharedMeeting = Arc::new(Mutex::new(meeting.clone()));
        let pipe = Arc::new(Pipeline::new(shared.clone(), self.remote.clone(), options.diarize_request()));
        let submit = pipe.clone();
        let chunker = Arc::new(Mutex::new(Chunker::new(
            ChunkerOptions { min_s: min_chunk_s(max_s), max_s, ..Default::default() },
            Box::new(move |chunk| submit.submit(chunk)),
        )));
        let level = Arc::new(Mutex::new(0.0f32));
        let began = Arc::new(OnceLock::new());
        let events = self.console.events;
        let (feed, loudest, first) = (chunker.clone(), level.clone(), began.clone());
        let on_buffer: OnBuffer = Box::new(move |channel, samples, pts| {
            first.get_or_init(|| {
                let (now, length) = (Instant::now(), samples.len() as f64 / f64::from(capture::SAMPLE_RATE));
                now.checked_sub(Duration::from_secs_f64(length)).unwrap_or(now)
            });
            if events && !samples.is_empty() {
                let power = samples.iter().map(|x| x * x).sum::<f32>() / samples.len() as f32;
                let mut loudest = lock(&loudest);
                *loudest = loudest.max(power.sqrt());
            }
            lock(&feed).feed(channel, samples, pts);
        });
        let capture = (self.capture)(on_buffer, mic);
        Recording { meeting, shared, pipe, chunker, level, began, capture, sounds_on }
    }

    fn sound(&self, rec: &Recording, sound: Sound) {
        if rec.sounds_on
            && let Err(e) = guarded(|| (self.play)(sound))
        {
            self.warn(&format!("warning: panic: {e}"));
        }
    }

    /// The capture didn't start: leave no meeting behind.
    fn give_up(&self, rec: &Recording, why: &str) {
        rec.pipe.join();
        self.remove_empty(&rec.meeting);
        self.sound(rec, Sound::Error);
        self.fail(&format!("could not start capturing: {why}"));
    }

    fn remove_empty(&self, meeting: &Meeting) {
        if let Err(e) = store::delete(meeting) {
            self.warn(&format!("warning: could not remove the empty meeting: {e}"));
        }
        *lock(&self.control.meeting) = None;
    }

    /// The name of the microphone that is recorded, once the capture has started. Warns if it isn't the
    /// one that was asked for. `chosen` and `used` are what `microphone` found before.
    fn microphone_in_use(
        &self,
        fallback: Option<String>,
        opened: Option<String>,
        device: Option<&str>,
        chosen: Option<String>,
        used: Option<String>,
    ) -> Option<String> {
        if let Some(why) = fallback {
            let wanted = chosen.as_deref().or(device).unwrap_or("the chosen microphone");
            self.warn(&format!("{wanted} can't be opened ({why}); using the system default until it can"));
            return opened.or_else(|| (self.inputs)().into_iter().find(|d| d.is_default).map(|d| d.name));
        }
        if opened.is_none() {
            return used;
        }
        // It may have been unplugged since we looked.
        if let Some(chosen) = chosen.filter(|c| opened.as_ref() != Some(c)) {
            self.warn(&not_connected(&chosen));
        }
        opened
    }

    /// The recording runs: say so, and from now on save it also when told to quit at once.
    fn announce(&self, rec: &Recording, started: Instant, mic_name: Option<&str>) {
        if let Some(name) = mic_name.filter(|n| !n.is_empty() && !self.console.events) {
            self.say(&format!("microphone: {name}"));
        }
        let (chunker, shared, end) = (rec.chunker.clone(), rec.shared.clone(), self.control.end.clone());
        *lock(&self.control.salvage) = Some(Box::new(move || {
            lock(&chunker).flush();
            let _ = save_end(&shared, started, &end);
        }));
        self.console.event(json!({"event": "started", "id": rec.meeting.id, "microphone": mic_name}));
    }

    /// Until told to stop, or the capture ends by itself: then why it did.
    fn watch_recording(&self, rec: &Recording, started: Instant, alerts: &mut RecordingAlerts) -> Option<String> {
        let (mut next_status, mut next_save) = (started + self.status_every, started + self.checkpoint_every);
        while !self.control.stopped() {
            self.control.wait(self.tick);
            if self.console.events {
                let level = f64::from(std::mem::take(&mut *lock(&rec.level)));
                self.console.event(json!({"event": "level", "level": (level * 1e4).round_ties_even() / 1e4}));
            }
            let health = rec.capture.health();
            if let Some(error) = health.error.as_deref().filter(|e| !e.is_empty()) {
                self.warn(&format!("capture stopped: {error}; finishing with what was recorded"));
                return Some(error.to_owned());
            }
            let now = Instant::now();
            for warning in alerts.of_health(&health, now) {
                self.warn(&warning);
            }
            if now >= next_save {
                let snapshot = lock(&rec.chunker).snapshot();
                if let Some(chunk) = snapshot {
                    rec.pipe.checkpoint(chunk);
                }
                next_save = now + self.checkpoint_every;
            }
            if now >= next_status {
                self.show_status(rec, (started, now), &health, alerts);
                next_status = now + self.status_every; // not one for each that a stall made us miss
            }
        }
        None
    }

    fn show_status(&self, rec: &Recording, span: Span, health: &Health, alerts: &mut RecordingAlerts) {
        let mut st = rec.pipe.status();
        let (chunker_errors, chunker_error, skew_dropped) = {
            let chunker = lock(&rec.chunker);
            (chunker.errors, chunker.last_error.clone(), chunker.skew_dropped)
        };
        for warning in alerts.of_chunks((st.errors, st.error.as_deref()), (chunker_errors, chunker_error.as_deref())) {
            self.warn(&warning);
        }
        st.error = st.error.or(chunker_error);
        if !self.console.events {
            return self.console.status(&status_line(&st, span, health, skew_dropped));
        }
        let elapsed = span.1.saturating_duration_since(span.0).as_secs_f64();
        let warning = bar_problems(&st, span, health, skew_dropped).join(" · ");
        self.console.event(json!({
            "event": "status", "elapsed_s": (elapsed * 10.0).round_ties_even() / 10.0,
            "done": st.done, "pending": st.pending, "failed": st.failed, "lost": st.lost,
            "excerpt": st.excerpt, "warning": (!warning.is_empty()).then_some(warning),
        }));
    }

    /// Close the devices. `known`: the error that has been told.
    fn close(&self, capture: &mut dyn Capture, known: Option<&str>) {
        capture.stop();
        let error = capture.health().error.filter(|e| !e.is_empty());
        if let Some(error) = error.filter(|e| known != Some(e)) {
            self.warn(&format!("warning: {error}"));
        }
    }

    /// Delete the recording instead of finishing it: the exit code.
    fn discard(&self, rec: &mut Recording, capture_error: Option<&str>) -> i32 {
        lock(&self.control.salvage).take();
        if let Err(e) = guarded(|| self.close(rec.capture.as_mut(), capture_error)) {
            self.warn(&format!("warning: panic: {e}"));
        }
        rec.pipe.abandon();
        self.sound(rec, Sound::Stop);
        *lock(&self.control.meeting) = None;
        if let Err(e) = store::delete(&rec.meeting) {
            self.fail(&format!("could not delete the discarded meeting: {e}"));
            return 1;
        }
        self.console.event(json!({"event": "discarded"}));
        0
    }

    /// Get everything on disk and transcribed. A failing step must not skip the rest: keep what was
    /// recorded. The end is saved before the wait for the last transcriptions.
    fn save_recording(&self, rec: &mut Recording, started: Instant, capture_error: Option<&str>) {
        let warn_panic = |e| self.warn(&format!("warning: panic: {e}"));
        guarded(|| self.close(rec.capture.as_mut(), capture_error)).unwrap_or_else(warn_panic);
        guarded(|| lock(&rec.chunker).flush()).unwrap_or_else(warn_panic);
        match guarded(|| save_end(&rec.shared, started, &self.control.end)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => self.warn(&format!("warning: could not save meta.json: {e}")),
            Err(e) => warn_panic(e),
        }
        guarded(|| {
            // All is on disk: quitting during the wait must not move the end of the meeting.
            lock(&self.control.salvage).take();
            rec.pipe.join();
        })
        .unwrap_or_else(warn_panic);
        self.sound(rec, Sound::Stop);
        if self.console.inplace() {
            self.say(""); // end the in-place status line
        }
    }

    /// Say what went wrong with the chunks. Whether the audio of any is lost.
    fn report_losses(&self, rec: &Recording, model: &str) -> bool {
        let status = rec.pipe.status();
        if status.keyterms_refused {
            self.warn(&format!("{model} {KEYTERMS_REFUSED}"));
        }
        let lost = status.lost > 0;
        let refused = lock(&rec.chunker).last_error.clone();
        if let Some(e) = refused.or(status.lost_error) {
            // With one lost the meeting counts as failed, see `finish`.
            let level = if lost { Error } else { Warning };
            self.console.report(level, &format!("warning: a chunk could not be saved ({e})"));
        }
        lost
    }

    /// Finalize what was recorded, if anything was.
    fn finish(&self, rec: &Recording, options: &FinalizeOptions, lost: bool) -> (i32, Option<Meeting>) {
        let mut meeting = lock(&rec.shared).clone();
        if meeting.chunks.is_empty() {
            self.remove_empty(&meeting);
            self.fail("nothing was recorded; removed the empty meeting");
            return (1, None);
        }
        let report = &mut |level, m: &str| self.console.report(level, m);
        let rc = guarded(|| finalize_reporting(&mut meeting, options, &self.remote, report));
        let mut rc = rc.unwrap_or_else(|e| {
            self.fail(&format!(
                "warning: panic: {e}; the audio is kept, `whisperer meetings finalize {}` tries again",
                meeting.id
            ));
            // What finalize had not saved yet is not to be trusted.
            meeting = lock(&rec.shared).clone();
            1
        });
        if lost && rc == 0 {
            rc = 1; // a chunk's final audio never reached disk: never report success
        }
        // Finished: quitting during the questions has nothing to say about it.
        *lock(&self.control.meeting) = None;
        (rc, Some(meeting))
    }

    /// Ask for a name (default: the list's automatic name); save it as the title if typed.
    fn name(&mut self, meeting: &Meeting, default: String) -> String {
        let answer = match &mut self.ask {
            Some(ask) if !self.control.gone() && !self.control.terminated() => {
                ask(&format!("Name [{default}]: ")).unwrap_or_default()
            }
            _ => String::new(),
        };
        let answer = answer.trim();
        if answer.is_empty() {
            return default;
        }
        // Another process may have changed it while we waited.
        let saved = match store::acquire(meeting) {
            Ok(Some(_held)) => store::load_meta(&meeting.path).and_then(|mut m| {
                m.title = Some(answer.to_owned());
                store::save_meta(&m)
            }),
            Ok(None) => Err(io::Error::other("the meeting is being processed by another whisperer")),
            Err(e) => Err(e),
        };
        if let Err(e) = saved {
            self.warn(&format!("warning: could not save the name: {e}"));
        }
        answer.to_owned()
    }

    /// Never labelled by itself: only the user can say which voice is theirs.
    fn ask_you(&mut self, meeting: Meeting) {
        let choices = on_mic(&meeting);
        let unanswerable = self.ask.is_none() || self.control.gone() || self.control.terminated();
        if meeting.you.is_some() || choices.is_empty() || unanswerable {
            return;
        }
        for (who, quote) in choices {
            self.say(&format!("  {who}: {quote}"));
        }
        let Some(ask) = &mut self.ask else { return };
        let answer = ask("Which speaker is you? Number, or Enter to skip: ").unwrap_or_default();
        if answer.trim().is_empty() {
            return;
        }
        let Ok(Some(_held)) = store::acquire(&meeting) else {
            self.say("not labelled: the meeting is being processed by another whisperer");
            return;
        };
        // Read again: another process may have changed it while we waited.
        let Ok(mut meeting) = store::load_meta(&meeting.path) else { return };
        let console = self.console.clone();
        let out = &mut |m: &str| console.say(m);
        let chosen: Vec<String> = words(&answer).map(str::to_owned).collect();
        if !set_you(&mut meeting, &chosen, out) || meeting.you.as_ref().is_none_or(Vec::is_empty) {
            return;
        }
        // The summary was written without knowing who "You" is.
        let Some(cfg) = self.settings() else { return };
        match std::fs::read_to_string(meeting.transcript_path()) {
            Ok(transcript) => {
                let report = &mut |level, m: &str| console.report(level, m);
                summarize_into(&mut meeting, &transcript, &cfg.options, self.remote.as_ref(), report);
                save_meta(&meeting, report);
            }
            Err(e) => out(&format!("warning: could not read transcript.md: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use clap::Parser;

    use super::*;
    use crate::audio;
    use crate::config::Value as Setting;
    use crate::meeting::capture::tests::Fake as FakeMac;
    use crate::meeting::capture::{ChannelHealth, Health};
    use crate::meeting::chunker::{Channel, Chunk};
    use crate::openrouter::{ApiError, ChatRequest, Diarized, Segment, Usage};

    // ------------------------------------------------------------ fakes

    #[derive(Default)]
    struct Fake {
        /// Uploads of single chunks.
        chunks: Mutex<Vec<DiarizeRequest>>,
        chats: Mutex<Vec<ChatRequest>>,
        /// Every roll call succeeds, hearing one voice.
        one_voice: bool,
        refuse_keyterms: bool,
        summary_fails: bool,
        /// Instead of the usual answers.
        merge_reply: Option<String>,
        clean_reply: Option<String>,
        on_summary: Mutex<Option<Box<dyn FnMut() + Send>>>,
        /// While a chunk is being transcribed.
        on_chunk: Mutex<Option<Box<dyn FnMut() + Send>>>,
    }

    fn usage(cost: f64) -> Usage {
        Usage::from_iter([("cost".to_string(), json!(cost))])
    }

    fn segment(start: f64, end: f64, speaker: i64, text: &str) -> Segment {
        Segment { start, end, speaker, text: text.into() }
    }

    impl Remote for Fake {
        fn transcribe_diarized(&self, audio: &[u8], req: &DiarizeRequest) -> Result<Diarized, ApiError> {
            let (samples, _) = audio::decode_flac(audio).unwrap();
            // The test meetings' chunks are a second long; a roll call strings clips together.
            if samples.len() > 16000 {
                if !self.one_voice {
                    return Err(ApiError::new("no roll call in this test"));
                }
                let all = segment(0.0, samples.len() as f64 / 16000.0, 0, "hm");
                return Ok(Diarized { segments: vec![all], usage: usage(0.004), keyterms_dropped: false });
            }
            self.chunks.lock().unwrap().push(req.clone());
            if let Some(hook) = self.on_chunk.lock().unwrap().as_mut() {
                hook();
            }
            Ok(Diarized {
                segments: vec![segment(0.0, 1.0, 0, "hello there")],
                usage: usage(0.01),
                keyterms_dropped: self.refuse_keyterms && !req.keyterms.is_empty(),
            })
        }

        fn chat(&self, req: &ChatRequest) -> Result<(String, Usage), ApiError> {
            self.chats.lock().unwrap().push(req.clone());
            if req.system.contains("clean up a raw meeting transcript") {
                let body = req.user.split_once("<transcript>\n").unwrap().1.split_once("\n</transcript>").unwrap().0;
                let cleaned = format!("<clean>{}</clean>", body.replace("hello there", "Hello there."));
                return Ok((self.clean_reply.clone().unwrap_or(cleaned), usage(0.003)));
            }
            if req.system.contains("mapping") {
                let reply = self.merge_reply.clone().unwrap_or(r#"{"mapping": {"c1:0": "G1"}}"#.into());
                return Ok((reply, usage(0.001)));
            }
            if let Some(hook) = self.on_summary.lock().unwrap().as_mut() {
                hook();
            }
            if self.summary_fails {
                return Err(ApiError::http(500, "HTTP 500"));
            }
            Ok(("# Budget and hiring\n\n## Summary\nok\n".into(), usage(0.002)))
        }
    }

    type Script = Box<dyn FnMut(&Control) -> Health + Send>;

    /// Delivers `Setup::audio` when started; the script then runs once per look at its health.
    struct FakeCapture {
        on_buffer: OnBuffer,
        /// Shared with the rig, since `health` takes &self.
        script: Arc<Mutex<Script>>,
        control: Arc<Control>,
        setup: Setup,
        stopped: bool,
    }

    impl Capture for FakeCapture {
        fn start(&mut self) -> Result<Option<String>, String> {
            if let Some(e) = &self.setup.fail_start {
                return Err(e.clone());
            }
            for i in 0..self.setup.audio {
                (self.on_buffer)(Channel::System, &[0.1; 16000], i as f64);
            }
            Ok(self.setup.fallback.take())
        }
        fn stop(&mut self) {
            assert!(!self.setup.panic_on_stop, "stream already gone");
            std::thread::sleep(self.setup.stop_takes);
            self.stopped = true;
        }
        fn health(&self) -> Health {
            if self.stopped {
                return Health { error: self.setup.error_after_stop.clone(), ..Health::default() };
            }
            (lock(&self.script))(&self.control)
        }
        fn microphone(&self) -> Option<String> {
            self.setup.opened.clone()
        }
    }

    #[derive(Clone)]
    struct Setup {
        /// Seconds.
        audio: usize,
        fail_start: Option<String>,
        fallback: Option<String>,
        /// The microphone the capture says it opened.
        opened: Option<String>,
        panic_on_stop: bool,
        stop_takes: Duration,
        error_after_stop: Option<String>,
    }

    struct Rig {
        dir: tempfile::TempDir,
        config: Config,
        text: Arc<Mutex<String>>,
        control: Arc<Control>,
        setup: Setup,
        /// The microphones captures were opened with.
        mics: Arc<Mutex<Vec<Option<String>>>>,
        played: Arc<Mutex<Vec<Sound>>>,
        asked: Arc<Mutex<Vec<String>>>,
    }

    fn stop_at_once() -> Script {
        Box::new(|control| {
            control.stop();
            Health::default()
        })
    }

    fn device(id: u32, name: &str, uid: &str, is_default: bool) -> InputDevice {
        InputDevice { id, name: name.into(), channels: 1, is_default, uid: uid.into() }
    }

    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = Config::for_test(dir.path());
            Rig {
                dir,
                config,
                text: Default::default(),
                control: Default::default(),
                setup: Setup {
                    audio: 1,
                    fail_start: None,
                    fallback: None,
                    opened: None,
                    panic_on_stop: false,
                    stop_takes: Duration::ZERO,
                    error_after_stop: None,
                },
                mics: Default::default(),
                played: Default::default(),
                asked: Default::default(),
            }
        }

        fn console(&self, tty: bool, events: bool) -> Arc<Console> {
            let text = self.text.clone();
            Arc::new(Console::new(Box::new(move |s| lock(&text).push_str(s)), tty, events, self.control.clone()))
        }

        fn runner_with(&self, fake: Arc<Fake>, events: bool, script: Script) -> Runner<'_> {
            let script = Arc::new(Mutex::new(script));
            let (setup, control, mics) = (self.setup.clone(), self.control.clone(), self.mics.clone());
            let played = self.played.clone();
            Runner {
                config: &self.config,
                remote: fake,
                console: self.console(false, events),
                control: self.control.clone(),
                key: Box::new(|| Some("k".into())),
                ask: None,
                capture: Box::new(move |on_buffer, mic| {
                    lock(&mics).push(mic);
                    Box::new(FakeCapture {
                        on_buffer,
                        script: script.clone(),
                        control: control.clone(),
                        setup: setup.clone(),
                        stopped: false,
                    })
                }),
                available: || true,
                granted: Box::new(|_| true),
                request: Box::new(|_| {}),
                host: || "iTerm",
                model_problem: Box::new(|_, _| None),
                summary_warning: Box::new(|_, _| None),
                inputs: Box::new(|| {
                    vec![
                        device(1, "MacBook Air Microphone", "uid-built-in", false),
                        device(2, "AirPods", "uid-airpods", true),
                    ]
                }),
                play: Box::new(move |s| lock(&played).push(s)),
                tick: Duration::from_millis(1),
                status_every: Duration::ZERO,
                checkpoint_every: CHECKPOINT_EVERY,
            }
        }

        fn runner(&self, fake: &Arc<Fake>) -> Runner<'_> {
            self.runner_with(fake.clone(), false, stop_at_once())
        }

        /// Answers to questions, in order; then end of input.
        fn answering(&self, runner: &mut Runner<'_>, answers: &[&str]) {
            let mut answers: VecDeque<String> = answers.iter().map(|a| a.to_string()).collect();
            let asked = self.asked.clone();
            runner.ask = Some(Box::new(move |q| {
                lock(&asked).push(q.to_string());
                answers.pop_front()
            }));
        }

        fn text(&self) -> String {
            lock(&self.text).clone()
        }

        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *lock(&self.text)).lines().map(str::to_owned).collect()
        }

        fn only(&self) -> Meeting {
            let mut found = self.all();
            assert_eq!(found.len(), 1, "{}", self.text());
            found.remove(0)
        }

        fn all(&self) -> Vec<Meeting> {
            store::list_meetings(&self.config.paths)
        }

        fn set(&self, key: &str, value: Setting) {
            self.config.set_value(key, Some(&value)).unwrap();
        }

        /// A meetings action without terminal.
        fn act(&self, fake: &Arc<Fake>, action: Action) -> i32 {
            self.runner(fake).meetings(action)
        }

        fn new_meeting(&self, started: NaiveDateTime, title: Option<&str>) -> Meeting {
            store::create(&self.config.paths, started, title, "m", "s").unwrap()
        }
    }

    fn when() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 21).unwrap().and_hms_opt(10, 0, 0).unwrap()
    }

    fn n(n: &str) -> Option<String> {
        Some(n.into())
    }

    fn save_chunk(m: &mut Meeting, index: i64, offset_s: f64, status: ChunkStatus) {
        let shared = Mutex::new(m.clone());
        let chunk = Chunk { index, offset_s, samples: vec![0.1; 16000], sample_rate: 16000, levels: None };
        store::save_chunk(&shared, &chunk, status).unwrap();
        *m = shared.into_inner().unwrap();
    }

    fn done(m: &mut Meeting, index: usize, segments: Vec<Segment>) {
        m.chunks[index].status = ChunkStatus::Done;
        m.chunks[index].error = None;
        m.chunks[index].segments = segments;
    }

    /// chunk 1 done (with segments), chunk 2 failed with audio, chunk 3 pending with no part.
    fn crashed(rig: &Rig) -> Meeting {
        let mut m = rig.new_meeting(when(), None);
        for i in 1..=3 {
            save_chunk(&mut m, i, (i - 1) as f64 * 10.0, ChunkStatus::Pending);
        }
        std::fs::remove_file(m.chunk_path(3)).unwrap();
        done(&mut m, 0, vec![segment(0.0, 1.0, 0, "first chunk")]);
        m.chunks[1].status = ChunkStatus::Failed;
        m.chunks[1].error = Some("HTTP 402".into());
        store::save_meta(&m).unwrap();
        store::load_meta(&m.path).unwrap()
    }

    fn all_done(rig: &Rig) -> Meeting {
        let mut m = crashed(rig);
        done(&mut m, 1, vec![segment(0.0, 1.0, 0, "hello there")]);
        done(&mut m, 2, vec![segment(0.0, 1.0, 0, "hello there")]);
        store::save_meta(&m).unwrap();
        m
    }

    fn options() -> FinalizeOptions {
        FinalizeOptions {
            model: "m".into(),
            data_policy: "zdr".into(),
            language: None,
            keyterms: vec![],
            summary_model: "s".into(),
            summary_instructions: None,
            cleanup_model: None,
            cleanup_instructions: None,
            cleanup_reasoning: "auto".into(),
            cleanup_routing: "auto".into(),
        }
    }

    fn finalized(meeting: &mut Meeting, options: &FinalizeOptions, fake: &Arc<Fake>) -> (i32, Vec<String>) {
        let remote: Arc<dyn Remote> = fake.clone();
        let mut said = vec![];
        let rc = finalize(meeting, options, &remote, &mut |m| said.push(m.to_string()));
        (rc, said)
    }

    fn read(path: std::path::PathBuf) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    // ------------------------------------------------------------ start

    #[test]
    fn a_meeting_is_recorded_transcribed_and_saved() {
        let rig = Rig::new();
        let fake = Arc::new(Fake::default());
        let mut polls = 0;
        let script: Script = Box::new(move |control| {
            polls += 1;
            if polls == 3 {
                control.stop();
            }
            Health::default()
        });
        assert_eq!(rig.runner_with(fake, false, script).start(Some("Sync"), None), 0, "{}", rig.text());
        let m = rig.only();
        assert_eq!((m.title.as_deref(), m.summary_status.as_deref()), (Some("Sync"), Some("ok")));
        assert!(m.ended.is_some());
        assert!(m.duration_s >= 1.0, "from its first buffer, not from when all devices were open");
        assert!(read(m.transcript_path()).contains("Hello there."));
        assert_eq!(m.cleanup_status.as_deref(), Some("ok"));
        assert!(read(m.summary_path()).starts_with("## Summary"));
        assert_eq!(m.speakers, [("c1:0".to_string(), "Speaker 1".to_string())]);
        assert!((m.cost_summary - 0.002).abs() < 1e-9 && m.cost_stt == 0.01);
        let text = rig.text();
        assert!(text.contains("microphone: AirPods\n") && text.contains("recording 0:01 · chunks "), "{text}");
        assert!(text.ends_with(&format!("saved as meeting 1: Sync (saved to {})\n", m.path.display())), "{text}");
        assert_eq!(*lock(&rig.played), [Sound::Start, Sound::Stop]);
    }

    #[test]
    fn start_refuses_before_anything_is_created() {
        type Change = fn(&mut Runner<'_>);
        let cases: [(Change, &str); 5] = [
            (|r| r.available = || false, "meetings need macOS 15 or newer"),
            (
                |r| r.granted = Box::new(|p| p != Permission::ScreenRecording),
                "iTerm needs Screen & System Audio Recording (meeting recording): System Settings → Privacy & \
                 Security → Screen & System Audio Recording (or System Audio Recording Only), then run `whisperer \
                 meetings start` again (restart the terminal if it keeps failing)",
            ),
            (|r| r.granted = Box::new(|p| p != Permission::Microphone), "iTerm needs Microphone (recording): "),
            (|r| r.key = Box::new(|| None), "no OpenRouter API key: run `whisperer key set`"),
            (|r| r.model_problem = Box::new(|_, _| Some("no ZDR endpoint diarizes".into())), "no ZDR endpoint"),
        ];
        for (change, message) in cases {
            let rig = Rig::new();
            let requested = Arc::new(Mutex::new(vec![]));
            let mut runner = rig.runner(&Arc::default());
            let log = requested.clone();
            runner.request = Box::new(move |p| lock(&log).push(p));
            change(&mut runner);
            assert_eq!(runner.start(None, None), 1);
            assert!(rig.text().starts_with(message), "{}", rig.text());
            assert!(rig.all().is_empty() && lock(&rig.mics).is_empty());
            assert_eq!(!lock(&requested).is_empty(), message.starts_with("iTerm"));
        }
    }

    #[test]
    fn a_summary_model_without_zdr_only_warns() {
        let rig = Rig::new();
        let mut runner = rig.runner(&Arc::default());
        runner.summary_warning = Box::new(|_, _| Some("warning: no ZDR for summary".into()));
        assert_eq!(runner.start(None, None), 0);
        assert!(rig.text().starts_with("warning: no ZDR for summary\n"));
    }

    #[test]
    fn one_meeting_at_a_time() {
        let rig = Rig::new();
        let held = instance_lock(&rig.config, "meeting.lock").unwrap();
        assert_eq!(rig.runner(&Arc::default()).start(None, None), 1);
        assert_eq!(rig.text(), "another meeting is already running\n");
        assert!(rig.all().is_empty());
        drop(held);
    }

    /// A runner that notes which models it looks up.
    fn noting_lookups<'a>(rig: &'a Rig, events: bool) -> (Runner<'a>, Arc<Mutex<Vec<&'static str>>>) {
        let looked = Arc::new(Mutex::new(vec![]));
        let mut runner = rig.runner_with(Arc::default(), events, stop_at_once());
        let (meeting, summary) = (looked.clone(), looked.clone());
        runner.model_problem = Box::new(move |_, _| {
            lock(&meeting).push("meeting");
            None
        });
        runner.summary_warning = Box::new(move |_, _| {
            lock(&summary).push("summary");
            None
        });
        (runner, looked)
    }

    #[test]
    fn models_are_only_looked_up_for_a_meeting_that_can_start() {
        let rig = Rig::new();
        let held = instance_lock(&rig.config, "meeting.lock").unwrap();
        let (mut runner, looked) = noting_lookups(&rig, false);
        assert_eq!(runner.start(None, None), 1);
        assert_eq!((rig.take(), lock(&looked).len()), (vec!["another meeting is already running".into()], 0));
        drop(held);
        assert_eq!(runner.start(None, None), 0);
        assert_eq!(*lock(&looked), ["meeting", "summary"]);

        let stopped = r#"{"event":"cancelled"}"#;
        type Ask = fn(&Control);
        for (ask, rc, said) in
            [(Control::stop as Ask, 1, stopped), (Control::discard as Ask, 0, r#"{"event":"discarded"}"#)]
        {
            let rig = Rig::new();
            ask(&rig.control);
            let (mut runner, looked) = noting_lookups(&rig, true);
            assert_eq!(runner.start(None, None), rc);
            assert_eq!((rig.take(), lock(&looked).len()), (vec![said.to_string()], 0));

            // While the first one is looked up, whatever comes of that.
            let rig = Rig::new();
            let (mut runner, looked) = noting_lookups(&rig, true);
            let control = rig.control.clone();
            runner.model_problem = Box::new(move |_, _| {
                ask(&control);
                Some("no ZDR endpoint".into())
            });
            assert_eq!(runner.start(None, None), rc);
            assert_eq!((rig.take(), lock(&looked).len()), (vec![said.to_string()], 0));
            assert!(rig.all().is_empty() && lock(&rig.mics).is_empty());
        }
    }

    #[test]
    fn permissions_are_only_checked_for_a_meeting_that_can_start() {
        let rig = Rig::new();
        let refusing = || {
            let checked = Arc::new(Mutex::new(vec![]));
            let (granted, requested) = (checked.clone(), checked.clone());
            let mut runner = rig.runner(&Arc::default());
            runner.granted = Box::new(move |_| {
                lock(&granted).push("checked");
                false
            });
            runner.request = Box::new(move |_| lock(&requested).push("requested"));
            (runner, checked)
        };
        let held = instance_lock(&rig.config, "meeting.lock").unwrap();
        let (mut runner, checked) = refusing();
        assert_eq!(runner.start(None, None), 1);
        assert_eq!((rig.take(), lock(&checked).len()), (vec!["another meeting is already running".into()], 0));
        drop(held);

        assert_eq!(runner.start(None, None), 1);
        assert_eq!(*lock(&checked), ["checked", "requested"]);
        rig.take();

        // Called off while they are checked: System Settings stays closed.
        let control = rig.control.clone();
        let (mut runner, checked) = refusing();
        runner.granted = Box::new(move |_| {
            control.stop();
            false
        });
        assert_eq!(runner.start(None, None), 1);
        assert_eq!((rig.take(), lock(&checked).len()), (vec!["stopped before recording started".into()], 0));

        let (mut runner, checked) = refusing(); // and before
        assert_eq!(runner.start(None, None), 1);
        assert_eq!((rig.take(), lock(&checked).len()), (vec!["stopped before recording started".into()], 0));
    }

    #[test]
    fn a_meeting_called_off_during_the_summary_check_says_nothing_about_it() {
        let rig = Rig::new();
        let mut runner = rig.runner_with(Arc::default(), true, stop_at_once());
        let control = rig.control.clone();
        runner.summary_warning = Box::new(move |_, _| {
            control.stop();
            Some("no ZDR for the summary".into())
        });
        assert_eq!(runner.start(None, None), 1);
        assert_eq!(rig.take(), [r#"{"event":"cancelled"}"#]);
    }

    #[test]
    fn nothing_is_kept_when_nothing_was_recorded() {
        let mut rig = Rig::new();
        rig.setup.fail_start = Some("denied".into());
        assert_eq!(rig.runner(&Arc::default()).start(None, None), 1);
        assert!(rig.text().contains("could not start capturing: denied\n"));
        assert!(rig.all().is_empty());
        assert_eq!(*lock(&rig.played), [Sound::Error]); // no start chime before capture starts
        assert_eq!(rig.control.abandon(&rig.config.paths), "stopped");

        let mut rig = Rig::new();
        rig.setup.audio = 0;
        assert_eq!(rig.runner(&Arc::default()).start(None, None), 1);
        assert!(rig.text().ends_with("nothing was recorded; removed the empty meeting\n"));
        assert!(rig.all().is_empty());

        let rig = Rig::new(); // Ctrl-C during the checks
        rig.control.signal(libc::SIGINT);
        assert_eq!(rig.runner(&Arc::default()).start(None, None), 1);
        assert_eq!(rig.take(), ["stopped before recording started"]);
        assert!(rig.all().is_empty());
    }

    #[test]
    fn a_dead_stream_or_a_failing_step_does_not_lose_the_meeting() {
        let mut rig = Rig::new();
        rig.setup.panic_on_stop = true;
        let script: Script =
            Box::new(|_| Health { error: Some("display was disconnected".into()), ..Health::default() });
        assert_eq!(rig.runner_with(Arc::default(), false, script).start(None, None), 0, "{}", rig.text());
        let text = rig.text();
        assert!(text.contains("capture stopped: display was disconnected; finishing with what was recorded\n"));
        assert!(text.contains("warning: panic: stream already gone\n"));
        let m = rig.only();
        assert!(m.ended.is_some() && m.summary_status.as_deref() == Some("ok"));
    }

    #[test]
    fn devices_that_do_not_close_are_told_once() {
        let late = "CoreAudio didn't close the microphone in time";
        let discard: Script = Box::new(|control| {
            control.discard();
            Health::default()
        });
        let failed: Script = Box::new(move |_| Health { error: Some(late.into()), ..Health::default() });
        for (script, own_line) in [(stop_at_once(), 1), (discard, 1), (failed, 0)] {
            let mut rig = Rig::new();
            rig.setup.error_after_stop = Some(late.into());
            assert_eq!(rig.runner_with(Arc::default(), true, script).start(None, None), 0);
            assert_eq!(rig.text().matches(late).count(), 1, "{}", rig.text());
            assert_eq!(said(&rig, "warning").iter().filter(|m| *m == late).count(), own_line);
        }
    }

    #[test]
    fn the_meeting_ends_when_the_recording_does_not_when_the_devices_are_closed() {
        let failed: Script = Box::new(|_| Health { error: Some("gone".into()), ..Health::default() });
        for script in [stop_at_once(), failed] {
            let mut rig = Rig::new();
            rig.setup.stop_takes = Duration::from_millis(300);
            let began = Instant::now();
            assert_eq!(rig.runner_with(Arc::default(), false, script).start(None, None), 0);
            let others = (began.elapsed() - rig.setup.stop_takes).as_secs_f64();
            let m = rig.only();
            // The one second of audio came at once, and counts from its first sample.
            assert!((1.0..=1.0 + others).contains(&m.duration_s), "{} {others}", m.duration_s);
            let parse = |t: &str| NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f").unwrap();
            let end = DateTime::<Local>::from(rig.control.end.wall().unwrap()).naive_local();
            let off = parse(m.ended.as_deref().unwrap()) - end;
            assert!(off.abs() < TimeDelta::milliseconds(1), "{off}");
            assert!(now() - end >= TimeDelta::milliseconds(290));
        }
    }

    #[test]
    fn a_panic_while_recording_or_finalizing_keeps_the_audio() {
        let rig = Rig::new();
        let script: Script = Box::new(|_| panic!("health broke"));
        assert_eq!(rig.runner_with(Arc::default(), false, script).start(None, None), 0);
        assert!(rig.text().contains("warning: panic: health broke"));
        assert_eq!(rig.only().summary_status.as_deref(), Some("ok"));

        let rig = Rig::new();
        let fake = Arc::new(Fake::default());
        *lock(&fake.on_summary) = Some(Box::new(|| panic!("summary broke")));
        assert_eq!(rig.runner(&fake).start(None, None), 1);
        assert!(rig.text().contains("warning: panic: summary broke; the audio is kept"), "{}", rig.text());
        let m = rig.only();
        assert!(m.ended.is_some() && m.chunks[0].status == ChunkStatus::Done && m.chunk_path(1).exists());
    }

    #[test]
    fn quitting_at_once_saves_the_open_chunk_and_says_where() {
        let rig = Rig::new();
        let paths = rig.config.paths.clone();
        let seen = Arc::new(Mutex::new(None));
        let kept = seen.clone();
        let script: Script = Box::new(move |control| {
            assert_eq!(control.signal(libc::SIGINT), Act::SayFinishing);
            assert_eq!(control.signal(libc::SIGINT), Act::Quit);
            let message = control.abandon(&paths);
            let m = store::list_meetings(&paths).remove(0);
            *lock(&kept) = Some((message, m));
            Health::default()
        });
        rig.runner_with(Arc::default(), false, script).start(None, None);
        let (message, m) = lock(&seen).take().unwrap();
        assert_eq!(
            message,
            format!("stopped; audio kept in {}, run `whisperer meetings finalize 1`", m.path.display())
        );
        // What was on disk at the moment of quitting, before the recorder went on in this test.
        assert!(m.ended.is_some() && m.chunks.len() == 1 && m.chunk_path(1).exists());
    }

    #[test]
    fn quitting_at_once_leaves_no_empty_meeting() {
        let mut rig = Rig::new();
        rig.setup.audio = 0;
        let paths = rig.config.paths.clone();
        let script: Script = Box::new(move |control| {
            control.signal(libc::SIGINT);
            assert_eq!(control.abandon(&paths), "stopped; nothing was recorded");
            assert!(store::list_meetings(&paths).is_empty());
            Health::default()
        });
        rig.runner_with(Arc::default(), false, script).start(None, None);
    }

    #[test]
    fn quitting_during_the_last_transcription_keeps_the_end_of_the_meeting() {
        let rig = Rig::new();
        let fake = Arc::new(Fake::default());
        let (control, paths) = (rig.control.clone(), rig.config.paths.clone());
        let seen = Arc::new(Mutex::new(None));
        let kept = seen.clone();
        *lock(&fake.on_chunk) = Some(Box::new(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while lock(&control.salvage).is_some() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            let cleared = lock(&control.salvage).is_none();
            let meta = || store::list_meetings(&paths).remove(0);
            let before = meta();
            assert_eq!(control.signal(libc::SIGINT), Act::Quit);
            let message = control.abandon(&paths);
            *lock(&kept) = Some((cleared, message, before, meta()));
        }));
        assert_eq!(rig.runner(&fake).start(None, None), 0, "{}", rig.text());
        let (cleared, message, before, after) = lock(&seen).take().expect("no panic in the hook");
        assert!(cleared && before.ended.is_some());
        assert_eq!(before, after);
        assert!(message.starts_with("stopped; audio kept in "), "{message}");
        // Once finished, there is nothing left to give up.
        assert!(lock(&rig.control.meeting).is_none());
        assert_eq!(rig.control.abandon(&rig.config.paths), "stopped");
        assert_eq!(rig.only().summary_status.as_deref(), Some("ok"));
    }

    #[test]
    fn nothing_recorded_after_the_request_to_stop_is_kept_even_during_startup() {
        let asks: [fn(&Arc<Control>) -> Act; 5] = [
            |c| {
                c.stop();
                Act::Nothing
            },
            |c| c.signal(libc::SIGINT),
            |c| c.signal(libc::SIGTERM),
            |c| c.signal(libc::SIGHUP),
            |c| follow_lifeline(&b"stop\n"[..], c),
        ];
        for (n, ask) in asks.into_iter().enumerate() {
            for before in [0, 8000] {
                let (rig, fake) = (Rig::new(), Arc::new(Fake::default()));
                let mut runner = rig.runner(&fake);
                let control = rig.control.clone();
                runner.capture = Box::new(move |on_buffer, mic| {
                    let theirs = control.clone();
                    let mac = FakeMac::asked_while_opening(before, move || {
                        ask(&theirs);
                    });
                    Box::new(LiveCapture::with(mac, on_buffer, mic, control.end.clone()))
                });
                runner.start(None, None);
                let kept: Vec<f64> = rig.all().iter().flat_map(|m| &m.chunks).map(|c| c.duration_s).collect();
                let expected = if before > 0 { vec![0.5] } else { vec![] };
                assert_eq!((&kept, lock(&fake.chunks).len()), (&expected, expected.len()), "{n}: {}", rig.text());
            }
        }
    }

    #[test]
    fn a_stall_is_not_followed_by_a_burst_of_status_lines() {
        let rig = Rig::new();
        let mut look = 0;
        let script: Script = Box::new(move |control| {
            look += 1;
            if look == 8 {
                control.stop();
            }
            Health::default()
        });
        let mut runner = rig.runner_with(Arc::default(), false, script);
        // The recording began with the first sample of the second of audio delivered at once, so at the
        // first look ten lines have been missed: enough for one at each look, if they were made up for.
        runner.status_every = Duration::from_millis(100);
        let began = Instant::now();
        assert_eq!(runner.start(None, None), 0);
        let due = began.elapsed().as_millis() as usize / 100; // on a slow machine
        let lines = rig.text().matches("recording 0:0").count();
        assert!((1..=1 + due).contains(&lines), "{due}: {}", rig.text());
    }

    #[test]
    fn a_recording_without_any_app_audio_names_the_permission_at_once_and_at_the_end() {
        let advice = "If iTerm is on there, remove it with − and add it again.";
        let pane = "macOS kept it from iTerm: System Settings → Privacy & Security → Screen & System Audio Recording \
                    (or System Audio Recording Only).";
        // Whether it is deaf at each look; the last one is when the recording ends.
        for (looks, events, said) in [
            (vec![false, true, true, true], false, 2),
            (vec![false, true, true, true], true, 2),
            (vec![true, false, false], false, 1), // it was only late
            (vec![false, false], false, 0),
        ] {
            let rig = Rig::new();
            let mut left = looks.clone().into_iter();
            let script: Script = Box::new(move |control| {
                let deaf = left.next().unwrap();
                if left.len() == 0 {
                    control.stop();
                }
                Health { deaf, ..Health::default() }
            });
            assert_eq!(rig.runner_with(Arc::default(), events, script).start(None, None), 0);
            let text = rig.text();
            assert_eq!((text.matches(advice).count(), text.matches(pane).count()), (said, said), "{looks:?}: {text}");
            if said == 2 {
                let (first, last) = (text.find(advice).unwrap(), text.rfind(advice).unwrap());
                let silent = text.find(if events { "apps silent" } else { "apps are silent (check" }).unwrap();
                assert!(first < silent && silent < last, "{text}");
            }
        }
    }

    #[test]
    fn the_open_chunk_is_saved_while_recording() {
        let rig = Rig::new();
        let paths = rig.config.paths.clone();
        let mut look = 0;
        let script: Script = Box::new(move |control| {
            look += 1;
            if look == 2 {
                // What a kill -9 here would leave behind.
                let m = store::list_meetings(&paths).remove(0);
                assert_eq!((m.chunks[0].status, m.chunks[0].duration_s), (ChunkStatus::Open, 1.0));
                assert!(store::read_audio(&m.chunk_path(1)).is_some());
                control.stop();
            }
            Health::default()
        });
        let mut runner = rig.runner_with(Arc::default(), false, script);
        runner.checkpoint_every = Duration::ZERO;
        assert_eq!(runner.start(None, None), 0);
        assert!(!rig.text().contains("panic"), "{}", rig.text());
        assert_eq!(rig.only().chunks[0].status, ChunkStatus::Done);
    }

    #[test]
    fn the_name_is_asked_after_everything_is_saved_and_unlocked() {
        let rig = Rig::new();
        let fake = Arc::new(Fake::default());
        let during = Arc::new(Mutex::new(None));
        let (config, text, log) = (rig.config.clone(), rig.text.clone(), during.clone());
        *lock(&fake.on_summary) = Some(Box::new(move || {
            // Held from recording through the summary: nobody else may delete it.
            let mut other = Rig::new();
            (other.config, other.text) = (config.clone(), text.clone());
            *lock(&log) = Some(other.act(&Arc::default(), Action::Delete { n: n("1"), yes: true }));
        }));
        let mut runner = rig.runner(&fake);
        let (paths, asked) = (rig.config.paths.clone(), rig.asked.clone());
        runner.ask = Some(Box::new(move |q| {
            let m = store::list_meetings(&paths).remove(0);
            assert!(!store::busy(&m) && !store::recording_now(&paths));
            lock(&asked).push(q.to_string());
            Some(" Retro ".into())
        }));
        assert_eq!(runner.start(None, None), 0);
        assert_eq!(*lock(&during), Some(1));
        assert!(rig.text().contains("meeting 1 is still being processed\n"));
        assert_eq!(*lock(&rig.asked), ["Name [Budget and hiring]: "]);
        assert_eq!(rig.only().title.as_deref(), Some("Retro"));
        assert!(rig.text().contains("saved as meeting 1: Retro (saved to "));
    }

    #[test]
    fn without_a_name_the_summarys_title_stays() {
        let rig = Rig::new();
        let mut runner = rig.runner(&Arc::default());
        rig.answering(&mut runner, &[""]);
        assert_eq!(runner.start(None, None), 0);
        let m = rig.only();
        assert_eq!(m.title.as_deref(), Some("Budget and hiring"));
        assert_eq!(read(m.summary_path()), "## Summary\nok\n"); // the title lives in meta.json only
        assert!(rig.text().contains("saved as meeting 1: Budget and hiring"));
    }

    #[test]
    fn the_chosen_microphone_is_recorded() {
        for (saved, flag, uid, said) in [
            (Some("MacBook Air Microphone"), None, Some("uid-built-in"), "MacBook Air Microphone"),
            (Some("MacBook Air Microphone"), Some("airpods"), Some("uid-airpods"), "AirPods"),
            (None, None, None, "AirPods"), // follows the system default
            (Some("USB mic"), None, Some("USB mic"), "AirPods"), // unplugged, for now
        ] {
            let rig = Rig::new();
            if let Some(saved) = saved {
                rig.set("device", Setting::Str(saved.into()));
            }
            assert_eq!(rig.runner(&Arc::default()).start(None, flag), 0);
            assert_eq!(lock(&rig.mics)[0].as_deref(), uid);
            assert!(rig.text().contains(&format!("microphone: {said}\n")));
            let missing = "USB mic isn't connected; using the system default until it is";
            assert_eq!(rig.text().contains(missing), saved == Some("USB mic"));
        }
    }

    #[test]
    fn a_chosen_microphone_that_cannot_be_opened_is_told_and_the_one_in_use_named() {
        let mut rig = Rig::new();
        rig.setup.fallback = Some("in use".into());
        let mut runner = rig.runner_with(Arc::default(), true, stop_at_once());
        assert_eq!(runner.start(None, Some("MacBook Air Microphone")), 0);
        let events = events(&rig);
        let said = "MacBook Air Microphone can't be opened (in use); using the system default until it can";
        assert!(events.iter().any(|e| e["event"] == "message" && e["text"] == said), "{events:?}");
        let started = events.iter().find(|e| e["event"] == "started").unwrap();
        assert_eq!(started["microphone"], "AirPods");
    }

    #[test]
    fn the_microphone_that_was_really_opened_is_named() {
        let gone = "MacBook Air Microphone isn't connected; using the system default until it is";
        let busy = "MacBook Air Microphone can't be opened (in use); using the system default until it can";
        for (device, opened, fallback, warned) in [
            (Some("macbook"), "USB mic", None, vec![gone]), // unplugged since we looked
            (Some("macbook"), "USB mic", Some("in use"), vec![busy]),
            (Some("macbook"), "MacBook Air Microphone", None, vec![]),
            (None, "USB mic", None, vec![]), // the system default changed
        ] {
            let mut rig = Rig::new();
            (rig.setup.opened, rig.setup.fallback) = (Some(opened.into()), fallback.map(str::to_owned));
            assert_eq!(rig.runner_with(Arc::default(), true, stop_at_once()).start(None, device), 0);
            let events = events(&rig);
            let started = events.iter().find(|e| e["event"] == "started").unwrap();
            assert_eq!(started["microphone"], opened);
            let microphone: Vec<String> =
                said(&rig, "warning").into_iter().filter(|m| m.contains("system default")).collect();
            assert_eq!(microphone, warned);
        }
    }

    #[test]
    fn a_microphone_unplugged_before_the_capture_opens_it_is_told() {
        let rig = Rig::new();
        let mut runner = rig.runner_with(Arc::default(), true, stop_at_once());
        runner.inputs =
            Box::new(|| vec![device(1, "USB mic", "uid-usb", false), device(2, "built-in", "built-in", true)]);
        let control = rig.control.clone();
        runner.capture = Box::new(move |on_buffer, mic| {
            assert_eq!(mic.as_deref(), Some("uid-usb"));
            // It only has the built-in one.
            let theirs = control.clone();
            let mac = FakeMac::asked_while_opening(8000, move || theirs.stop());
            Box::new(LiveCapture::with(mac, on_buffer, mic, control.end.clone()))
        });
        runner.start(None, Some("USB mic"));
        let events = events(&rig);
        let started = events.iter().find(|e| e["event"] == "started").unwrap();
        assert_eq!(started["microphone"], "built-in");
        assert_eq!(said(&rig, "warning")[0], "USB mic isn't connected; using the system default until it is");
    }

    #[test]
    fn dictation_settings_reach_the_meeting() {
        let rig = Rig::new();
        rig.set("language", Setting::Str("fi".into()));
        rig.set("keyterms", Setting::List(vec!["Kovanen".into()]));
        rig.set("cleanup_reasoning", Setting::Str("medium".into()));
        rig.set("cleanup_routing", Setting::Str("latency".into()));
        let fake = Arc::new(Fake { refuse_keyterms: true, ..Default::default() });
        assert_eq!(rig.runner(&fake).start(None, None), 0);
        let upload = lock(&fake.chunks)[0].clone();
        assert_eq!((upload.language.as_deref(), upload.keyterms), (Some("fi"), vec!["Kovanen".to_string()]));
        let chats = lock(&fake.chats);
        let clean = chats.iter().find(|c| c.system.contains("clean up a raw")).unwrap();
        assert!(clean.system.contains("Kovanen"));
        assert_eq!(clean.reasoning.as_deref(), Some("medium"));
        assert_eq!(clean.preferences.as_ref().unwrap()["sort"], "latency");
        assert!(chats.last().unwrap().system.contains("Kovanen"));
        assert_eq!(rig.text().matches("doesn't accept key terms").count(), 1);
    }

    #[test]
    fn meeting_cleanup_can_be_off_and_have_its_own_model() {
        let rig = Rig::new();
        rig.set("cleanup_model", Setting::Str("a/dictation".into()));
        assert_eq!(Settings::load(&rig.config).unwrap().cleanup_model, "a/dictation");
        rig.set("meeting_cleanup_model", Setting::Str("b/meetings".into()));
        rig.set("meeting_cleanup", Setting::Bool(false));
        let fake = Arc::new(Fake::default());
        assert_eq!(rig.runner(&fake).start(None, None), 0);
        let m = rig.only();
        assert!(read(m.transcript_path()).contains("hello there"));
        assert_eq!(m.cleanup_status, None);
        assert_eq!(rig.act(&fake, Action::Clean { n: n("1") }), 0); // asked for: runs
        assert!(read(m.transcript_path()).contains("Hello there."));
        assert_eq!(rig.only().cleanup_model.as_deref(), Some("b/meetings"));
    }

    fn events(rig: &Rig) -> Vec<Value> {
        rig.text().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    /// The messages of this level.
    fn said(rig: &Rig, level: &str) -> Vec<String> {
        let messages = events(rig).into_iter().filter(|e| e["event"] == "message" && e["level"] == level);
        messages.map(|e| e["text"].as_str().unwrap().to_owned()).collect()
    }

    #[test]
    fn events_describe_the_whole_meeting() {
        let rig = Rig::new();
        assert_eq!(rig.runner_with(Arc::default(), true, stop_at_once()).start(None, None), 0);
        let m = rig.only();
        let events = events(&rig);
        let kinds: Vec<&str> = events.iter().map(|e| e["event"].as_str().unwrap()).collect();
        assert_eq!(kinds[..4], ["started", "level", "status", "finishing"]);
        assert_eq!(events[0], json!({"event": "started", "id": m.id, "microphone": "AirPods"}));
        assert_eq!(events[1], json!({"event": "level", "level": 0.1}));
        let status = events[2].as_object().unwrap();
        let keys: Vec<&str> = status.keys().map(String::as_str).collect();
        assert_eq!(keys, ["event", "elapsed_s", "done", "pending", "failed", "lost", "excerpt", "warning"]);
        assert_eq!((&status["done"], &status["excerpt"], &status["warning"]), (&json!(0), &json!(null), &json!(null)));
        let finished =
            json!({"event": "finished", "id": m.id, "name": "Budget and hiring", "you_open": false, "ok": true});
        assert_eq!(events.last(), Some(&finished));
        assert!(!rig.text().contains("saved as meeting"));
    }

    #[test]
    fn events_permission_message_names_shift_m_and_audio_only_option() {
        let rig = Rig::new();
        let mut runner = rig.runner_with(Arc::default(), true, stop_at_once());
        runner.granted = Box::new(|p| p != Permission::ScreenRecording);
        assert_eq!(runner.start(None, None), 1);
        let errors = said(&rig, "error");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("System Audio Recording Only"), "{errors:?}");
        assert!(errors[0].contains("press shift+m again"), "{errors:?}");
        assert!(!errors[0].contains("whisperer meetings start"), "{errors:?}");
    }

    #[test]
    fn events_emit_compact_bar_warnings_and_full_one_shot_toasts() {
        let rig = Rig::new();
        let mut polls = 0;
        let script: Script = Box::new(move |control| {
            polls += 1;
            if polls == 3 {
                control.stop();
            }
            Health {
                mute: true,
                mic: ChannelHealth { last_buffer: Some(Instant::now()), problem: Some(UNRESPONSIVE.into()) },
                callback_errors: 2,
                callback_error: "audio comes faster than it can be saved".into(),
                ..Health::default()
            }
        });
        assert_eq!(rig.runner_with(Arc::default(), true, script).start(None, None), 0);
        let warnings = said(&rig, "warning");
        assert_eq!(
            warnings,
            [
                "microphone is silent (muted, or closed lid?)",
                "microphone: CoreAudio isn't responding",
                "capture error: audio comes faster than it can be saved",
            ]
        );
        let statuses: Vec<String> = events(&rig)
            .into_iter()
            .filter(|e| e["event"] == "status")
            .filter_map(|e| e["warning"].as_str().map(str::to_owned))
            .collect();
        assert!(!statuses.is_empty());
        for part in statuses[0].split(" · ") {
            assert!(part.chars().count() <= 16, "bar label too wide for 80 cols: {part:?}");
        }
        assert!(statuses[0].contains("mic unresponsive") && statuses[0].contains("mic muted?"), "{statuses:?}");
    }

    #[test]
    fn a_problem_that_comes_back_is_told_again_and_a_chunk_error_once() {
        let rig = Rig::new();
        let paths = rig.config.paths.clone();
        let mut look = 0;
        let script: Script = Box::new(move |control| {
            look += 1;
            // The folder of the chunks is out of reach until the last look.
            let folder = store::list_meetings(&paths)[0].chunk_path(1).parent().unwrap().to_owned();
            let away = folder.with_extension("away");
            match look {
                1 => {
                    std::fs::rename(&folder, &away).unwrap();
                    std::fs::write(&folder, "").unwrap();
                }
                5 => {
                    std::fs::remove_file(&folder).unwrap();
                    std::fs::rename(&away, &folder).unwrap();
                    control.stop();
                }
                _ => {}
            }
            if look == 3 {
                return Health::default(); // all is well for a moment
            }
            let silent_since = Instant::now().checked_sub(Duration::from_secs(11)).unwrap();
            Health {
                mute: true,
                mic: ChannelHealth { last_buffer: Some(Instant::now()), problem: Some(UNRESPONSIVE.into()) },
                system: ChannelHealth { last_buffer: Some(silent_since), problem: Some("no tap".into()) },
                ..Health::default()
            }
        });
        let mut runner = rig.runner_with(Arc::default(), true, script);
        runner.checkpoint_every = Duration::ZERO;
        assert_eq!(runner.start(None, None), 0, "{}", rig.text());

        let (chunk, others): (Vec<_>, Vec<_>) =
            said(&rig, "warning").into_iter().partition(|w| w.starts_with("chunk error: "));
        assert_eq!(chunk.len(), 1, "{chunk:?}");
        assert!(chunk[0].starts_with("chunk error: chunk 1 not saved yet: "), "{chunk:?}");
        let once = [
            "microphone is silent (muted, or closed lid?)",
            "microphone: CoreAudio isn't responding",
            "system audio: no tap",
        ];
        assert_eq!(others, [once, once].concat(), "before and after it was fine");
        let bar: Vec<Value> =
            events(&rig).into_iter().filter(|e| e["event"] == "status").map(|e| e["warning"].clone()).collect();
        let bad = "chunk error · mic unresponsive · no app audio: 11s · mic muted?";
        assert_eq!(bar, [bad, bad, "chunk error", bad, bad]);
    }

    #[test]
    fn a_lost_chunk_is_an_error_at_the_end_and_fails_the_meeting() {
        let rig = Rig::new();
        let paths = rig.config.paths.clone();
        let script: Script = Box::new(move |control| {
            // The chunks can't be written any more: neither the open one now nor when it is finished.
            let folder = store::list_meetings(&paths)[0].chunk_path(1).parent().unwrap().to_owned();
            std::fs::rename(&folder, folder.with_extension("away")).unwrap();
            std::fs::write(&folder, "").unwrap();
            control.stop();
            Health::default()
        });
        let mut runner = rig.runner_with(Arc::default(), true, script);
        runner.checkpoint_every = Duration::ZERO;
        assert_eq!(runner.start(None, None), 1, "{}", rig.text());
        let of_chunks = |level| said(&rig, level).into_iter().filter(|m| m.contains("not saved")).collect::<Vec<_>>();
        let (warnings, errors) = (of_chunks("warning"), of_chunks("error"));
        assert!(warnings.len() == 1 && warnings[0].starts_with("chunk error: chunk 1 not saved yet: "), "{warnings:?}");
        let lost = "a chunk could not be saved (chunk 1 not saved: ";
        assert!(errors.len() == 1 && errors[0].starts_with(lost), "{errors:?}");
        assert_eq!(events(&rig).last().unwrap()["ok"], json!(false));
    }

    #[test]
    fn plain_cli_prints_the_actually_opened_microphone_after_fallback() {
        let mut rig = Rig::new();
        rig.setup.fallback = Some("in use".into());
        rig.setup.opened = Some("AirPods".into());
        assert_eq!(rig.runner(&Arc::default()).start(None, Some("MacBook Air Microphone")), 0);
        let text = rig.text();
        assert!(text.contains("microphone: AirPods\n"), "{text}");
        assert!(!text.contains("microphone: MacBook Air Microphone\n"), "{text}");
    }

    #[test]
    fn events_carry_what_went_wrong() {
        let mut rig = Rig::new();
        rig.setup.fail_start = Some("denied".into());
        assert_eq!(rig.runner_with(Arc::default(), true, stop_at_once()).start(None, None), 1);
        let expected = json!({"event": "message", "level": "error", "text": "could not start capturing: denied"});
        assert_eq!(events(&rig), [expected]);
    }

    #[test]
    fn messages_say_whether_the_meeting_failed() {
        let starts = |texts: Vec<String>, expected: &[&str]| {
            assert_eq!(texts.len(), expected.len(), "{texts:?}");
            assert!(texts.iter().zip(expected).all(|(t, e)| t.starts_with(e)), "{texts:?}");
        };
        // Everything that is only worse than it could be.
        let mut rig = Rig::new();
        rig.set("keyterms", Setting::List(vec!["Kovanen".into()]));
        rig.setup.fallback = Some("in use".into());
        let fake = Fake { refuse_keyterms: true, clean_reply: Some("?".into()), ..Fake::default() };
        let script: Script = Box::new(|_| Health { error: Some("gone".into()), ..Health::default() });
        let mut runner = rig.runner_with(Arc::new(fake), true, script);
        runner.summary_warning = Box::new(|_, _| Some("no ZDR for the summary".into()));
        assert_eq!(runner.start(None, Some("macbook")), 0, "{}", rig.text());
        let warnings = [
            "no ZDR for the summary",
            "MacBook Air Microphone can't be opened",
            "capture stopped: gone",
            "openai/",
            "transcript cleanup failed",
        ];
        let model = rig.only().model;
        let warnings = warnings.map(|w| if w == "openai/" { model.as_str() } else { w });
        starts(said(&rig, "warning"), &warnings);
        starts(said(&rig, "error"), &[]);

        let rig = Rig::new();
        let fake = Arc::new(Fake { summary_fails: true, ..Fake::default() });
        assert_eq!(rig.runner_with(fake.clone(), true, stop_at_once()).start(None, None), 1);
        starts(said(&rig, "error"), &["summary failed: "]);

        let rig = Rig::new();
        *lock(&fake.on_summary) = Some(Box::new(|| panic!("summary broke")));
        assert_eq!(rig.runner_with(fake, true, stop_at_once()).start(None, None), 1);
        starts(said(&rig, "error"), &["panic: summary broke; the audio is kept"]);

        let mut rig = Rig::new();
        rig.setup.audio = 0;
        assert_eq!(rig.runner_with(Arc::default(), true, stop_at_once()).start(None, None), 1);
        starts(said(&rig, "error"), &["nothing was recorded"]);

        // Chunk 2 can be transcribed again, chunk 3 has no audio.
        let rig = Rig::new();
        let (console, remote) = (rig.console(false, true), Arc::new(Fake::default()) as Arc<dyn Remote>);
        let report = &mut |level, m: &str| console.report(level, m);
        assert_eq!(finalize_reporting(&mut crashed(&rig), &options(), &remote, report), 1);
        starts(said(&rig, "info"), &["transcribing 2 chunk(s) again"]);
        starts(said(&rig, "error"), &["chunk 3 (0:20) is missing"]);

        let rig = Rig::new();
        let fake = Fake { merge_reply: Some("?".into()), ..Fake::default() };
        let (console, remote) = (rig.console(false, true), Arc::new(fake) as Arc<dyn Remote>);
        let report = &mut |level, m: &str| console.report(level, m);
        assert_eq!(finalize_reporting(&mut all_done(&rig), &options(), &remote, report), 0);
        starts(said(&rig, "warning"), &["could not match the speakers by voice", "speaker merge failed"]);
        starts(said(&rig, "error"), &[]);
    }

    /// The panic hook is the process's, so this runs in one of its own: this test binary again.
    #[test]
    fn only_panics_that_nobody_catches_are_printed() {
        const CHILD: &str = "WHISPERER_PANIC_HOOK_TEST";
        if std::env::var_os(CHILD).is_some() {
            hide_caught_panics();
            assert_eq!(guarded(|| panic!("caught one")), Err::<(), _>("caught one".into()));
            assert!(std::thread::spawn(|| panic!("loose one")).join().is_err());
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "meeting::cli::tests::only_panics_that_nobody_catches_are_printed", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let (out, err) = (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success() && out.contains("1 passed"), "{out}{err}");
        assert!(err.contains("loose one") && !err.contains("caught one"), "{err}");
    }

    #[test]
    fn a_vanished_terminal_or_dashboard_finishes_the_meeting_silently() {
        for lifeline in [false, true] {
            let rig = Rig::new();
            let script: Script = Box::new(move |control| {
                let act = if lifeline { follow_lifeline(&b""[..], control) } else { control.signal(libc::SIGHUP) };
                assert_eq!(act, Act::Detach);
                Health::default()
            });
            let mut runner = rig.runner_with(Arc::default(), lifeline, script);
            rig.answering(&mut runner, &["never asked"]);
            assert_eq!(runner.start(None, None), 0);
            assert_eq!(rig.only().summary_status.as_deref(), Some("ok"));
            assert!(lock(&rig.asked).is_empty());
            // Only what was said before the hang-up.
            assert!(!rig.text().contains("finish") && !rig.text().contains("saved as"), "{}", rig.text());
        }
    }

    #[test]
    fn signals_stop_first_and_quit_on_the_second() {
        let control = Control::default();
        assert_eq!(control.signal(libc::SIGTERM), Act::Nothing);
        assert!(control.stopped());
        assert_eq!(control.signal(libc::SIGTERM), Act::Quit);
        let control = Control::default();
        control.stop(); // "stop" on the lifeline
        assert_eq!(control.signal(libc::SIGINT), Act::Quit);
        let control = Control::default();
        assert_eq!(control.signal(libc::SIGINT), Act::SayFinishing);
        // At a prompt Ctrl-C gives up the question, not the program.
        control.prompting(true);
        assert_eq!((control.signal(libc::SIGINT), control.skip_prompt()), (Act::Nothing, true));
        control.prompting(true);
        assert!(!control.skip_prompt());
        assert_eq!((control.signal(libc::SIGHUP), control.skip_prompt(), control.gone()), (Act::Detach, true, true));
    }

    #[test]
    fn sigterm_at_a_prompt_gives_up_every_question() {
        let rig = Rig::new();
        let m = labelled(&rig, None);
        let mut runner = rig.runner(&Arc::default());
        let (control, asked) = (rig.control.clone(), rig.asked.clone());
        let (silent, _writer) = io::pipe().unwrap();
        runner.ask = Some(Box::new(move |q| {
            lock(&asked).push(q.to_string());
            control.prompting(true);
            assert_eq!(control.signal(libc::SIGTERM), Act::Nothing);
            let answer = read_line_from(silent.as_raw_fd(), &control);
            control.prompting(false);
            answer
        }));
        assert_eq!(runner.name(&m, "Sync".into()), "Sync");
        runner.ask_you(m);
        assert_eq!(*lock(&rig.asked), ["Name [Sync]: "]);
        assert!(!rig.text().contains("Speaker 1"), "{}", rig.text());
    }

    #[test]
    fn a_question_that_follows_sigterm_or_a_hang_up_does_not_wait() {
        for signal in [libc::SIGTERM, libc::SIGHUP] {
            for at_prompt in [false, true] {
                let control = Control::default();
                control.prompting(at_prompt);
                control.signal(signal);
                control.prompting(false);
                control.prompting(true);
                assert!(control.skip_prompt(), "{signal} {at_prompt}");
                let (silent, _writer) = io::pipe().unwrap();
                assert_eq!(read_line_from(silent.as_raw_fd(), &control), None);
            }
        }
    }

    #[test]
    fn an_answer_ends_at_its_newline_and_the_rest_is_for_the_next_question() {
        let control = Control::default();
        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all("Päivä\n2\n\nleft".as_bytes()).unwrap();
        drop(writer);
        let read = || read_line_from(reader.as_raw_fd(), &control);
        assert_eq!([read(), read(), read(), read()], [n("Päivä"), n("2"), n(""), None]);
    }

    #[test]
    fn a_full_signal_pipe_does_not_block_the_handler() {
        let (_reader, mut writer) = signal_pipe().unwrap();
        let full = loop {
            if let Err(e) = writer.write(&[0; 4096]) {
                break e;
            }
        };
        assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn the_lifeline_stops_the_recording() {
        let control = Control::default();
        let (reader, mut writer) = io::pipe().unwrap();
        std::thread::scope(|scope| {
            let followed = scope.spawn(|| follow_lifeline(reader, &control));
            writer.write_all(b"stop\n").unwrap();
            control.wait(Duration::from_secs(10));
            assert!(control.stopped() && !control.gone());
            drop(writer);
            assert_eq!(followed.join().unwrap(), Act::Detach);
        });
        assert!(control.gone());
    }

    #[test]
    fn a_discarded_recording_leaves_nothing_and_costs_no_summary() {
        let rig = Rig::new();
        let fake = Arc::new(Fake::default());
        let script: Script = Box::new(|control| {
            control.discard();
            Health::default()
        });
        assert_eq!(rig.runner_with(fake.clone(), true, script).start(None, None), 0);
        assert!(rig.all().is_empty());
        assert_eq!(std::fs::read_dir(rig.config.paths.meetings_dir()).unwrap().count(), 0);
        assert!(lock(&fake.chunks).is_empty() && lock(&fake.chats).is_empty());
        let text = rig.text();
        assert!(text.contains(r#""discarded""#) && !text.contains("finish"), "{text}");
        assert_eq!(*lock(&rig.played), [Sound::Start, Sound::Stop]);

        // Told before there was a recording.
        rig.take();
        assert_eq!(rig.runner_with(fake, true, stop_at_once()).start(None, None), 0);
        assert_eq!(rig.take(), [r#"{"event":"discarded"}"#]);
    }

    #[test]
    fn a_discard_after_stop_is_too_late() {
        let control = Control::default();
        follow_lifeline(&b"stop\n"[..], &control);
        follow_lifeline(&b"discard\n"[..], &control);
        assert!(control.stopped() && !control.discarded());
        let control = Control::default();
        follow_lifeline(&b"discard\n"[..], &control);
        assert!(control.stopped() && control.discarded(), "also when the front end is gone right after");
    }

    #[test]
    fn the_lifeline_is_read_by_lines_in_order() {
        let after = |input: &mut dyn Read| {
            let control = Control::default();
            assert_eq!(follow_lifeline(input, &control), Act::Detach);
            assert!(control.stopped());
            control.discarded()
        };
        assert!(!after(&mut &b"stop\ndiscard\n"[..]), "arrived together");
        assert!(after(&mut &b"discard\nstop\n"[..]));
        assert!(after(&mut b"dis".chain(&b"card\n"[..])), "arrived in pieces");
        assert!(!after(&mut b"stop\ndis".chain(&b"card\n"[..])));
        assert!(after(&mut &b"\n discard \r\n"[..]));
        assert!(after(&mut &b"discard"[..]), "without its newline");
        assert!(!after(&mut &b"don't discard\n"[..]));
    }

    // ------------------------------------------------------------ finalize

    #[test]
    fn finalize_retries_only_what_is_not_done() {
        let rig = Rig::new();
        let mut m = crashed(&rig);
        std::fs::write(m.raw_transcript_path(), "[c1 sp0] first chunk\n[c2 GAP] HTTP 402\n").unwrap();
        let fake = Arc::new(Fake::default());
        let (rc, said) = finalized(&mut m, &options(), &fake);
        assert_eq!((rc, lock(&fake.chunks).len()), (1, 1)); // chunk 2 re-sent; chunk 3 has no audio
        let again = store::load_meta(&m.path).unwrap();
        let statuses: Vec<ChunkStatus> = again.chunks.iter().map(|c| c.status).collect();
        assert_eq!(statuses, [ChunkStatus::Done, ChunkStatus::Done, ChunkStatus::Failed]);
        assert_eq!(said[0], "transcribing 2 chunk(s) again…");
        assert!(said[1].starts_with("chunk 3 (0:20) is missing from the transcript: "), "{said:?}");
        assert!(said[1].contains("unreadable"));
        assert!(said[2].starts_with("could not match the speakers by voice (no roll call in this test); going by"));
        let transcript = read(m.transcript_path());
        assert!(transcript.contains("first chunk") && transcript.contains("hello there"));
        assert!(transcript.contains("*[00:20–00:21 not transcribed — run `whisperer meetings finalize N`]*"));
        let raw = read(m.raw_transcript_path());
        assert!(!raw.contains("c2 GAP") && raw.contains("[c3 GAP]"), "{raw}");
        assert_eq!((raw.matches("[c2 sp0] hello there").count(), raw.matches("first chunk").count()), (1, 1));
        assert_eq!(again.summary_status.as_deref(), Some("ok"));
        assert!(again.speaker(1, 0).is_some() && again.speaker(2, 0).is_some());
        // A crashed run gets its length, end and both costs: merge 0.001 + summary 0.002.
        assert_eq!((again.duration_s, again.ended.as_deref()), (21.0, Some("2026-12-21T10:00:21")));
        assert!((again.cost_summary - 0.003).abs() < 1e-9);
    }

    #[test]
    fn finalize_matches_speakers_by_voice() {
        let rig = Rig::new();
        let mut m = all_done(&rig);
        let fake = Arc::new(Fake { one_voice: true, ..Default::default() });
        let (rc, said) = finalized(&mut m, &options(), &fake);
        assert_eq!((rc, said.len()), (0, 0), "{said:?}");
        assert!(m.speakers.iter().all(|(_, who)| who == "Speaker 1") && m.speakers.len() == 3, "{:?}", m.speakers);
        assert!(m.cost_stt > 0.0 && (m.cost_summary - 0.002).abs() < 1e-9);
        assert!(lock(&fake.chats).iter().all(|c| !c.system.contains("mapping")));
    }

    #[test]
    fn finalize_reports_a_failed_merge_or_summary() {
        let rig = Rig::new();
        let mut m = all_done(&rig);
        let fake = Arc::new(Fake { merge_reply: Some("no idea".into()), summary_fails: true, ..Default::default() });
        let (rc, said) = finalized(&mut m, &options(), &fake);
        assert_eq!(rc, 1);
        assert!(said.contains(&"speaker merge failed; kept per-chunk labels".to_string()), "{said:?}");
        assert!(
            said.contains(&format!("summary failed: HTTP 500 (retry with `whisperer meetings summarize {}`)", m.id))
        );
        assert_eq!(m.speaker(1, 0), Some("Speaker c1-1"));
        assert_eq!(store::load_meta(&m.path).unwrap().summary_status.as_deref(), Some("failed: HTTP 500"));
    }

    #[test]
    fn finalize_cleans_the_transcript_and_summarizes_the_result() {
        let rig = Rig::new();
        let mut m = all_done(&rig);
        m.title = Some("Mine".into());
        let fake = Arc::new(Fake::default());
        let cleaning = FinalizeOptions { cleanup_model: Some("c".into()), ..options() };
        assert_eq!(finalized(&mut m, &cleaning, &fake).0, 0);
        let text = read(m.transcript_path());
        assert!(text.contains("Hello there.") && !text.contains("hello there"));
        assert!(lock(&fake.chats).last().unwrap().user.contains(text.trim_end()));
        let again = store::load_meta(&m.path).unwrap();
        assert_eq!(again.title.as_deref(), Some("Mine")); // a summary never replaces a title
        assert_eq!((again.cleanup_status.as_deref(), again.cleanup_model.as_deref()), (Some("ok"), Some("c")));
        assert!((again.cost_cleanup - 0.003).abs() < 1e-9);
        // Rendered again without cleanup.
        let mut again = again;
        finalized(&mut again, &FinalizeOptions { summary_model: "s2".into(), ..options() }, &fake);
        assert_eq!((again.cleanup_model, again.cleanup_status, again.summary_model), (None, None, "s2".into()));
    }

    #[test]
    fn failed_or_partial_cleanup_keeps_the_transcribed_text() {
        let rig = Rig::new();
        let mut m = all_done(&rig);
        let cleaning = FinalizeOptions { cleanup_model: Some("c".into()), ..options() };
        let fake = Arc::new(Fake { clean_reply: Some("<clean></clean>".into()), ..Default::default() });
        let (_, said) = finalized(&mut m, &cleaning, &fake);
        assert!(read(m.transcript_path()).contains("hello there"));
        assert!(m.cleanup_status.as_deref().unwrap().starts_with("failed: "));
        assert!(m.cost_cleanup > 0.0 && m.cleanup_model.is_none()); // billed either way
        assert_eq!(m.summary_status.as_deref(), Some("ok"));
        assert!(said.iter().any(|l| l.starts_with("transcript cleanup failed: ")), "{said:?}");

        done(&mut m, 1, vec![segment(0.0, 1.0, 1, "hello there")]);
        let reply = format!("<clean>[1] First chunk.\n[2] {}\n[3] Hello there.</clean>", "way too long ".repeat(20));
        let merge = r#"{"mapping": {"c1:0": "G1", "c2:1": "G2", "c3:0": "G1"}}"#;
        let fake = Arc::new(Fake { clean_reply: Some(reply), merge_reply: Some(merge.into()), ..Default::default() });
        let (_, said) = finalized(&mut m, &cleaning, &fake);
        let text = read(m.transcript_path());
        assert!(text.contains("First chunk.") && text.contains("Hello there.") && text.contains("hello there"));
        assert!(m.cleanup_status.as_deref().unwrap().starts_with("partial: 1 of 3 turns"), "{said:?}");
        assert!(said.iter().any(|l| l.starts_with("transcript cleanup: 1 of 3 turns")));
    }

    #[test]
    fn failed_final_write_keeps_the_checkpoint_without_passing_it_off_as_complete() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        for blocked in ["chunks", "."] {
            let rig = Rig::new();
            let fake = Arc::new(Fake::default());
            let meeting = Arc::new(Mutex::new(rig.new_meeting(when(), None)));
            let pipe = Pipeline::new(meeting.clone(), fake.clone(), options().diarize_request());
            let mut chunk =
                Chunk { index: 1, offset_s: 0.0, samples: vec![0.1; 8000], sample_rate: 16000, levels: None };
            pipe.checkpoint(chunk.clone());
            let dir = lock(&meeting).path.join(blocked);
            assert_eq!(store::chunk_samples(&lock(&meeting), 1).unwrap().len(), 8000);

            // Fail either the metadata rename or the FLAC replacement.
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
            chunk.samples.resize(16000, 0.2);
            let result = pipe.submit(chunk);
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            result.unwrap();
            pipe.join();
            assert_eq!(pipe.status().lost, 1);

            // The recorder saves the end time and in-memory chunk list before finalize.
            save_end(&meeting, Instant::now(), &End::default()).unwrap();
            let mut m = rig.only();
            assert_eq!(finalized(&mut m, &options(), &fake).0, 1);
            assert!(lock(&fake.chunks).is_empty());
            assert_eq!(rig.only().chunks[0].status, ChunkStatus::Failed);
            assert!(read(m.raw_transcript_path()).contains("[c1 GAP]"));
            assert_eq!(store::chunk_samples(&m, 1).unwrap().len(), 8000);
        }
    }

    #[test]
    fn a_chunk_left_open_is_transcribed() {
        let rig = Rig::new();
        let mut m = rig.new_meeting(when(), None);
        save_chunk(&mut m, 1, 0.0, ChunkStatus::Open);
        assert_eq!(finalized(&mut m, &options(), &Arc::default()).0, 0);
        assert!(read(m.transcript_path()).contains("hello there"));
    }

    // ------------------------------------------------------------ the other actions

    #[test]
    fn list_summary_transcript_delete() {
        let rig = Rig::new();
        let fake = Arc::default();
        assert_eq!(rig.act(&fake, Action::List { since: None }), 0);
        assert_eq!(rig.take(), ["no meetings yet; record one with `whisperer meetings start`"]);
        let mut m = rig.new_meeting(when(), None);
        (m.duration_s, m.cost_stt, m.cost_summary, m.cost_cleanup) = (754.9, 0.1, 0.02, 0.03);
        m.ended = Some("2026-12-21T10:30:00".into());
        store::save_meta(&m).unwrap();
        std::fs::write(m.summary_path(), "## Summary\nWe shipped it.\n").unwrap();
        std::fs::write(m.transcript_path(), "# Meeting transcript\n").unwrap();
        rig.act(&fake, Action::List { since: None });
        assert_eq!(rig.take(), ["  1  2026-12-21 10:00  12:34  $0.15  We shipped it."]);
        rig.act(&fake, Action::Summary { n: n("1") });
        rig.act(&fake, Action::Transcript { n: n("latest") });
        assert_eq!(rig.take(), ["## Summary", "We shipped it.", "# Meeting transcript"]);
        std::fs::remove_file(m.summary_path()).unwrap();
        assert_eq!(rig.act(&fake, Action::Summary { n: n("1") }), 1);
        assert_eq!(rig.take(), [format!("{} has no summary.md yet; try `whisperer meetings summarize 1`", m.id)]);
        assert_eq!(rig.act(&fake, Action::Summary { n: n("9") }), 1);
        assert_eq!(rig.take(), ["no meeting matches '9' (see `whisperer meetings`)"]);
        assert_eq!(rig.act(&fake, Action::Finalize { n: None }), 1);
        assert_eq!(rig.take(), ["`whisperer meetings finalize` needs a meeting number (see `whisperer meetings`)"]);
        assert_eq!(rig.act(&fake, Action::Delete { n: n("1"), yes: true }), 0);
        assert_eq!(rig.take(), [format!("deleted {}", m.path.display())]);
        assert!(!m.path.exists() && rig.dir.path().exists());
    }

    #[test]
    fn delete_asks_first() {
        let rig = Rig::new();
        let fake = Arc::default();
        let m = rig.new_meeting(when(), Some("Sync"));
        assert_eq!(rig.act(&fake, Action::Delete { n: n("1"), yes: false }), 1);
        assert_eq!(rig.take(), ["deleting can't be undone; add --yes to delete without being asked"]);
        for (answer, gone) in [("", false), ("n", false), (" Y ", true)] {
            let mut runner = rig.runner(&fake);
            rig.answering(&mut runner, &[answer]);
            let rc = runner.meetings(Action::Delete { n: n("1"), yes: false });
            assert_eq!((rc, m.path.exists()), (i32::from(!gone), !gone));
        }
        assert_eq!(lock(&rig.asked)[0], "Delete the meeting of 2026-12-21 10:00 (Sync), audio included? [y/N] ");
    }

    #[test]
    fn list_says_what_needs_attention() {
        let rig = Rig::new();
        let mut m = crashed(&rig);
        let line = || {
            rig.act(&Arc::default(), Action::List { since: None });
            rig.take().remove(0)
        };
        assert!(line().contains("00:21") && line().ends_with("(unfinished: `whisperer meetings finalize 1`)"));
        let held = store::acquire(&m).unwrap();
        assert!(line().ends_with("(recording)"));
        m.ended = Some("2026-12-21T10:00:21".into());
        store::save_meta(&m).unwrap();
        assert!(line().ends_with("(processing)"));
        drop(held);
        assert!(line().ends_with("(2 parts not transcribed: `whisperer meetings finalize 1`)"));
    }

    #[test]
    fn a_meeting_in_use_is_left_alone() {
        let rig = Rig::new();
        let mut m = crashed(&rig);
        let fake = Arc::default();
        let held = store::acquire(&m).unwrap();
        for (ended, why) in [(None, "still recording"), (Some("2026-12-21T11:00:00"), "still being processed")] {
            m.ended = ended.map(String::from);
            store::save_meta(&m).unwrap();
            for action in [
                Action::Finalize { n: n("1") },
                Action::Summarize { n: n("1") },
                Action::Clean { n: n("1") },
                Action::Delete { n: n("1"), yes: true },
            ] {
                assert_eq!(rig.act(&fake, action), 1);
                assert_eq!(rig.take(), [format!("meeting 1 is {why}")]);
            }
        }
        // Others stay usable.
        let other = rig.new_meeting(when() - TimeDelta::days(1), None);
        assert_eq!(rig.act(&fake, Action::Delete { n: n("2"), yes: true }), 0);
        assert!(!other.path.exists() && m.path.exists());
        drop(held);
        rig.take();
        assert_eq!(rig.act(&fake, Action::Finalize { n: n("1") }), 1);
        assert!(rig.take().contains(&format!("saved to {}", m.path.display())));
        assert!(read(m.transcript_path()).contains("first chunk"));
    }

    #[test]
    fn summarize_redoes_only_the_summary() {
        let rig = Rig::new();
        let fake = Arc::new(Fake::default());
        let m = rig.new_meeting(when(), None);
        assert_eq!(rig.act(&fake, Action::Summarize { n: n("1") }), 1);
        assert!(rig.text().contains("has no transcript.md yet; run `whisperer meetings finalize 1` first"));
        let text = "# Meeting transcript\n\n**Speaker 1** (00:00) hi\n";
        std::fs::write(m.transcript_path(), text).unwrap();
        assert_eq!(rig.act(&fake, Action::Summarize { n: n("1") }), 0);
        assert!(read(m.summary_path()).starts_with("## Summary"));
        assert_eq!(read(m.transcript_path()), text);
        let again = rig.only();
        assert_eq!((again.summary_status.as_deref(), again.cost_summary), (Some("ok"), 0.002));
        assert_eq!(lock(&fake.chats).len(), 1);
        // Nothing said: no paid call.
        std::fs::write(m.transcript_path(), "# Meeting transcript\n\n*[00:00–00:10 not transcribed]*\n").unwrap();
        assert_eq!(rig.act(&fake, Action::Summarize { n: n("1") }), 1);
        assert_eq!(rig.only().summary_status.as_deref(), Some("failed: no speech transcribed"));
        assert_eq!(lock(&fake.chats).len(), 1);
    }

    #[test]
    fn clean_rerenders_without_resummarizing() {
        let rig = Rig::new();
        let fake = Arc::new(Fake::default());
        rig.new_meeting(when(), None);
        assert_eq!(rig.act(&fake, Action::Clean { n: n("1") }), 1);
        assert!(rig.text().contains("has no transcribed speech to clean"));
        let rig = Rig::new();
        let mut m = all_done(&rig);
        m.speakers = [("c1:0", "Speaker 1"), ("c2:0", "Speaker 2"), ("c3:0", "Speaker 1")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .to_vec();
        store::save_meta(&m).unwrap();
        assert_eq!(rig.act(&fake, Action::Clean { n: n("1") }), 0);
        assert_eq!((lock(&fake.chats).len(), lock(&fake.chunks).len()), (1, 0));
        let text = read(m.transcript_path());
        assert!(text.contains("**Speaker 2**") && text.contains("Hello there."));
        let again = rig.only();
        assert_eq!((again.cleanup_status.as_deref(), again.summary_status), (Some("ok"), None));
    }

    #[test]
    fn help_lists_actions_and_explains_one() {
        let rig = Rig::new();
        let fake = Arc::default();
        assert_eq!(rig.act(&fake, Action::Help { action: None }), 0);
        let lines = rig.take();
        assert!(lines[0].starts_with("start       record microphone"));
        assert_eq!(lines.last().unwrap(), "Details: `whisperer meetings help ACTION`");
        assert_eq!(rig.act(&fake, Action::Help { action: n("finalize") }), 0);
        let lines = rig.take();
        assert_eq!(lines[0], "whisperer meetings finalize N");
        assert!(lines[2].starts_with("Re-transcribes chunks") && lines[2].contains("cleanup"));
        assert_eq!(rig.act(&fake, Action::Help { action: n("nope") }), 1);
        assert!(rig.take()[0].starts_with("unknown action 'nope'; choose from: start, list, show, "));
    }

    const TRANSCRIPT: &str = "# Meeting transcript\n\n\
        **Speaker 1** (00:05) hello there\n\
        **Speaker 2** (10:30) event schedule talk\n\
        *[11:00–11:30 not transcribed — run `whisperer meetings finalize N`]*\n\
        **Speaker 1** (12:00) wrapping up\n";

    fn show_action(who: &str, from: Option<&str>, to: Option<&str>, speaker: Option<&str>) -> Action {
        let own = |s: Option<&str>| s.map(String::from);
        Action::Show { n: n(who), from: own(from), to: own(to), speaker: own(speaker) }
    }

    #[test]
    fn show_picks_turns_by_time_and_speaker() {
        let rig = Rig::new();
        let fake = Arc::default();
        let m = rig.new_meeting(when(), Some("Sync"));
        assert_eq!(rig.act(&fake, show_action("latest", None, None, None)), 1);
        assert!(rig.take()[0].contains("has no transcript.md yet"));
        std::fs::write(m.transcript_path(), TRANSCRIPT).unwrap();
        rig.act(&fake, show_action("latest", Some("10:30"), None, None));
        assert_eq!(
            rig.take(),
            [
                "**Speaker 2** (10:30) event schedule talk",
                "*[11:00–11:30 not transcribed — run `whisperer meetings finalize N`]*",
                "**Speaker 1** (12:00) wrapping up",
            ]
        );
        rig.act(&fake, show_action("1", None, Some("600"), None));
        assert_eq!(rig.take(), ["**Speaker 1** (00:05) hello there"]);
        rig.act(&fake, show_action("1", None, None, Some("speaker 2")));
        assert_eq!(rig.take(), ["**Speaker 2** (10:30) event schedule talk"]);
        assert_eq!(rig.act(&fake, show_action("1", Some("later"), None, None)), 1);
        assert_eq!(rig.take(), ["bad time 'later': use M:SS, H:MM:SS or seconds"]);
        assert_eq!(rig.act(&fake, show_action("1", Some("99:00"), None, None)), 0);
        assert_eq!(rig.take(), [format!("no turns in {} match", m.id)]);
    }

    fn search_action(query: &str, since: Option<&str>, limit: i64) -> Action {
        let query = query.split(' ').map(String::from).collect();
        Action::Search { query, since: since.map(String::from), limit }
    }

    #[test]
    fn search_finds_meetings_and_numbers_them() {
        let rig = Rig::new();
        let fake = Arc::default();
        let m = rig.new_meeting(when(), Some("Sync"));
        std::fs::write(m.transcript_path(), TRANSCRIPT).unwrap();
        let other = rig.new_meeting(when() + TimeDelta::minutes(5), None);
        std::fs::write(other.transcript_path(), "**Speaker 1** (1:15:00) event schedule again\n").unwrap();
        std::fs::write(other.summary_path(), "## Summary\nWe shipped it.\n").unwrap();
        assert_eq!(rig.act(&fake, search_action("event schedule", None, 10)), 0);
        let out = rig.take();
        assert!(out[0].starts_with("  1  2026-12-21 10:05  We shipped it."), "{out:?}"); // named as in the list
        assert_eq!(out[1], "       [transcript 1:15:00] event schedule again");
        assert!(out.iter().any(|l| l.starts_with("  2  ") && l.ends_with("Sync")));
        rig.act(&fake, search_action("event schedule", None, 1));
        assert_eq!(rig.take().len(), 2);
        rig.act(&fake, search_action("zzzz", None, 10));
        assert_eq!(rig.take(), ["no matches for 'zzzz'"]);
        assert_eq!(rig.act(&fake, search_action("", None, 10)), 1);
        assert!(rig.take()[0].contains("empty query"));
        assert_eq!(rig.act(&fake, search_action("event", Some("nope"), 10)), 1);
        assert!(rig.take()[0].starts_with("bad --since 'nope'"));
    }

    #[test]
    fn since_filters_to_the_minute_and_keeps_numbers() {
        let rig = Rig::new();
        let fake = Arc::default();
        for (ago, title) in [(TimeDelta::days(10), "old"), (TimeDelta::days(2), "mid"), (TimeDelta::minutes(50), "new")]
        {
            let m = rig.new_meeting(now() - ago, Some(title));
            std::fs::write(m.transcript_path(), "**Speaker 1** (00:01) budget\n").unwrap();
        }
        let since = |s: &str| Action::List { since: n(s) };
        assert_eq!(rig.act(&fake, since("7d")), 0);
        let out = rig.take();
        assert!(out.len() == 2 && out[0].starts_with("  1  ") && out[0].contains("new"), "{out:?}");
        assert!(out[1].starts_with("  2  ") && out[1].contains("mid"));
        rig.act(&fake, since("30m"));
        assert_eq!(rig.take(), ["no meetings since 30m"]);
        rig.act(&fake, search_action("budget", Some("1h"), 10));
        assert!(rig.text().contains("new") && !rig.text().contains("mid"));
        rig.take();
        assert_eq!(rig.act(&fake, since("soon")), 1);
        assert_eq!(rig.take(), ["bad --since 'soon': use 7d, 24h, 30m or YYYY-MM-DD"]);
    }

    #[test]
    fn since_takes_durations_and_dates() {
        let at = |v: &str| since_cutoff(v, when()).map(|t| t.to_string());
        assert_eq!(at(" 2W "), Ok("2026-12-07 10:00:00".into()));
        assert_eq!(at("90s"), Ok("2026-12-21 09:58:30".into()));
        assert_eq!(at("2026-12-01"), Ok("2026-12-01 00:00:00".into()));
        assert_eq!(at("20261201"), Ok("2026-12-01 00:00:00".into()));
        for bad in ["d", "1y", "2026-1-1", "99999999999999999999d", "9999999999w"] {
            assert!(at(bad).is_err(), "{bad}");
        }
        assert_eq!(offset_arg("1:02:03"), Ok(3723.0));
        for bad in ["", "1:", ":5", "1:2:3:4", "-1", "ä:00"] {
            assert!(offset_arg(bad).is_err(), "{bad}");
        }
    }

    // ------------------------------------------------------------ You

    /// Chunks where local speaker 0 says "I will send it" and 1 "thanks a lot", merged as two people.
    fn call(rig: &Rig, sides: &[[Side; 2]]) -> Meeting {
        let mut m = rig.new_meeting(when(), Some("Sync"));
        m.ended = Some("2026-12-21T10:30:00".into());
        for (i, sides) in sides.iter().enumerate() {
            save_chunk(&mut m, i as i64 + 1, i as f64 * 60.0, ChunkStatus::Pending);
            done(&mut m, i, vec![segment(0.0, 20.0, 0, "I will send it"), segment(20.0, 40.0, 1, "thanks a lot")]);
            m.chunks[i].sides = (0..).zip(*sides).collect();
        }
        store::save_meta(&m).unwrap();
        m
    }

    fn two_people() -> Arc<Fake> {
        let merge = r#"{"mapping": {"c1:0": "G1", "c1:1": "G2"}}"#;
        Arc::new(Fake { merge_reply: Some(merge.into()), ..Default::default() })
    }

    /// Finalized, with a cleaned-up full stop in transcript.md.
    fn labelled(rig: &Rig, you: Option<Vec<String>>) -> Meeting {
        let mut m = call(rig, &[[Side::Mic, Side::Mic]]);
        m.you = you;
        finalized(&mut m, &options(), &two_people());
        let text = read(m.transcript_path()).replace("I will send it", "I will send it.");
        std::fs::write(m.transcript_path(), text).unwrap();
        m
    }

    #[test]
    fn finalize_never_labels_you_but_keeps_your_choice() {
        for you in [None, Some(vec!["Speaker 2".to_string()]), Some(vec![])] {
            let rig = Rig::new();
            let mut m = call(&rig, &[[Side::Mic, Side::Call]]);
            m.you = you.clone();
            m.speakers = vec![("c1:0".into(), "Speaker 1".into()), ("c1:1".into(), "Speaker 2".into())];
            finalized(&mut m, &options(), &two_people());
            assert_eq!(store::load_meta(&m.path).unwrap().you, you);
            if you.is_none() {
                let text = read(m.transcript_path());
                assert!(text.contains("**Speaker 1** (00:00) I will send it") && !text.contains("**You**"));
            }
        }
    }

    #[test]
    fn you_sets_changes_and_removes_the_label() {
        let rig = Rig::new();
        let m = labelled(&rig, None);
        let you = |who: &[&str]| {
            let speaker = who.iter().map(|s| s.to_string()).collect();
            rig.act(&Arc::default(), Action::You { n: n("1"), speaker })
        };
        assert_eq!(you(&[]), 0);
        assert_eq!(rig.take(), ["Speaker 1: \"I will send it\"", "Speaker 2: \"thanks a lot\""]);
        assert_eq!(you(&["1"]), 0);
        let text = read(m.transcript_path());
        assert!(text.contains("**You** (00:00) I will send it.") && text.contains("**Speaker 2** (00:20)"));
        // The summary still has the old labels.
        assert_eq!(rig.take(), ["Speaker 1 is now You; `whisperer meetings summarize 1` updates the summary too"]);
        assert_eq!(you(&[]), 0);
        assert!(rig.take()[0].starts_with("Speaker 1 (You): "));
        assert_eq!(you(&["Speaker", "2"]), 0);
        let text = read(m.transcript_path());
        assert!(text.contains("**Speaker 1** (00:00) I will send it.") && text.contains("**You** (00:20)"));
        assert_eq!(you(&["none"]), 0);
        assert!(!read(m.transcript_path()).contains("**You**"));
        assert_eq!(rig.only().you, Some(vec![]));
        rig.take();
        for wrong in ["1,7", "speaker", ","] {
            assert_eq!(you(&[wrong]), 1);
            assert_eq!(rig.take(), ["no such speaker; choose from Speaker 1, Speaker 2, or none"]);
        }
    }

    #[test]
    fn asks_which_voice_is_you_only_when_it_is_open() {
        let rig = Rig::new();
        let fake = Arc::new(Fake::default());
        let mut runner = rig.runner(&fake);
        rig.answering(&mut runner, &["2"]);
        let m = labelled(&rig, None);
        runner.ask_you(m.clone());
        let again = rig.only();
        assert_eq!(again.you, Some(vec!["Speaker 2".to_string()]));
        assert!((again.cost_summary - m.cost_summary - 0.002).abs() < 1e-9); // summarized again
        assert_eq!(*lock(&rig.asked), ["Which speaker is you? Number, or Enter to skip: "]);
        assert!(rig.text().contains("  Speaker 1: \"I will send it\"\n"));
        runner.ask_you(again); // answered
        store::delete(&m).unwrap();
        runner.ask_you(rig.new_meeting(when(), None)); // no channel information: no question
        assert_eq!(lock(&rig.asked).len(), 1);
        let rig = Rig::new();
        let mut runner = rig.runner(&fake);
        rig.answering(&mut runner, &[""]);
        let m = labelled(&rig, None);
        runner.ask_you(m); // Enter skips
        assert_eq!((rig.only().you, lock(&rig.asked).len()), (None, 1));
    }

    // ------------------------------------------------------------ pieces

    #[test]
    fn chunks_run_three_minutes_but_leave_room_to_find_a_pause() {
        assert_eq!((min_chunk_s(600.0), min_chunk_s(900.0)), (180.0, 180.0));
        assert_eq!((min_chunk_s(200.0), min_chunk_s(60.0)), (100.0, 30.0));
        assert_eq!((clock(65.9), clock(5999.0), clock(6000.0)), ("1:05".into(), "99:59".into(), "1:40:00".into()));
        assert_eq!((clock(-1.0), clock(f64::NAN)), ("0:00".into(), "0:00".into()));
    }

    #[test]
    fn a_problem_is_new_until_seen_and_again_after_it_was_gone() {
        let mut seen = None;
        let told: Vec<_> = [None, Some("a"), Some("a"), Some("b"), None, Some("b")].map(|p| newly(&mut seen, p)).into();
        assert_eq!(told, [None, Some("a"), None, Some("b"), None, Some("b")]);
    }

    #[test]
    fn a_stall_of_an_hour_takes_19_columns_of_the_bar() {
        let started = Instant::now();
        let span = (started, started + Duration::from_secs(3600));
        let labels = bar_problems(&Status::default(), span, &Health::default(), 0);
        assert_eq!(labels, ["no mic audio: 3600s", "no app audio: 3600s"]);
        assert!(labels.iter().all(|l| l.len() == 19));
        // A clock that seems to go backwards must not end the recording.
        assert!(
            status_line(&Status::default(), (span.1, started), &Health::default(), 0).starts_with("recording 0:00")
        );
    }

    #[test]
    fn alerts_tell_of_every_failed_chunk_and_of_each_problem_once() {
        let started = Instant::now();
        let mut alerts = RecordingAlerts::new(true, || "iTerm", started);
        let ok = (0, None);
        assert!(alerts.of_chunks(ok, ok).is_empty());
        let failed = |n| (n, Some("I/O error: disk full"));
        let told = ["chunk error: I/O error: disk full"];
        assert_eq!(alerts.of_chunks(failed(1), ok), told);
        assert!(alerts.of_chunks(failed(1), ok).is_empty(), "the same one");
        assert_eq!(alerts.of_chunks(failed(2), ok), told, "another chunk, in the same words");
        // The chunker's own aren't hidden by an old one of the pipeline.
        let closed = |n| (n, Some("pipeline is closed"));
        assert_eq!(alerts.of_chunks(failed(2), closed(1)), ["chunk error: pipeline is closed"]);
        assert!(alerts.of_chunks(failed(2), closed(1)).is_empty());
        assert_eq!(alerts.of_chunks(failed(2), closed(2)), ["chunk error: pipeline is closed"]);

        let bad = Health { deaf: true, callback_errors: 1, callback_error: "odd buffer".into(), ..Health::default() };
        let more = Health { callback_errors: 2, ..bad.clone() };
        let looks = [&bad, &more, &Health::default(), &bad].map(|h| alerts.of_health(h, started));
        assert_eq!(
            looks,
            [
                vec![deaf_advice("iTerm"), "capture error: odd buffer".into()],
                vec![],
                vec![],
                vec![deaf_advice("iTerm")]
            ]
        );
        assert!(alerts.deaf);

        // The status line has the rest.
        let mut plain = RecordingAlerts::new(false, || "iTerm", started);
        let bad = Health { mute: true, ..bad };
        assert_eq!(plain.of_health(&bad, started), [deaf_advice("iTerm")]);
        assert!(plain.of_chunks(failed(1), closed(1)).is_empty());
    }

    #[test]
    fn each_problem_has_its_own_label_in_the_bar() {
        let started = Instant::now();
        let at = |s| started + Duration::from_secs(s);
        let channel = |last, problem: Option<&str>| ChannelHealth {
            last_buffer: Some(at(last)),
            problem: problem.map(str::to_owned),
        };
        let fine = || Health { mic: channel(60, None), system: channel(60, None), ..Health::default() };
        let labels = |error: Option<&str>, health: &Health, skew_dropped| {
            let st = Status { error: error.map(str::to_owned), ..Status::default() };
            bar_problems(&st, (started, at(60)), health, skew_dropped)
        };
        assert_eq!(labels(Some("disk full"), &fine(), 0), ["chunk error"]);
        assert!(labels(Some(""), &fine(), 0).is_empty());
        assert_eq!(labels(None, &fine(), 24_000), ["1.5s audio dropped"]);
        let late = format!("{UNRESPONSIVE} (microphone)");
        for (health, expected) in [
            (fine(), None),
            (Health { mic: channel(51, Some("in use")), ..fine() }, None), // 9 s: not yet, and it can wait
            (Health { mic: channel(50, Some("in use")), ..fine() }, Some("no mic audio: 10s")),
            (Health { system: channel(48, None), ..fine() }, Some("no app audio: 12s")),
            (Health { system: ChannelHealth::default(), ..fine() }, Some("no app audio: 60s")), // since the start
            (Health { mic: channel(60, Some(&late)), ..fine() }, Some("mic unresponsive")),
            (Health { system: channel(60, Some(UNRESPONSIVE)), ..fine() }, Some("app unresponsive")),
            (Health { system: channel(50, Some(UNRESPONSIVE)), ..fine() }, Some("no app audio: 10s")),
            (Health { deaf: true, ..fine() }, Some("apps silent")),
            (Health { mute: true, ..fine() }, Some("mic muted?")),
            (Health { callback_errors: 1, ..fine() }, Some("1 capture error")),
            (Health { callback_errors: 2, ..fine() }, Some("2 capture errors")),
        ] {
            assert_eq!(labels(None, &health, 0), Vec::from_iter(expected), "{health:?}");
        }
        let all = Health {
            mic: channel(40, None),
            system: channel(60, Some(UNRESPONSIVE)),
            deaf: true,
            mute: true,
            callback_errors: 3,
            ..Health::default()
        };
        assert_eq!(
            labels(Some("disk full"), &all, 16_000),
            [
                "chunk error",
                "no mic audio: 20s",
                "app unresponsive",
                "apps silent",
                "mic muted?",
                "3 capture errors",
                "1.0s audio dropped",
            ]
        );
    }

    #[test]
    fn status_line_is_one_line_and_reports_trouble() {
        let st = Status {
            done: 1,
            failed: 1,
            lost: 2,
            last_text: Some(format!("two\nlines\r\nhere {}", "ä".repeat(80))),
            last_age_s: Some(3.9),
            error: Some("chunk 4 not saved: disk full".into()),
            ..Default::default()
        };
        let started = Instant::now();
        let at = |s| started + Duration::from_secs_f64(s);
        let channel = |last, problem: Option<&str>| ChannelHealth {
            last_buffer: Some(at(last)),
            problem: problem.map(str::to_owned),
        };
        let lossy = Health {
            mic: channel(52.6, Some("none is connected")),
            system: channel(62.0, Some("not shown until it matters")),
            deaf: true,
            callback_errors: 3,
            callback_error: "odd buffer".into(),
            ..Health::default()
        };
        let line = status_line(&st, (started, at(65.0)), &lossy, 32000);
        assert!(!line.contains('\n') && !line.contains('\r'));
        assert!(line.starts_with("recording 1:05 · chunks 1 done, 0 pending, 1 failed, 2 LOST · last 3s ago: \""));
        assert!(line.contains(&format!("\"two lines here {}\" · error: chunk 4", "ä".repeat(45))), "{line}");
        assert!(
            line.ends_with(
                " · no mic audio: 12s (none is connected) · \
                 apps are silent (check Screen & System Audio Recording) · \
                 capture errors: 3 (last: odd buffer) · 2.0s of late audio dropped"
            ),
            "{line}"
        );
        let one_sided = Health { mic: channel(65.0, None), ..Health::default() };
        let line = status_line(&Status::default(), (started, at(65.0)), &one_sided, 0);
        assert!(line.ends_with("0 pending · no app audio: 65s"), "never any counts from the start: {line}");
        // Told although both sides still deliver, unlike other problems.
        let hung = Health {
            mic: channel(64.9, Some("CoreAudio isn't responding")),
            system: channel(64.9, Some("no tap")),
            ..Health::default()
        };
        let line = status_line(&Status::default(), (started, at(65.0)), &hung, 0);
        assert!(line.ends_with("0 pending · mic: CoreAudio isn't responding"), "{line}");
        let line = status_line(&Status::default(), (started, at(80.0)), &hung, 0);
        assert!(
            line.contains(" · no mic audio: 15s (CoreAudio isn't responding) · no app audio: 15s (no tap)"),
            "{line}"
        );
        let muted = Health { mute: true, ..Health::default() };
        let line = status_line(&Status::default(), (started, at(5.0)), &muted, 0);
        assert!(line.ends_with("0 pending · mic silent (muted?)"), "{line}");
        let fine = status_line(&Status::default(), (started, at(5.0)), &Health::default(), 0);
        assert_eq!(fine, "recording 0:05 · chunks 0 done, 0 pending");
    }

    #[test]
    fn status_redraws_in_place_on_a_tty() {
        let rig = Rig::new();
        let console = rig.console(true, false);
        console.status("recording 0:02");
        console.status("recording 0:04");
        console.say("done");
        assert_eq!(rig.text(), "\rrecording 0:02\x1b[K\rrecording 0:04\x1b[K\ndone\n");
    }

    #[derive(clap::Parser, Debug)]
    enum Top {
        Meetings(MeetingsArgs),
    }

    fn parse(args: &str) -> Result<Option<Action>, clap::Error> {
        let argv = ["whisperer", "meetings"].into_iter().chain(args.split_whitespace());
        Top::try_parse_from(argv).map(|Top::Meetings(m)| m.action)
    }

    #[test]
    fn arguments_parse_as_before() {
        let ok = |args: &str| parse(args).unwrap().unwrap();
        assert_eq!(parse("").unwrap(), None);
        assert_eq!(
            ok("start --title x -d AirPods --events"),
            Action::Start { title: n("x"), device: n("AirPods"), events: true }
        );
        assert_eq!(ok("list --since 7d"), Action::List { since: n("7d") });
        assert_eq!(
            ok("show latest --from 10:30 --to 1:00:00 --speaker Anna"),
            show_action("latest", Some("10:30"), Some("1:00:00"), Some("Anna"))
        );
        assert_eq!(ok("search event schedule --since 7d --limit 3"), search_action("event schedule", Some("7d"), 3));
        assert_eq!(ok("search x"), search_action("x", None, 10));
        assert_eq!(ok("finalize 2"), Action::Finalize { n: n("2") });
        assert_eq!(ok("finalize"), Action::Finalize { n: None });
        assert_eq!(ok("delete 2 -y"), Action::Delete { n: n("2"), yes: true });
        assert_eq!(ok("delete 2 --yes"), Action::Delete { n: n("2"), yes: true });
        assert_eq!(ok("you 2 Speaker 1"), Action::You { n: n("2"), speaker: vec!["Speaker".into(), "1".into()] });
        assert_eq!(ok("help finalize"), Action::Help { action: n("finalize") });
        assert!(parse("record").is_err() && parse("search").is_err());
    }

    #[test]
    fn every_action_has_both_help_texts() {
        use clap::CommandFactory;
        let top = Top::command();
        let meetings = top.find_subcommand("meetings").unwrap();
        let actions: Vec<&str> = meetings.get_subcommands().map(|c| c.get_name()).collect();
        let mut helped: Vec<&str> = HELP.iter().map(|h| h.0).collect();
        let mut listed = actions.clone();
        helped.sort_unstable();
        listed.sort_unstable();
        assert_eq!(listed, helped);
        assert!(meetings.get_subcommands().all(|c| c.get_about().is_some()));
    }
}
