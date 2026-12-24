//! The OpenRouter API key: environment variable first, then the macOS Keychain.
//!
//! The key is never written to config.toml or any other file. The Keychain is used directly, so
//! the key doesn't show up in process listings either.

use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use crate::config::Env;
use crate::openrouter::{BASE_URL, Body, Http, Method, Request};
use crate::util::lock;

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

#[cfg(target_os = "macos")]
impl Keychain for MacKeychain {
    fn get(&self) -> Option<String> {
        // Locked keychain, denied access, no item: all read as "no key".
        let bytes = security_framework::passwords::get_generic_password(SERVICE, ACCOUNT).ok()?;
        String::from_utf8(bytes).ok().filter(|k| !k.is_empty())
    }
    fn set(&self, key: &str) -> Result<(), String> {
        security_framework::passwords::set_generic_password(SERVICE, ACCOUNT, key.as_bytes()).map_err(|e| e.to_string())
    }
    fn delete(&self) -> bool {
        security_framework::passwords::delete_generic_password(SERVICE, ACCOUNT).is_ok()
    }
}

#[cfg(not(target_os = "macos"))]
impl Keychain for MacKeychain {
    fn get(&self) -> Option<String> {
        None
    }
    fn set(&self, _key: &str) -> Result<(), String> {
        Err("there is no Keychain on this system".into())
    }
    fn delete(&self) -> bool {
        false
    }
}

/// Remembers a key that was found. Reading the Keychain can show a system prompt (or wait for
/// the user to unlock it), so it is asked once per process instead of for every request. A miss
/// is not remembered: the user may add the key while the dashboard is open.
struct Cached {
    inner: Arc<dyn Keychain>,
    key: Mutex<Option<String>>,
}

impl Cached {
    fn new(inner: Arc<dyn Keychain>) -> Self {
        Cached { inner, key: Mutex::new(None) }
    }
}

impl Keychain for Cached {
    fn get(&self) -> Option<String> {
        // The lock stays held while asking, so threads asking at once cause one prompt, not several.
        let mut cached = lock(&self.key);
        if cached.is_none() {
            *cached = self.inner.get();
        }
        cached.clone()
    }
    fn set(&self, key: &str) -> Result<(), String> {
        let mut cached = lock(&self.key);
        self.inner.set(key)?;
        *cached = Some(key.to_string());
        Ok(())
    }
    fn delete(&self) -> bool {
        let mut cached = lock(&self.key);
        *cached = None;
        self.inner.delete()
    }
}

#[derive(Clone)]
pub struct Credentials {
    env: Env,
    keychain: Arc<dyn Keychain>,
}

/// One per process, so every `Credentials::live` shares what was found.
static LIVE: LazyLock<Arc<Cached>> = LazyLock::new(|| Arc::new(Cached::new(Arc::new(MacKeychain))));

impl Credentials {
    pub fn new(env: Env, keychain: Arc<dyn Keychain>) -> Self {
        Credentials { env, keychain }
    }

    /// The real Keychain, remembering a found key for the life of the process.
    pub fn live(env: Env) -> Self {
        Credentials::new(env, LIVE.clone())
    }

    /// The key and where it came from.
    pub fn api_key(&self) -> Option<(String, KeyOrigin)> {
        if let Some(key) = self.env.get(ENV_VAR).map(str::trim).filter(|k| !k.is_empty()) {
            return Some((key.to_string(), KeyOrigin::Env));
        }
        self.keychain_key().map(|k| (k, KeyOrigin::Keychain))
    }

    pub fn get(&self) -> Option<String> {
        self.api_key().map(|(k, _)| k)
    }

    pub fn keychain_key(&self) -> Option<String> {
        self.keychain.get().filter(|k| !k.is_empty())
    }

    pub fn save(&self, key: &str) -> Result<(), String> {
        let key = key.trim();
        if key.is_empty() {
            return Err("empty key".into());
        }
        self.keychain.set(key).map_err(|e| format!("could not save to the Keychain: {e}"))
    }

    /// Remove the Keychain entry. False if there was none.
    pub fn delete(&self) -> bool {
        self.keychain.delete()
    }
}

pub fn mask(key: &str) -> String {
    let n = key.chars().count();
    if n > 16 {
        format!("{}…{}", key.chars().take(9).collect::<String>(), key.chars().skip(n - 4).collect::<String>())
    } else {
        "…".into()
    }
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
    fn failed(error: String) -> Self {
        KeyCheck { error: Some(error), ..Default::default() }
    }

    pub fn summary(&self) -> String {
        if !self.ok {
            return format!("invalid: {}", self.error.as_deref().unwrap_or("None"));
        }
        let mut parts = vec!["valid".to_string()];
        if let Some(usage) = self.usage {
            parts.push(format!("${usage:.2} used"));
        }
        if let Some(left) = self.limit_remaining {
            parts.push(format!("${left:.2} left of its limit"));
        }
        parts.join(", ")
    }
}

