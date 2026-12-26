//! `whisperer record`: bench samples with reference transcripts.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};

use super::args::{MicArgs, RecordArgs};
use super::run::{device_label, find_device};
use super::{Io, keyterms_from, use_keyterms};
use crate::config::Config;
use crate::engine::{MIN_SECONDS, Mic, save_clip};
use crate::openrouter::{Api, Remote, SttRequest};
use crate::recorder::Recorder;
use crate::util::write_private;

/// What the clips of a session are drafted with, and where they go.
struct Session {
    dir: PathBuf,
    /// The request for a draft transcript.
    draft: SttRequest,
}

pub(super) fn record(config: &Config, args: &RecordArgs, io: &mut Io) -> Result<i32> {
    let session = session(config, args)?;
    let device = session_device(config, &args.mic, io)?;
    quit_on_interrupt();
    dialogue(&session, device, &Recorder::new(), &Api::live(config), io)?;
    Ok(0)
}

/// The microphone for this session: what is picked with --choose-device, else the flag, else the
/// configured one. Unlike `whisperer run`, this never saves it.
fn session_device(config: &Config, mic: &MicArgs, io: &mut Io) -> Result<Option<String>> {
    let flag = mic.device.clone().filter(|d| !d.is_empty());
    let spec = flag.map_or_else(|| config.str("device"), |d| Ok(Some(d)))?;
    let choice = if mic.choose_device { io.choose(spec.as_deref())? } else { None };
    Ok(choice.or(spec))
}

fn session(config: &Config, args: &RecordArgs) -> Result<Session> {
    let hints = &args.hints;
    let terms = keyterms_from(config, hints)?;
    let or_config = |flag: &Option<String>, key| flag.clone().map_or_else(|| config.str(key), |v| Ok(Some(v)));
    Ok(Session {
        dir: args.dir.clone().unwrap_or_else(|| config.paths.samples_dir()),
        draft: SttRequest {
            model: or_config(&args.draft_model, "draft_model")?.unwrap_or_default(),
            audio_format: "wav".into(),
            language: or_config(&hints.language, "language")?,
            keyterms: if use_keyterms(config, hints)? { terms } else { vec![] },
            prompt: or_config(&hints.prompt, "prompt")?,
            data_policy: or_config(&hints.data_policy, "data_policy")?.unwrap_or_default(),
            timeout: std::time::Duration::from_secs(120),
        },
    })
}

/// A clip is being written: Ctrl+C has to wait.
static SAVING: AtomicBool = AtomicBool::new(false);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn quit(_: libc::c_int) {
    // Set first and then looked at, the other way round than in `uninterrupted`: whichever comes
    // first, one of the two leaves.
    INTERRUPTED.store(true, Ordering::SeqCst);
    if !SAVING.load(Ordering::SeqCst) {
        leave();
    }
}

fn leave() -> ! {
    // Only async-signal-safe calls here. Leaving also stops a running recording.
    unsafe {
        libc::write(libc::STDOUT_FILENO, b"\n".as_ptr().cast(), 1);
        libc::_exit(0);
    }
}

/// Do `work` to its end, and only then leave if Ctrl+C was pressed meanwhile. If `work` returns an
/// error, return it instead of silently exiting 0 so the failure is still reported.
fn uninterrupted<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    SAVING.store(true, Ordering::SeqCst);
    if INTERRUPTED.load(Ordering::SeqCst) {
        leave();
    }
    let done = work();
    SAVING.store(false, Ordering::SeqCst);
    if done.is_ok() && INTERRUPTED.load(Ordering::SeqCst) {
        leave();
    }
    done
}

/// Ctrl+C ends the session wherever it is, except while a clip is written. Nothing else needs
/// saving: that only happens once you have decided what to keep.
fn quit_on_interrupt() {
    // SAFETY: the handler only writes and exits.
    unsafe { libc::signal(libc::SIGINT, quit as *const () as libc::sighandler_t) };
}

