//! Self-update from the newest vX.Y.Z release on GitHub.
//!
//! No UI code here: the command line and the dashboard share it.

use std::fmt;

use crate::config::Config;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateError(pub String);

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for UpdateError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    /// This copy's version.
    pub current: String,
    /// The newest release tag, e.g. "v1.2.0"; None when there are none.
    pub latest: Option<String>,
    /// The repository's web address.
    pub url: String,
}

impl Check {
    /// Whether `latest` is newer than this copy.
    pub fn available(&self) -> bool {
        todo!()
    }
}

/// Look for a newer release. Err when this copy can't update itself (a cargo build in a source
/// checkout) or GitHub can't be asked.
pub fn check(_config: &Config) -> Result<Check, UpdateError> {
    todo!()
}

/// Replace this program's file with the newest release; returns its version. The running process
/// keeps the old version until it is started again.
pub fn install(_config: &Config, _found: &Check) -> Result<String, UpdateError> {
    todo!()
}
