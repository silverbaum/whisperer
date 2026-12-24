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
        // Without Accessibility macOS silently drops the simulated keys, and the paste routine would
        // then restore the old clipboard: the text would be lost. Leave it on the clipboard
        // instead and say so.
        if !permissions::granted(Permission::Accessibility) {
            self.typer.copy(text).map_err(InsertError::Failed)?;
            return Err(InsertError::NeedsPermission(format!(
                "Copied to the clipboard, press ⌘V. To paste automatically, give {} Accessibility permission.",
                permissions::host_app()
            )));
        }
        self.typer.insert(text, method).map_err(InsertError::Failed)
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

/// Hold an exclusive lock on `name` in the cache directory for as long as the result lives; None if
/// someone else already holds it. The file has our process id in it.
pub fn instance_lock(config: &Config, name: &str) -> std::io::Result<Option<util::FileLock>> {
    use std::io::Write;
    util::make_dirs(&config.paths.cache_dir, 0o755)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false) // not ours yet: the holder's process id is in it
        .open(config.paths.cache_dir.join(name))?;
    let Some(mut lock) = util::try_flock(file)? else { return Ok(None) };
    lock.0.set_len(0)?;
    write!(lock.0, "{}", std::process::id())?;
    Ok(Some(lock))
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
}