fn dialogue(session: &Session, device: Option<String>, mic: &dyn Mic, remote: &dyn Remote, io: &mut Io) -> Result<()> {
    let result = clips(session, device, mic, remote, io);
    let stopped = if mic.recording() { mic.stop().map(drop).map_err(|e| anyhow!(e)) } else { Ok(()) };
    result.and(stopped)?; // what went wrong first is what matters
    writeln!(io.out)?;
    Ok(())
}

/// Until the input ends.
fn clips(session: &Session, mut device: Option<String>, mic: &dyn Mic, remote: &dyn Remote, io: &mut Io) -> Result<()> {
    writeln!(
        io.out,
        "Input: {}\nSaving to {}\nDrafts by {}: correct them to exactly what you said.\n\
         Enter starts, Enter stops, 'd' changes the microphone. Ctrl+C to quit.\n",
        device_label(device.as_deref(), &(io.inputs)()),
        session.dir.display(),
        session.draft.model,
    )?;
    loop {
        let Some(answer) = io.ask("▶ Enter to record, 'd' + Enter changes the microphone… ")? else {
            return Ok(());
        };
        if answer.to_lowercase() == "d" {
            device = io.choose(device.as_deref())?.or(device);
            let label = device_label(device.as_deref(), &(io.inputs)());
            writeln!(io.out, "Input: {label} (this session only)\n")?;
            continue;
        }
        let found = find_device(device.as_deref(), &(io.inputs)());
        mic.start(found.as_ref()).map_err(|e| anyhow!(e))?;
        if io.ask("● recording — Enter to stop ")?.is_none() {
            return Ok(());
        }
        let (wav, seconds) = mic.stop().map_err(|e| anyhow!(e))?;
        if seconds < MIN_SECONDS {
            writeln!(io.out, "  too short, discarded\n")?;
            continue;
        }
        let draft = match remote.transcribe(&wav, &session.draft) {
            Ok(transcript) => transcript.text,
            Err(e) => {
                writeln!(io.out, "  (draft transcription failed: {e})")?;
                String::new()
            }
        };
        writeln!(io.out, "  {seconds:.1}s recorded\n  draft: {draft}")?;
        let Some(reference) = io.ask(
            "  reference — Enter keeps the draft, or type the exact words you said; \
             '-' saves the audio only, 'x' deletes the clip: ",
        )?
        else {
            return Ok(());
        };
        if reference.to_lowercase() == "x" {
            writeln!(io.out, "  deleted, nothing saved\n")?;
            continue;
        }
        uninterrupted(|| save(session, &wav, &reference, &draft, io))?;
    }
}

