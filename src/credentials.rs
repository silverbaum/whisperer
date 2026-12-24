//! The OpenRouter API key: environment variable first, then the macOS Keychain.
//!
//! The key is never written to config.toml or any other file. The Keychain is used directly, so
//! the key doesn't show up in process listings either.

use std::sync::Arc;

use crate::config::Env;
use crate::openrouter::Http;

pub const ENV_VAR: &str = "OPENROUTER_API_KEY";
/// The same item the Python version saved (generic password: service, account).
pub const SERVICE: &str = "whisperer";
pub const ACCOUNT: &str = "openrouter-api-key";
pub const KEYS_URL: &str = "https://openrouter.ai/keys";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOrigin {
    Env,
    Keychain,
}

/// Where the key is stored; tests use a fake.
pub trait Keychain: Send + Sync {
    /// None when there is no key, the keychain is locked or access was denied.
    fn get(&self) -> Option<String>;
    fn set(&self, key: &str) -> Result<(), String>;
    /// Whether there was one to delete.
    fn delete(&self) -> bool;
}

pub struct MacKeychain;

impl Keychain for MacKeychain {
    fn get(&self) -> Option<String> {
        todo!()
    }
    fn set(&self, _key: &str) -> Result<(), String> {
        todo!()
    }
    fn delete(&self) -> bool {
        todo!()
    }
}

#[derive(Clone)]
pub struct Credentials {
    env: Env,
    keychain: Arc<dyn Keychain>,
}

impl Credentials {
    pub fn new(env: Env, keychain: Arc<dyn Keychain>) -> Self {
        Credentials { env, keychain }
    }

    pub fn live(env: Env) -> Self {
        // TODO(credentials): reading the Keychain can show a system prompt, so remember a key that
        // was found for the life of the process (and forget it on save/delete).
        Credentials::new(env, Arc::new(MacKeychain))
    }

    /// The key and where it came from.
    pub fn api_key(&self) -> Option<(String, KeyOrigin)> {
        todo!()
    }

    pub fn get(&self) -> Option<String> {
        self.api_key().map(|(k, _)| k)
    }

    pub fn keychain_key(&self) -> Option<String> {
        todo!()
    }

    pub fn save(&self, _key: &str) -> Result<(), String> {
        todo!()
    }

    pub fn delete(&self) -> bool {
        todo!()
    }
}

pub fn mask(_key: &str) -> String {
    todo!()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyCheck {
    pub ok: bool,
    pub error: Option<String>,
    pub label: Option<String>,
    /// USD spent with this key.
    pub usage: Option<f64>,
    /// USD left under the key's limit; None = no limit.
    pub limit_remaining: Option<f64>,
}

impl KeyCheck {
    pub fn summary(&self) -> String {
        todo!()
    }
}

/// Ask OpenRouter whether the key works (GET /api/v1/key, free).
pub fn check_api_key(_http: &dyn Http, _key: &str) -> KeyCheck {
    todo!()
}
