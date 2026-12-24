//! `whisperer record`: bench samples with reference transcripts.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};

use super::args::RecordArgs;
use super::run::{device_label, find_device, pick_device};
use super::{Io, keyterms_from, use_keyterms};
use crate::config::Config;
use crate::engine::{MIN_SECONDS, Mic, save_clip};
use crate::openrouter::{Api, Remote, SttRequest};
use crate::recorder::Recorder;

/// What the clips of a session are drafted with, and where they go.
struct Session {
    dir: PathBuf,
    /// The request for a draft transcript.
    draft: SttRequest,
}

pub(super) fn record(config: &Config, args: &RecordArgs, io: &mut Io) -> Result<i32> {
    let session = session(config, args)?;
    let device = pick_device(config, args.mic.device.as_deref(), args.mic.choose_device, io)?;
    quit_on_interrupt();
    dialogue(&session, device, &Recorder::new(), &Api::live(config), io)?;
    Ok(0)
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

extern "C" fn quit(_: libc::c_int) {
    // Only async-signal-safe calls here. Leaving also stops a running recording.
    unsafe {
        libc::write(libc::STDOUT_FILENO, b"\n".as_ptr().cast(), 1);
        libc::_exit(0);
    }
}

/// Ctrl+C ends the session wherever it is. Nothing needs saving: a clip is only written once you
/// have decided what to keep.
fn quit_on_interrupt() {
    // SAFETY: the handler only writes and exits.
    unsafe { libc::signal(libc::SIGINT, quit as *const () as libc::sighandler_t) };
}

fn dialogue(session: &Session, device: Option<String>, mic: &dyn Mic, remote: &dyn Remote, io: &mut Io) -> Result<()> {
    let result = clips(session, device, mic, remote, io);
    if mic.recording() {
        mic.stop().map_err(|e| anyhow!(e))?;
    }
    result?;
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
        save(session, &wav, &reference, &draft, io)?;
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
    fs::write(&text, format!("{words}\n")).with_context(|| format!("could not write {}", text.display()))?;
    writeln!(io.out, "  saved {} and {}\n", name(&clip), name(&text))?;
    Ok(())
}

#[cfg(test)]
mod tests {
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
    }

    impl Mic for FakeMic {
        fn start(&self, device: Option<&InputDevice>) -> Result<(), String> {
            *lock(&self.recording) = true;
            lock(&self.used).push(device.map(|d| d.name.clone()));
            Ok(())
        }
        fn stop(&self) -> Result<(Vec<u8>, f64), String> {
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

    fn run(typed: &str, seconds: f64, remote: FakeRemote) -> Ran {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let args = RecordArgs {
            hints: Default::default(),
            mic: Default::default(),
            draft_model: None,
            dir: Some(dir.path().join("clips")),
        };
        let session = session(&config, &args).unwrap();
        let mic = FakeMic { seconds, ..Default::default() };
        let (mut input, mut out) = (typed.as_bytes(), Vec::new());
        let mut io = Io { input: &mut input, out: &mut out, tty: true, inputs: &usb };
        dialogue(&session, None, &mic, &remote, &mut io).unwrap();
        let mut files: Vec<_> = fs::read_dir(&session.dir)
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().path())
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