fn save(session: &Session, wav: &[u8], reference: &str, draft: &str, io: &mut Io) -> Result<()> {
    let clip = save_clip(&session.dir, wav)
        .with_context(|| format!("could not save the clip in {}", session.dir.display()))?;
    let name = |p: &std::path::Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
    if reference == "-" {
        writeln!(io.out, "  saved {}, no reference\n", name(&clip))?;
        return Ok(());
    }
    let text = clip.with_extension("txt");
    let words = if reference.is_empty() { draft } else { reference };
    write_private(&text, format!("{words}\n").as_bytes())
        .with_context(|| format!("could not write {}", text.display()))?;
    writeln!(io.out, "  saved {} and {}\n", name(&clip), name(&text))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    use super::*;
    use crate::devices::InputDevice;
    use crate::openrouter::{ApiError, Transcript};
    use crate::util::lock;

    #[derive(Default)]
    struct FakeMic {
        recording: Mutex<bool>,
        /// The device of every start.
        used: Mutex<Vec<Option<String>>>,
        seconds: f64,
        /// Why stopping fails.
        broken: Option<&'static str>,
    }

    impl Mic for FakeMic {
        fn start(&self, device: Option<&InputDevice>) -> Result<(), String> {
            *lock(&self.recording) = true;
            lock(&self.used).push(device.map(|d| d.name.clone()));
            Ok(())
        }
        fn stop(&self) -> Result<(Vec<u8>, f64), String> {
            if let Some(why) = self.broken {
                return Err(why.into());
            }
            *lock(&self.recording) = false;
            Ok((b"RIFF-wav".to_vec(), self.seconds))
        }
        fn recording(&self) -> bool {
            *lock(&self.recording)
        }
        fn level(&self) -> f32 {
            0.0
        }
        fn peak(&self) -> u32 {
            0
        }
        fn abandon(&self) {}
    }

    struct FakeRemote(Result<&'static str, &'static str>);

    impl Remote for FakeRemote {
        fn transcribe(&self, _: &[u8], req: &SttRequest) -> Result<Transcript, ApiError> {
            assert_eq!((req.model.as_str(), req.audio_format.as_str()), (crate::DRAFT_MODEL, "wav"));
            self.0.map(|text| Transcript { text: text.into(), ..Default::default() }).map_err(ApiError::new)
        }
    }

    fn usb() -> Vec<InputDevice> {
        vec![InputDevice { id: 1, name: "USB Mic".into(), channels: 1, is_default: false, uid: "u".into() }]
    }

    struct Ran {
        /// (name without the timestamp's extension, extension, contents), oldest first.
        files: Vec<(String, String)>,
        out: String,
        used: Vec<Option<String>>,
        recording: bool,
    }

    fn record_args(dir: PathBuf) -> RecordArgs {
        RecordArgs { hints: Default::default(), mic: Default::default(), draft_model: None, dir: Some(dir) }
    }

    fn run(typed: &str, seconds: f64, remote: FakeRemote) -> Ran {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let args = record_args(dir.path().join("clips"));
        let session = session(&config, &args).unwrap();
        let mic = FakeMic { seconds, ..Default::default() };
        let (mut input, mut out) = (typed.as_bytes(), Vec::new());
        let mut io = Io { input: &mut input, out: &mut out, tty: true, inputs: &usb };
        dialogue(&session, None, &mic, &remote, &mut io).unwrap();
        let mut files: Vec<_> = fs::read_dir(&session.dir)
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().path())
            .inspect(|p| assert_eq!(fs::metadata(p).unwrap().permissions().mode() & 0o777, 0o600, "{}", p.display()))
            .map(|p| (p.extension().unwrap().to_string_lossy().into_owned(), fs::read_to_string(p).unwrap()))
            .collect();
        files.sort();
        assert!(!config.paths.config_file().exists(), "a session never saves its microphone");
        Ran { files, out: String::from_utf8(out).unwrap(), used: lock(&mic.used).clone(), recording: mic.recording() }
    }

    fn file(ext: &str, contents: &str) -> (String, String) {
        (ext.into(), contents.into())
    }

    #[test]
    fn x_deletes_the_clip_before_anything_is_saved() {
        let ran = run("\n\n X \n", 2.0, FakeRemote(Ok("the draft")));
        assert_eq!(ran.files, []);
        assert!(ran.out.contains("  2.0s recorded\n  draft: the draft\n"), "{}", ran.out);
        assert!(ran.out.contains("  deleted, nothing saved\n\n"));
        assert!(ran.out.ends_with("changes the microphone… \n"));
    }

    #[test]
    fn enter_keeps_the_draft_dash_keeps_audio_only_and_text_is_the_reference() {
        let ran = run("\n\n\n\n\n-\n\n\n tarkat sanat \n", 2.0, FakeRemote(Ok("the draft")));
        assert_eq!(
            ran.files,
            [
                file("txt", "tarkat sanat\n"),
                file("txt", "the draft\n"),
                file("wav", "RIFF-wav"),
                file("wav", "RIFF-wav"),
                file("wav", "RIFF-wav"),
            ]
        );
        assert!(ran.out.contains(".wav, no reference\n\n"));
        assert!(ran.out.contains(".txt\n\n"));
    }

    #[test]
    fn d_switches_the_microphone_for_the_session() {
        let ran = run("d\n1\n\n\nx\n", 2.0, FakeRemote(Ok("")));
        assert_eq!(ran.used, [Some("USB Mic".into())]);
        assert!(ran.out.contains("Input: system default (none)\n"));
        assert!(ran.out.contains("Input: USB Mic (this session only)\n\n"));
    }

    #[test]
    fn the_device_of_the_session_is_never_saved() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let device = |config: &Config, flag: Option<&str>, choose_device, typed: &str| {
            let (mut input, mut out) = (typed.as_bytes(), Vec::new());
            // Two microphones: `whisperer run` would ask on its first launch.
            let two = || [usb(), usb()].concat();
            let mut io = Io { input: &mut input, out: &mut out, tty: true, inputs: &two };
            let mic = MicArgs { device: flag.map(String::from), choose_device };
            let device = session_device(config, &mic, &mut io).unwrap();
            let out = String::from_utf8(out).unwrap();
            assert!(!out.contains("Save as default?") && (choose_device || out.is_empty()), "{out}");
            device
        };
        assert_eq!(device(&config, None, false, ""), None);
        assert_eq!(device(&config, Some("air"), false, "").as_deref(), Some("air"));
        assert_eq!(device(&config, None, true, "1\ny\n").as_deref(), Some("USB Mic"));
        assert_eq!(device(&config, Some("air"), true, "\n").as_deref(), Some("air"), "Enter keeps the current one");
        assert!(!config.paths.config_file().exists());

        config.set_value("device", Some(&crate::config::Value::Str("Desk".into()))).unwrap();
        let before = fs::read(config.paths.config_file()).unwrap();
        assert_eq!(device(&config, Some(""), false, "").as_deref(), Some("Desk"));
        assert_eq!(device(&config, None, true, "1\ny\n").as_deref(), Some("USB Mic"));
        assert_eq!(fs::read(config.paths.config_file()).unwrap(), before);
    }

    #[test]
    fn the_first_error_is_reported_when_stopping_fails_too() {
        /// Fails once the recording runs.
        struct Gone(Vec<u8>);
        impl std::io::Write for Gone {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.extend_from_slice(data);
                let recording = String::from_utf8_lossy(&self.0).contains("● recording");
                if recording { Err(std::io::Error::other("the terminal is gone")) } else { Ok(data.len()) }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let session = session(&Config::for_test(dir.path()), &record_args(dir.path().into())).unwrap();
        let mic = FakeMic { broken: Some("stop failed"), ..Default::default() };
        let error = |out: &mut dyn std::io::Write| {
            let mut io = Io { input: &mut "\n".as_bytes(), out, tty: true, inputs: &usb };
            dialogue(&session, None, &mic, &FakeRemote(Ok("")), &mut io).unwrap_err().to_string()
        };
        assert_eq!(error(&mut Gone(Vec::new())), "the terminal is gone");
        assert_eq!(error(&mut Vec::new()), "stop failed", "with nothing before it");
    }

    /// In a process of its own: this test binary again, running only this test.
    #[test]
    fn ctrl_c_waits_for_a_clip_to_be_written() {
        const FILE: &str = "WHISPERER_INTERRUPT_TEST";
        if let Some(file) = std::env::var_os(FILE) {
            quit_on_interrupt();
            let _ = uninterrupted(|| {
                unsafe { libc::raise(libc::SIGINT) };
                fs::write(&file, "whole").unwrap();
                Ok(())
            });
            panic!("still running after Ctrl+C");
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clip");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli::record::tests::ctrl_c_waits_for_a_clip_to_be_written"])
            .env(FILE, &file)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
        assert_eq!(fs::read_to_string(&file).unwrap(), "whole");
    }

    #[test]
    fn short_clips_and_failed_drafts() {
        let ran = run("\n\n", 0.1, FakeRemote(Ok("")));
        assert!(ran.out.contains("  too short, discarded\n\n"));
        assert_eq!(ran.files, []);
        let ran = run("\n\n\n", 1.0, FakeRemote(Err("offline")));
        assert!(ran.out.contains("  (draft transcription failed: offline)\n  1.0s recorded\n  draft: \n"));
        assert_eq!(ran.files, [file("txt", "\n"), file("wav", "RIFF-wav")]);
    }

    #[test]
    fn the_end_of_the_input_stops_a_running_recording_and_saves_nothing() {
        for typed in ["\n", "\n\n"] {
            let ran = run(typed, 2.0, FakeRemote(Ok("d")));
            assert!(!ran.recording);
            assert_eq!(ran.files, []);
            assert!(ran.out.ends_with('\n'));
        }
    }
}