/// Ask OpenRouter whether the key works (GET /api/v1/key, free).
pub fn check_api_key(http: &dyn Http, key: &str) -> KeyCheck {
    let request = Request {
        method: Method::Get,
        url: format!("{BASE_URL}/key"),
        query: vec![],
        headers: vec![("Authorization".into(), format!("Bearer {key}"))],
        body: Body::None,
        timeout: Duration::from_secs(10),
    };
    let resp = match http.send(&request) {
        Ok(r) => r,
        Err(e) => return KeyCheck::failed(format!("could not reach OpenRouter: {e}")),
    };
    if resp.status != 200 {
        let message = resp.json().and_then(|j| match j.pointer("/error/message")? {
            serde_json::Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        });
        let message = message.unwrap_or_else(|| resp.text().chars().take(200).collect());
        return KeyCheck::failed(format!("HTTP {}: {message}", resp.status));
    }
    // Python lets a 200 without JSON crash here.
    let Some(body) = resp.json() else {
        return KeyCheck::failed("HTTP 200: the answer was not JSON".into());
    };
    let data = &body["data"];
    KeyCheck {
        ok: true,
        error: None,
        label: data["label"].as_str().map(String::from),
        usage: data["usage"].as_f64(),
        limit_remaining: data["limit_remaining"].as_f64(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openrouter::{HttpError, Response};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Stands in for the Keychain; counts the reads, because every one can be a system prompt.
    #[derive(Default)]
    struct Fake {
        item: Mutex<Option<String>>,
        gets: AtomicUsize,
        fail: bool,
    }

    impl Keychain for Fake {
        fn get(&self) -> Option<String> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            if self.fail { None } else { lock(&self.item).clone() }
        }
        fn set(&self, key: &str) -> Result<(), String> {
            if self.fail {
                return Err("keychain locked".into());
            }
            *lock(&self.item) = Some(key.into());
            Ok(())
        }
        fn delete(&self) -> bool {
            lock(&self.item).take().is_some()
        }
    }

    fn creds(env: &[(&str, &str)], fake: Fake) -> (Credentials, Arc<Fake>) {
        let fake = Arc::new(fake);
        (Credentials::new(Env::of(env), Arc::new(Cached::new(fake.clone()))), fake)
    }

    #[test]
    fn no_key_anywhere() {
        let (c, _) = creds(&[], Fake::default());
        assert_eq!(c.api_key(), None);
        assert_eq!(c.get(), None);
    }

    #[test]
    fn saved_key_is_trimmed_and_found_in_the_keychain() {
        let (c, fake) = creds(&[], Fake::default());
        c.save("  sk-or-v1-abcdef1234567890  ").unwrap();
        assert_eq!(c.api_key(), Some(("sk-or-v1-abcdef1234567890".into(), KeyOrigin::Keychain)));
        assert_eq!(lock(&fake.item).as_deref(), Some("sk-or-v1-abcdef1234567890"));
    }

    #[test]
    fn env_var_wins_over_the_keychain_and_is_trimmed() {
        let (c, fake) = creds(&[(ENV_VAR, " sk-or-env\n")], Fake::default());
        c.save("sk-or-keychain").unwrap();
        assert_eq!(c.api_key(), Some(("sk-or-env".into(), KeyOrigin::Env)));
        assert_eq!(fake.gets.load(Ordering::SeqCst), 0, "no need to ask the Keychain");
        let (blank, _) = creds(&[(ENV_VAR, "   ")], Fake::default());
        blank.save("sk-or-keychain").unwrap();
        assert_eq!(blank.get().as_deref(), Some("sk-or-keychain"));
    }

    #[test]
    fn delete_reports_whether_there_was_a_key() {
        let (c, _) = creds(&[], Fake::default());
        c.save("sk-or-x").unwrap();
        assert!(c.delete());
        assert!(!c.delete());
        assert_eq!(c.get(), None);
    }

    #[test]
    fn broken_keychain_reads_as_missing_and_save_fails() {
        let (c, _) = creds(&[], Fake { fail: true, ..Default::default() });
        assert_eq!(c.get(), None);
        assert_eq!(c.save("sk-or-x").unwrap_err(), "could not save to the Keychain: keychain locked");
    }

    #[test]
    fn empty_key_is_rejected_before_touching_the_keychain() {
        let (c, fake) = creds(&[], Fake::default());
        assert_eq!(c.save("   ").unwrap_err(), "empty key");
        assert_eq!(*lock(&fake.item), None);
    }

    #[test]
    fn a_found_key_is_read_from_the_keychain_once() {
        let (c, fake) = creds(&[], Fake { item: Mutex::new(Some("sk-or-found".into())), ..Default::default() });
        for _ in 0..3 {
            assert_eq!(c.get().as_deref(), Some("sk-or-found"));
        }
        assert_eq!(c.clone().keychain_key().as_deref(), Some("sk-or-found"));
        assert_eq!(fake.gets.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_miss_is_asked_again() {
        let (c, fake) = creds(&[], Fake::default());
        assert_eq!(c.get(), None);
        assert_eq!(c.get(), None);
        assert_eq!(fake.gets.load(Ordering::SeqCst), 2);
        // The key arrives from outside (`whisperer key set` in another terminal).
        *lock(&fake.item) = Some("sk-or-late".into());
        assert_eq!(c.get().as_deref(), Some("sk-or-late"));
    }

    #[test]
    fn save_and_delete_update_what_is_remembered() {
        let (c, fake) = creds(&[], Fake { item: Mutex::new(Some("sk-or-old".into())), ..Default::default() });
        assert_eq!(c.get().as_deref(), Some("sk-or-old"));
        c.save("sk-or-new").unwrap();
        assert_eq!(c.get().as_deref(), Some("sk-or-new"));
        assert!(c.delete());
        assert_eq!(c.get(), None, "a deleted key must not linger in the cache");
        c.save("sk-or-again").unwrap();
        assert_eq!(c.get().as_deref(), Some("sk-or-again"));
        assert_eq!(fake.gets.load(Ordering::SeqCst), 2); // the first read, and the one after the delete
    }

    #[test]
    fn mask_never_shows_the_middle() {
        assert_eq!(mask("sk-or-v1-0123456789abcdef"), "sk-or-v1-…cdef");
        assert_eq!(mask("short"), "…");
        assert_eq!(mask("exactly16chars!!"), "…");
        assert_eq!(mask("äääääääääxxxxxxxxxxÖÖÖÖ"), "äääääääää…ÖÖÖÖ");
    }

    struct Canned(Result<(u16, String), HttpError>, Mutex<Vec<Request>>);

    impl Http for Canned {
        fn send(&self, request: &Request) -> Result<Response, HttpError> {
            lock(&self.1).push(request.clone());
            self.0.clone().map(|(status, body)| Response { status, headers: vec![], body: body.into_bytes() })
        }
    }

    fn check(status: u16, body: &str) -> KeyCheck {
        let http = Canned(Ok((status, body.into())), Mutex::default());
        let result = check_api_key(&http, "sk-test");
        let sent = lock(&http.1);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].method, Method::Get);
        assert_eq!(sent[0].url, "https://openrouter.ai/api/v1/key");
        assert_eq!(sent[0].headers, [("Authorization".to_string(), "Bearer sk-test".to_string())]);
        result
    }

    #[test]
    fn check_valid_key() {
        let c = check(200, &json!({"data": {"label": "mine", "usage": 3.18, "limit_remaining": 9.77}}).to_string());
        assert!(c.ok);
        assert_eq!(c.label.as_deref(), Some("mine"));
        assert_eq!(c.summary(), "valid, $3.18 used, $9.77 left of its limit");
    }

    #[test]
    fn check_unlimited_key() {
        let c = check(200, r#"{"data": {"usage": 0, "limit_remaining": null}}"#);
        assert_eq!(c.summary(), "valid, $0.00 used");
        assert_eq!(check(200, r#"{"data": null}"#).summary(), "valid");
    }

    #[test]
    fn check_invalid_key() {
        let c = check(401, r#"{"error": {"message": "User not found.", "code": 401}}"#);
        assert!(!c.ok);
        assert_eq!(c.summary(), "invalid: HTTP 401: User not found.");
    }

    #[test]
    fn check_error_without_a_message_shows_the_start_of_the_body() {
        let body = "ö".repeat(300);
        let c = check(502, &body);
        assert_eq!(c.error, Some(format!("HTTP 502: {}", "ö".repeat(200))));
        assert_eq!(check(500, r#"{"error": "plain"}"#).error.as_deref(), Some(r#"HTTP 500: {"error": "plain"}"#));
    }

    #[test]
    fn check_200_that_is_not_json_is_invalid_not_a_crash() {
        assert!(!check(200, "<html>captive portal</html>").ok);
    }

    #[test]
    fn check_network_error() {
        let http = Canned(Err(HttpError::Other("offline".into())), Mutex::default());
        let c = check_api_key(&http, "sk-test");
        assert!(!c.ok);
        assert_eq!(c.error.as_deref(), Some("could not reach OpenRouter: offline"));
    }

    #[test]
    fn summary_rounds_like_python() {
        let c = KeyCheck { ok: true, usage: Some(0.125), limit_remaining: Some(2.675), ..Default::default() };
        assert_eq!(c.summary(), "valid, $0.12 used, $2.67 left of its limit");
    }
}
