//! What the dashboard asks of macOS and the network beyond the engine's `World`, so that tests can
//! run every screen without either.

use std::any::Any;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use crate::catalog::{self, ModelInfo, Source};
use crate::config::Config;
use crate::credentials::{Credentials, KeyCheck, KeyOrigin, check_api_key};
use crate::devices::{self, InputDevice};
use crate::meeting::session::{self, MeetingSession, SessionEvent, State};
use crate::permissions::{self, Permission};
use crate::update::{self, Check, UpdateError};
use crate::world::Live;

pub trait System: Send + Sync {
    fn granted(&self, p: Permission) -> bool;
    /// Show macOS's prompt or open System Settings at the right place.
    fn request(&self, p: Permission);
    /// The app macOS asks permissions for.
    fn host_app(&self) -> String;

    fn list_inputs(&self) -> Vec<InputDevice>;
    /// Calls `on_change` from another thread until the result is dropped.
    fn watch_inputs(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Box<dyn Any>;

    fn api_key(&self) -> Option<(String, KeyOrigin)>;
    fn check_key(&self, key: &str) -> KeyCheck;
    fn save_key(&self, key: &str) -> Result<(), String>;

    fn fetch_models(&self, kind: catalog::Kind) -> (Vec<ModelInfo>, Source);

    /// Open a file in its default app, or show it in Finder.
    fn open(&self, path: &Path, reveal: bool) -> Result<(), String>;

    fn check_update(&self) -> Result<Check, UpdateError>;
    fn install_update(&self, found: &Check) -> Result<String, UpdateError>;

    fn meeting(&self, on_event: Box<dyn Fn(SessionEvent) + Send + Sync>) -> Box<dyn MeetingControl>;
    /// Write a meeting's summary again; blocks. (Whether it worked, the last thing it said.)
    fn summarize(&self, meeting_id: &str) -> (bool, String);
    /// Retry failed chunks and rewrite transcript and summary; blocks.
    fn finalize(&self, meeting_id: &str) -> (bool, String);
}

/// The meeting recorder, as the dashboard uses it (see `MeetingSession`).
pub trait MeetingControl {
    fn start(&self, device: Option<&str>) -> bool;
    fn stop(&self);
    /// End the recording and delete it.
    fn discard(&self);
    /// Let go: a recording ends, and the meeting is finished without us.
    fn close(&self);
    fn state(&self) -> State;
    fn level(&self) -> f32;
}

impl MeetingControl for MeetingSession {
    fn start(&self, device: Option<&str>) -> bool {
        self.start(device)
    }
    fn stop(&self) {
        self.stop();
    }
    fn discard(&self) {
        self.discard();
    }
    fn close(&self) {
        self.close();
    }
    fn state(&self) -> State {
        self.state()
    }
    fn level(&self) -> f32 {
        self.level()
    }
}

pub struct LiveSystem {
    pub config: Config,
    pub world: Arc<Live>,
    pub credentials: Credentials,
}

impl System for LiveSystem {
    fn granted(&self, p: Permission) -> bool {
        permissions::granted(p)
    }
    fn request(&self, p: Permission) {
        permissions::request(p);
    }
    fn host_app(&self) -> String {
        permissions::host_app().into()
    }
    fn list_inputs(&self) -> Vec<InputDevice> {
        devices::list_inputs()
    }
    fn watch_inputs(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Box<dyn Any> {
        Box::new(devices::watch_inputs(on_change))
    }
    fn api_key(&self) -> Option<(String, KeyOrigin)> {
        self.credentials.api_key()
    }
    fn check_key(&self, key: &str) -> KeyCheck {
        check_api_key(&*self.world.api.http, key)
    }
    fn save_key(&self, key: &str) -> Result<(), String> {
        self.credentials.save(key)
    }
    fn fetch_models(&self, kind: catalog::Kind) -> (Vec<ModelInfo>, Source) {
        catalog::fetch_models(&self.config, &*self.world.api.http, kind, false, Duration::from_secs(10))
    }
    fn open(&self, path: &Path, reveal: bool) -> Result<(), String> {
        // -t: the text editor, for a Mac where no app opens .md files.
        let tries: &[&[&str]] = if reveal { &[&["-R"]] } else { &[&[], &["-t"]] };
        let mut said = String::new();
        for flags in tries {
            let out = Command::new("open").args(*flags).arg(path).stdin(Stdio::null()).output();
            let out = out.map_err(|e| format!("could not open {}: {e}", path.display()))?;
            if out.status.success() {
                return Ok(());
            }
            said = String::from_utf8_lossy(&out.stderr).trim().to_string();
        }
        Err(if said.is_empty() { format!("could not open {}", path.display()) } else { said })
    }
    fn check_update(&self) -> Result<Check, UpdateError> {
        update::check(&self.config)
    }
    fn install_update(&self, found: &Check) -> Result<String, UpdateError> {
        update::install(&self.config, found)
    }
    fn meeting(&self, on_event: Box<dyn Fn(SessionEvent) + Send + Sync>) -> Box<dyn MeetingControl> {
        Box::new(MeetingSession::new(on_event, Arc::new(session::command)))
    }
    fn summarize(&self, meeting_id: &str) -> (bool, String) {
        session::summarize(meeting_id)
    }
    fn finalize(&self, meeting_id: &str) -> (bool, String) {
        session::finalize(meeting_id)
    }
}
