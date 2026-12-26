//! The engine's [`World`]: the network, the keyboard and the clipboard as they really are.

use std::path::PathBuf;
use std::sync::Arc;

use crate::cleanup::{self, CleanupRequest, CleanupResult};
use crate::config::Config;
use crate::devices::{self, InputDevice};
use crate::engine::{Callback, InsertError, Listener, World};
use crate::openrouter::{Api, ApiError, Remote, SttRequest, Transcript};
use crate::permissions::{self, Permission};
use crate::sounds::{self, Sound};
use crate::typer::Typer;
use crate::{hotkey, util};

pub struct Live {
    pub api: Api,
    pub typer: Typer,
    cache_dir: PathBuf,
}

impl Live {
    pub fn new(config: &Config) -> Arc<Self> {
        Arc::new(Live { api: Api::live(config), typer: Typer::default(), cache_dir: config.paths.cache_dir.clone() })
    }
}

impl World for Live {
    fn transcribe(&self, audio: &[u8], req: &SttRequest) -> Result<Transcript, ApiError> {
        self.api.transcribe(audio, req)
    }
    fn cleanup(&self, text: &str, req: &CleanupRequest) -> CleanupResult {
        cleanup::cleanup(&self.api, text, req)
    }
    fn insert(&self, text: &str, method: &str) -> Result<(), InsertError> {
        insert_with_permission(
            text,
            method,
            permissions::granted(Permission::Accessibility),
            permissions::host_app,
            |t| self.typer.copy(t),
            |t, m| self.typer.insert(t, m),
        )
    }
    fn copy(&self, text: &str) -> Result<(), String> {
        self.typer.copy(text)
    }
    fn resolve_device(&self, spec: Option<&str>) -> Option<InputDevice> {
        devices::resolve(spec)
    }
    fn listen(
        &self,
        spec: &str,
        on_activate: Callback,
        on_deactivate: Option<Callback>,
    ) -> Result<Box<dyn Listener>, String> {
        hotkey::listen(spec, on_activate, on_deactivate)
    }
    fn play(&self, sound: Sound) {
        sounds::play(&self.cache_dir, sound);
    }
    fn host_app(&self) -> String {
        permissions::host_app().into()
    }
}

fn insert_with_permission<'a>(
    text: &str,
    method: &str,
    has_accessibility: bool,
    host_app: impl FnOnce() -> &'a str,
    copy: impl FnOnce(&str) -> Result<(), String>,
    insert: impl FnOnce(&str, &str) -> Result<(), String>,
) -> Result<(), InsertError> {
    if text.is_empty() {
        return Ok(());
    }
    // Without Accessibility macOS silently drops the simulated keys, and the paste routine would
    // then restore the old clipboard: the text would be lost. Leave it on the clipboard
    // instead and say so.
    if !has_accessibility {
        copy(text).map_err(InsertError::Failed)?;
        return Err(InsertError::NeedsPermission(format!(
            "Copied to the clipboard, press ⌘V. To paste automatically, give {} Accessibility permission.",
            host_app()
        )));
    }
    insert(text, method).map_err(InsertError::Failed)
}

/// Hold an exclusive lock on `name` in the cache directory for as long as the result lives; None if
/// someone else already holds it. The file has our process id in it.
pub fn instance_lock(config: &Config, name: &str) -> std::io::Result<Option<util::FileLock>> {
    use std::io::Write;
    use std::time::Duration;
    util::make_dirs(&config.paths.cache_dir, 0o755)?;
    let path = config.paths.cache_dir.join(name);
    for attempt in 0..5 {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false) // not ours yet: the holder's process id is in it
            .open(&path)?;
        if let Some(mut lock) = util::try_flock(file)? {
            lock.0.set_len(0)?;
            write!(lock.0, "{}", std::process::id())?;
            return Ok(Some(lock));
        }
        if attempt + 1 < 5 {
            std::thread::sleep(Duration::from_millis(20)); // it may only have been a `recording_now` probe
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_instance_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let held = instance_lock(&config, "run.lock").unwrap().unwrap();
        assert!(instance_lock(&config, "run.lock").unwrap().is_none());
        assert!(instance_lock(&config, "meeting.lock").unwrap().is_some());
        let text = std::fs::read_to_string(config.paths.cache_dir.join("run.lock")).unwrap();
        assert_eq!(text, std::process::id().to_string());
        drop(held);
        assert!(instance_lock(&config, "run.lock").unwrap().is_some());
    }

    #[test]
    fn instance_lock_waits_out_a_brief_shared_probe() {
        use std::os::fd::AsRawFd;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        util::make_dirs(&config.paths.cache_dir, 0o755).unwrap();
        let path = config.paths.cache_dir.join("meeting.lock");
        let probe =
            std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).unwrap();
        assert_eq!(unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) }, 0);
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(probe);
        });
        assert!(instance_lock(&config, "meeting.lock").unwrap().is_some());
        holder.join().unwrap();
    }

    #[test]
    fn insert_with_permission_handles_granted_denied_and_empty_text() {
        // Empty text never touches clipboard or paste regardless of permission.
        let res = insert_with_permission(
            "",
            "paste",
            false,
            || panic!("host_app not needed"),
            |_| panic!("copy not called"),
            |_, _| panic!("insert not called"),
        );
        assert!(res.is_ok());

        // Granted Accessibility delegates to insert and propagates errors as Failed.
        let mut seen = None;
        let res = insert_with_permission(
            "hello",
            "type",
            true,
            || panic!("host_app not needed"),
            |_| panic!("copy not called"),
            |t, m| {
                seen = Some((t.to_string(), m.to_string()));
                Ok(())
            },
        );
        assert!(res.is_ok());
        assert_eq!(seen, Some(("hello".into(), "type".into())));

        let res = insert_with_permission(
            "hello",
            "paste",
            true,
            || "Ghostty",
            |_| panic!("copy not called"),
            |_, _| Err("paste failed".into()),
        );
        assert!(matches!(res, Err(InsertError::Failed(ref msg)) if msg == "paste failed"));

        // Denied Accessibility copies to clipboard and returns NeedsPermission naming the host app.
        let mut copied = None;
        let res = insert_with_permission(
            "secret text",
            "paste",
            false,
            || "Ghostty",
            |t| {
                copied = Some(t.to_string());
                Ok(())
            },
            |_, _| panic!("insert not called without permission"),
        );
        assert_eq!(copied.as_deref(), Some("secret text"));
        assert!(matches!(res, Err(InsertError::NeedsPermission(ref msg)) if msg.contains("Ghostty")));

        // Copy failure under denied Accessibility propagates as Failed.
        let res = insert_with_permission(
            "hello",
            "paste",
            false,
            || "Ghostty",
            |_| Err("clipboard refused".into()),
            |_, _| panic!("insert not called"),
        );
        assert!(matches!(res, Err(InsertError::Failed(ref msg)) if msg == "clipboard refused"));
    }
}
