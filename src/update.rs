//! Self-update from the newest vX.Y.Z release on GitHub.
//!
//! No UI code here: the command line and the dashboard share it.

use std::ffi::{OsStr, OsString, c_void};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::Config;
use crate::openrouter::{Body, Http, HttpError, Method, Request, Response, UreqHttp};

const REPO: &str = "silverbaum/whisperer";
const URL: &str = "https://github.com/silverbaum/whisperer";
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600); // a slow download of the release
const MAX_REDIRECTS: usize = 5; // release downloads redirect to GitHub's file host

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateError(pub String);

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for UpdateError {}

fn error(message: impl Into<String>) -> UpdateError {
    UpdateError(message.into())
}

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
        let new = self.latest.as_deref().and_then(parse_version);
        new.is_some_and(|new| parse_version(&self.current).is_none_or(|current| new > current))
    }
}

fn parse_version(text: &str) -> Option<[u64; 3]> {
    let text = text.trim();
    let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
    let mut number = || parts.next().filter(|p| p.bytes().all(|b| b.is_ascii_digit()))?.parse().ok();
    let version = [number()?, number()?, number()?];
    parts.next().is_none().then_some(version)
}

/// Look for a newer release. Err when this copy can't update itself (a cargo build in a source
/// checkout) or GitHub can't be asked.
pub fn check(_config: &Config) -> Result<Check, UpdateError> {
    check_with(&UreqHttp::new(), &run_command, &this_program()?)
}

/// Replace this program's file with the newest release; returns its version. The running process
/// keeps the old version until it is started again.
pub fn install(_config: &Config, found: &Check) -> Result<String, UpdateError> {
    install_with(&UreqHttp::new(), &run_command, &this_program()?, found)
}

// ---------------------------------------------------------------- external commands

/// Runs a program (the first word) and collects its output; `TimedOut` if it takes too long.
type Run<'a> = dyn Fn(&[OsString], Duration) -> io::Result<Output> + 'a;

fn run_command(argv: &[OsString], timeout: Duration) -> io::Result<Output> {
    fn drain(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<Vec<u8>> {
        thread::spawn(move || {
            let mut data = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut data);
            }
            data
        })
    }
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .env("GH_PROMPT_DISABLED", "1") // never wait for an answer nobody will type
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(10));
    };
    Ok(Output { status, stdout: stdout.join().unwrap_or_default(), stderr: stderr.join().unwrap_or_default() })
}

fn argv(words: &[&dyn AsRef<OsStr>]) -> Vec<OsString> {
    words.iter().map(|w| w.as_ref().to_os_string()).collect()
}

fn last_line(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    match stderr.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        Some(line) => line.to_string(),
        None => output.status.to_string(),
    }
}

/// Why `gh`, the fallback for a repository that can't be read anonymously, didn't work.
fn gh_result(result: io::Result<Output>, timeout: Duration, rate_limited: bool) -> Result<Output, UpdateError> {
    let output = result.map_err(|e| match e.kind() {
        io::ErrorKind::NotFound if rate_limited => error(
            "GitHub's limit for anonymous requests is used up: try again in an hour, \
             or install the GitHub CLI and run `gh auth login`",
        ),
        io::ErrorKind::NotFound => error(format!("{URL} is private: install the GitHub CLI and run `gh auth login`")),
        io::ErrorKind::TimedOut => error(format!("gh did not finish in {} s", timeout.as_secs())),
        _ => error(format!("could not run gh: {e}")),
    })?;
    if output.status.success() {
        return Ok(output);
    }
    // 4 is gh's exit status for "authentication required".
    if output.status.code() == Some(4) || String::from_utf8_lossy(&output.stderr).contains("gh auth login") {
        return Err(error(format!("{URL} is private: run `gh auth login`")));
    }
    Err(error(format!("could not read {URL} with gh: {}", last_line(&output))))
}

// ---------------------------------------------------------------- GitHub

/// GET, following redirects (the client itself doesn't). Nothing secret is sent along.
fn get(http: &dyn Http, url: &str, timeout: Duration) -> Result<Response, UpdateError> {
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let request = Request {
            method: Method::Get,
            url,
            query: Vec::new(),
            headers: vec![("User-Agent".into(), "whisperer".into())],
            body: Body::None,
            timeout,
        };
        let response = http.send(&request).map_err(|e| match e {
            HttpError::Timeout => error(format!("no answer from GitHub in {} s", timeout.as_secs())),
            HttpError::Other(e) => error(format!("could not reach GitHub: {e}")),
        })?;
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        url = match response.header("location") {
            Some(next) if next.starts_with("https://") => next.to_string(),
            _ => return Err(error("GitHub redirected to an address that isn't https")),
        };
    }
    Err(error("GitHub redirected too many times"))
}

/// How the repository could be read; downloads go the same way.
#[derive(Clone, Copy, PartialEq)]
enum Via {
    Anonymous,
    Gh,
}

/// Ask GitHub's API about the repository: anonymously, else (private) through `gh`.
fn api(http: &dyn Http, run: &Run, path: &str) -> Result<(Value, Via), UpdateError> {
    let unexpected = || error("GitHub sent an unexpected answer");
    let response = get(http, &format!("https://api.github.com/repos/{REPO}/{path}"), CHECK_TIMEOUT)?;
    let rate_limited = response.status == 429 || response.header("x-ratelimit-remaining") == Some("0");
    match response.status {
        200 => Ok((response.json().ok_or_else(unexpected)?, Via::Anonymous)),
        401 | 403 | 404 | 429 => {
            let command = argv(&[&"gh", &"api", &format!("repos/{REPO}/{path}")]);
            let output = gh_result(run(&command, CHECK_TIMEOUT), CHECK_TIMEOUT, rate_limited)?;
            Ok((serde_json::from_slice(&output.stdout).map_err(|_| unexpected())?, Via::Gh))
        }
        status => Err(error(format!("GitHub answered HTTP {status} for {URL}"))),
    }
}

fn this_program() -> Result<PathBuf, UpdateError> {
    std::env::current_exe().map_err(|e| error(format!("cannot find the whisperer executable: {e}")))
}

/// The real file of this program, unless it is a cargo build: replacing that would only last
/// until the next `cargo build`.
fn installed_file(exe: &Path) -> Result<PathBuf, UpdateError> {
    let path = fs::canonicalize(exe).map_err(|e| error(format!("cannot find {}: {e}", exe.display())))?;
    // Cargo locks every directory it builds into (target/release, target/<triple>/debug, …).
    if path.ancestors().skip(1).take(2).any(|dir| dir.join(".cargo-lock").is_file()) {
        return Err(error("this copy runs from a source checkout; update it with: git pull && cargo build --release"));
    }
    Ok(path)
}

fn check_with(http: &dyn Http, run: &Run, exe: &Path) -> Result<Check, UpdateError> {
    installed_file(exe)?;
    let (releases, _) = api(http, run, "releases?per_page=30")?;
    let latest = releases
        .as_array()
        .ok_or_else(|| error("GitHub sent an unexpected answer"))?
        .iter()
        .filter(|r| r["draft"] != true && r["prerelease"] != true)
        .filter_map(|r| r["tag_name"].as_str())
        .filter(|tag| tag.starts_with('v'))
        .filter_map(|tag| Some((parse_version(tag)?, tag)))
        .max()
        .map(|(_, tag)| tag.to_string());
    Ok(Check { current: env!("CARGO_PKG_VERSION").to_string(), latest, url: URL.to_string() })
}

// ---------------------------------------------------------------- installing

/// A directory beside the installed file (so that renaming into place is atomic), removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn beside(file: &Path) -> Result<Scratch, UpdateError> {
        let dir = file.parent().unwrap_or(Path::new("/"));
        let nanos = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos());
        let path = dir.join(format!(".whisperer-update-{}-{nanos}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).map_err(|e| match e.kind() {
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                error(format!("cannot update: the folder {} is not writable", dir.display()))
            }
            _ => error(format!("cannot create a temporary folder in {}: {e}", dir.display())),
        })?;
        Ok(Scratch(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha256_hex(data: &[u8]) -> Option<String> {
    // In libSystem, which every program links: no crate needed.
    unsafe extern "C" {
        fn CC_SHA256(data: *const c_void, len: u32, digest: *mut u8) -> *mut u8;
    }
    let len = u32::try_from(data.len()).ok()?;
    let mut digest = [0u8; 32];
    // SAFETY: `data` is `len` bytes long and `digest` holds the 32 bytes of a SHA-256.
    unsafe { CC_SHA256(data.as_ptr().cast(), len, digest.as_mut_ptr()) };
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Fetch the release files into `dir`.
fn download(http: &dyn Http, run: &Run, via: Via, tag: &str, names: &[&str], dir: &Path) -> Result<(), UpdateError> {
    if via == Via::Gh {
        let mut command = argv(&[&"gh", &"release", &"download", &tag, &"--repo", &REPO, &"--dir", &dir]);
        for name in names {
            command.extend(argv(&[&"--pattern", name]));
        }
        gh_result(run(&command, INSTALL_TIMEOUT), INSTALL_TIMEOUT, false)?;
        return Ok(());
    }
    for name in names {
        let response = get(http, &format!("{URL}/releases/download/{tag}/{name}"), INSTALL_TIMEOUT)?;
        if response.status != 200 {
            return Err(error(format!("could not download {name}: HTTP {}", response.status)));
        }
        fs::write(dir.join(name), &response.body).map_err(|e| error(format!("could not save {name}: {e}")))?;
    }
    Ok(())
}

fn install_with(http: &dyn Http, run: &Run, exe: &Path, found: &Check) -> Result<String, UpdateError> {
    let tag = found.latest.as_deref().ok_or_else(|| error("there is no release to install"))?;
    let version = tag
        .strip_prefix('v')
        .filter(|_| parse_version(tag).is_some())
        .ok_or_else(|| error(format!("{tag} is not a release tag")))?;
    let target = installed_file(exe)?;
    let scratch = Scratch::beside(&target)?; // first: no point downloading what can't be installed
    let dir = &scratch.0;

    let asset = format!("whisperer-{}-apple-darwin.tar.gz", std::env::consts::ARCH);
    let checksum = format!("{asset}.sha256");
    let (release, via) = api(http, run, &format!("releases/tags/{tag}"))?;
    let has = |name: &str| release["assets"].as_array().is_some_and(|all| all.iter().any(|a| a["name"] == name));
    if !has(&asset) || !has(&checksum) {
        return Err(error(format!(
            "release {tag} has no build for this Mac ({asset}); build it with: cargo install --git {URL} --tag {tag}"
        )));
    }
    download(http, run, via, tag, &[&asset, &checksum], dir)?;

    let read = |name: &str| fs::read(dir.join(name)).map_err(|e| error(format!("could not read {name}: {e}")));
    let expected = String::from_utf8_lossy(&read(&checksum)?).split_whitespace().next().map(str::to_lowercase);
    if expected.is_none() || sha256_hex(&read(&asset)?) != expected {
        return Err(error(format!("the checksum of {asset} does not match; nothing was changed")));
    }

    let unpack = argv(&[&"/usr/bin/tar", &"-xzf", &dir.join(&asset), &"-C", dir, &"whisperer"]);
    let output = run(&unpack, INSTALL_TIMEOUT).map_err(|e| error(format!("could not run tar: {e}")))?;
    if !output.status.success() {
        return Err(error(format!("could not unpack {asset}: {}", last_line(&output))));
    }
    let new = dir.join("whisperer");
    if !fs::symlink_metadata(&new).is_ok_and(|m| m.is_file()) {
        return Err(error(format!("{asset} does not contain the whisperer program")));
    }
    fs::set_permissions(&new, fs::Permissions::from_mode(0o755))
        .map_err(|e| error(format!("could not make the download executable: {e}")))?;

    let output = run(&argv(&[&new, &"--version"]), CHECK_TIMEOUT)
        .map_err(|e| error(format!("the downloaded whisperer does not run: {e}")))?;
    if !output.status.success() {
        return Err(error(format!("the downloaded whisperer does not run: {}", last_line(&output))));
    }
    let said = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if said != format!("whisperer {version}") {
        return Err(error(format!("the downloaded program says “{said}”, expected “whisperer {version}”")));
    }

    fs::rename(&new, &target).map_err(|e| error(format!("could not replace {}: {e}", target.display())))?;
    Ok(version.to_string())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::os::unix::fs::symlink;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::util::lock;

    const LIST: &str = "https://api.github.com/repos/silverbaum/whisperer/releases?per_page=30";
    const TAGGED: &str = "https://api.github.com/repos/silverbaum/whisperer/releases/tags/v9.9.9";
    const OLD: &str = "the old program";

    /// Answers by URL; anything else is a 404, like a private repository.
    #[derive(Default)]
    struct Fake {
        answers: HashMap<String, Result<Response, HttpError>>,
        seen: Mutex<Vec<Request>>,
    }

    impl Fake {
        fn on(mut self, url: &str, status: u16, headers: &[(&str, &str)], body: impl Into<Vec<u8>>) -> Self {
            let headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            self.answers.insert(url.into(), Ok(Response { status, headers, body: body.into() }));
            self
        }
        fn ok(self, url: &str, body: impl Into<Vec<u8>>) -> Self {
            self.on(url, 200, &[], body)
        }
    }

    impl Http for Fake {
        fn send(&self, request: &Request) -> Result<Response, HttpError> {
            lock(&self.seen).push(request.clone());
            let not_found = || Ok(Response { status: 404, ..Response::default() });
            self.answers.get(&request.url).cloned().unwrap_or_else(not_found)
        }
    }

    fn output(code: i32, stdout: &str, stderr: &str) -> io::Result<Output> {
        Ok(Output { status: ExitStatus::from_raw(code << 8), stdout: stdout.into(), stderr: stderr.into() })
    }

    fn no_gh(_: &[OsString], _: Duration) -> io::Result<Output> {
        Err(io::ErrorKind::NotFound.into())
    }

    /// An "installed" program, reached through a symlink, and a release v9.9.9 of it.
    struct Setup {
        tmp: tempfile::TempDir,
        link: PathBuf,
        file: PathBuf,
        asset: String,
        archive: Vec<u8>,
        sum: String,
    }

    impl Setup {
        fn new(script: &str) -> Setup {
            let tmp = tempfile::tempdir().unwrap();
            let file = tmp.path().join("bin/whisperer");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, OLD).unwrap();
            let link = tmp.path().join("link");
            symlink(&file, &link).unwrap();
            let build = tmp.path().join("build");
            fs::create_dir(&build).unwrap();
            fs::write(build.join("whisperer"), format!("#!/bin/sh\n{script}\n")).unwrap();
            let asset = format!("whisperer-{}-apple-darwin.tar.gz", std::env::consts::ARCH);
            let tar = argv(&[&"/usr/bin/tar", &"-czf", &build.join(&asset), &"-C", &build, &"whisperer"]);
            assert!(run_command(&tar, INSTALL_TIMEOUT).unwrap().status.success());
            let archive = fs::read(build.join(&asset)).unwrap();
            let sum = format!("{}  {asset}\n", sha256_hex(&archive).unwrap());
            Setup { tmp, link, file, asset, archive, sum }
        }

        fn release(&self) -> String {
            json!({"assets": [{"name": self.asset}, {"name": format!("{}.sha256", self.asset)}]}).to_string()
        }

        fn download_url(&self, name: &str) -> String {
            format!("{URL}/releases/download/v9.9.9/{name}")
        }

        fn public(&self) -> Fake {
            let checksum = format!("{}.sha256", self.asset);
            Fake::default()
                .ok(TAGGED, self.release())
                .on(&self.download_url(&self.asset), 302, &[("location", "https://files.example/a")], "")
                .ok("https://files.example/a", self.archive.clone())
                .ok(&self.download_url(&checksum), self.sum.clone())
        }

        fn install(&self, http: &Fake, run: &Run) -> Result<String, UpdateError> {
            let found = Check { current: "1.0.0".into(), latest: Some("v9.9.9".into()), url: URL.into() };
            install_with(http, run, &self.link, &found)
        }

        /// The old file is as it was and nothing is left beside it.
        fn assert_untouched(&self) {
            assert_eq!(fs::read_to_string(&self.file).unwrap(), OLD);
            self.assert_clean();
        }

        fn assert_clean(&self) {
            let names: Vec<_> =
                fs::read_dir(self.file.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(names, ["whisperer"]);
        }
    }

    const NEW: &str = "echo 'whisperer 9.9.9'";

    #[test]
    fn available_compares_numbers() {
        for (current, latest, available) in [
            ("0.2.0", Some("v0.3.0"), true),
            ("0.9.1", Some("v0.10.0"), true),
            ("0.2.0", Some("v0.2.0"), false),
            ("0.3.0", Some("v0.2.0"), false),
            ("0.2.0", None, false),
            ("0.0.0+source", Some("v0.1.0"), true),
            ("1.0.0", Some("v2.0.0-rc1"), false),
            ("1.0.0", Some("v2.0"), false),
            ("1.0.0", Some("v2.0.0.0"), false),
            ("1.0.0", Some("v+2.0.0"), false),
        ] {
            let check = Check { current: current.into(), latest: latest.map(Into::into), url: URL.into() };
            assert_eq!(check.available(), available, "{current} {latest:?}");
        }
    }

    #[test]
    fn check_takes_the_newest_published_release() {
        let setup = Setup::new(NEW);
        let releases = json!([
            {"tag_name": "v0.2.0"},
            {"tag_name": "v0.10.0", "draft": false, "prerelease": false},
            {"tag_name": "v0.9.1"},
            {"tag_name": "v3.0.0", "draft": true},
            {"tag_name": "v2.0.0", "prerelease": true},
            {"tag_name": "v1.0.0-rc1"},
            {"tag_name": "4.0.0"},
            {"tag_name": "nightly"},
        ]);
        let http = Fake::default().ok(LIST, releases.to_string());
        let check = check_with(&http, &no_gh, &setup.link).unwrap();
        assert_eq!(check.latest.as_deref(), Some("v0.10.0"));
        assert_eq!(check.current, env!("CARGO_PKG_VERSION"));
        assert_eq!(check.url, URL);
        let seen = lock(&http.seen);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].headers, [("User-Agent".to_string(), "whisperer".to_string())]);

        let none = Fake::default().ok(LIST, "[]");
        assert_eq!(check_with(&none, &no_gh, &setup.link).unwrap().latest, None);
    }

    #[test]
    fn a_private_repository_is_read_through_gh() {
        let setup = Setup::new(NEW);
        let ran = RefCell::new(Vec::new());
        let gh = |command: &[OsString], _| {
            ran.borrow_mut().push(command.join(OsStr::new(" ")));
            output(0, r#"[{"tag_name": "v1.2.3"}]"#, "")
        };
        let check = check_with(&Fake::default(), &gh, &setup.link).unwrap();
        assert_eq!(check.latest.as_deref(), Some("v1.2.3"));
        assert_eq!(*ran.borrow(), ["gh api repos/silverbaum/whisperer/releases?per_page=30"]);
    }

    #[test]
    fn check_errors_say_what_to_do() {
        let setup = Setup::new(NEW);
        let message = |http: &Fake, run: &Run| check_with(http, run, &setup.link).unwrap_err().0;
        let private = Fake::default();
        assert_eq!(
            message(&private, &no_gh),
            "https://github.com/silverbaum/whisperer is private: install the GitHub CLI and run `gh auth login`"
        );
        let logged_out = |_: &[OsString], _| output(4, "", "To get started, please run:  gh auth login\n");
        assert!(message(&private, &logged_out).ends_with("is private: run `gh auth login`"));
        let denied = |_: &[OsString], _| output(1, "{}", "gh: Not Found (HTTP 404)\n");
        assert!(message(&private, &denied).ends_with("with gh: gh: Not Found (HTTP 404)"));
        let limited = Fake::default().on(LIST, 403, &[("x-ratelimit-remaining", "0")], "");
        assert!(message(&limited, &no_gh).starts_with("GitHub's limit"));
        let broken = Fake::default().on(LIST, 500, &[], "");
        assert!(message(&broken, &no_gh).contains("HTTP 500"));
        assert_eq!(message(&Fake::default().ok(LIST, "<html>"), &no_gh), "GitHub sent an unexpected answer");

        let mut offline = Fake::default();
        offline.answers.insert(LIST.into(), Err(HttpError::Other("dns failed\u{2026}".into())));
        assert_eq!(message(&offline, &no_gh), "could not reach GitHub: dns failed\u{2026}");
        offline.answers.insert(LIST.into(), Err(HttpError::Timeout));
        assert_eq!(message(&offline, &no_gh), "no answer from GitHub in 20 s");
    }

    #[test]
    fn a_cargo_build_does_not_update_itself() {
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["target/release", "target/aarch64-apple-darwin/debug", "elsewhere/debug"] {
            let dir = tmp.path().join(dir);
            fs::create_dir_all(dir.join("deps")).unwrap();
            fs::write(dir.join(".cargo-lock"), "").unwrap();
            for exe in [dir.join("whisperer"), dir.join("deps/whisperer")] {
                fs::write(&exe, OLD).unwrap();
                let http = Fake::default();
                let message = check_with(&http, &no_gh, &exe).unwrap_err().0;
                assert!(message.ends_with("git pull && cargo build --release"), "{message}");
                assert!(lock(&http.seen).is_empty());
            }
        }
    }

    #[test]
    fn install_replaces_the_file_behind_the_symlink() {
        let setup = Setup::new(NEW);
        let http = setup.public();
        assert_eq!(setup.install(&http, &run_command).unwrap(), "9.9.9");
        assert!(fs::symlink_metadata(&setup.link).unwrap().is_symlink());
        assert!(fs::read_to_string(&setup.file).unwrap().contains(NEW));
        assert_eq!(fs::metadata(&setup.file).unwrap().permissions().mode() & 0o777, 0o755);
        setup.assert_clean();
        let slow = lock(&http.seen).iter().filter(|r| r.timeout == INSTALL_TIMEOUT).count();
        assert_eq!(slow, 3); // the archive, its redirect and the checksum
    }

    #[test]
    fn install_downloads_a_private_release_with_gh() {
        let setup = Setup::new(NEW);
        let gh = |command: &[OsString], timeout| {
            if command[0] != "gh" {
                return run_command(command, timeout);
            }
            if command[1] == "api" {
                return output(0, &setup.release(), "");
            }
            assert_eq!(command[1..4], ["release", "download", "v9.9.9"]);
            let dir = PathBuf::from(&command[command.iter().position(|w| w == "--dir").unwrap() + 1]);
            fs::write(dir.join(&setup.asset), &setup.archive).unwrap();
            fs::write(dir.join(format!("{}.sha256", setup.asset)), &setup.sum).unwrap();
            output(0, "", "")
        };
        assert_eq!(setup.install(&Fake::default(), &gh).unwrap(), "9.9.9");
        assert!(fs::read_to_string(&setup.file).unwrap().contains(NEW));
        setup.assert_clean();
    }

    #[test]
    fn a_failed_install_leaves_the_old_program() {
        let setup = Setup::new(NEW);
        let checksum = setup.download_url(&format!("{}.sha256", setup.asset));
        let wrong_sum = setup.public().ok(&checksum, format!("{}  x\n", "0".repeat(64)));
        assert!(setup.install(&wrong_sum, &run_command).unwrap_err().0.contains("checksum"));
        setup.assert_untouched();
        let empty_sum = setup.public().ok(&checksum, "");
        assert!(setup.install(&empty_sum, &run_command).unwrap_err().0.contains("checksum"));
        setup.assert_untouched();

        let gone = setup.public().on(&checksum, 404, &[], "");
        assert!(setup.install(&gone, &run_command).unwrap_err().0.ends_with("HTTP 404"));
        setup.assert_untouched();

        let no_build = setup.public().ok(TAGGED, r#"{"assets": [{"name": "other.tar.gz"}]}"#);
        let message = setup.install(&no_build, &run_command).unwrap_err().0;
        assert!(message.contains("has no build for this Mac") && message.contains("cargo install --git"));
        setup.assert_untouched();

        let garbage = setup
            .public()
            .ok("https://files.example/a", "junk")
            .ok(&checksum, format!("{}  x\n", sha256_hex(b"junk").unwrap().to_uppercase()));
        assert!(setup.install(&garbage, &run_command).unwrap_err().0.starts_with("could not unpack"));
        setup.assert_untouched();

        for (script, expected) in [("echo 'whisperer 9.9.8'", "says “whisperer 9.9.8”"), ("exit 3", "does not run")]
        {
            let setup = Setup::new(script);
            let message = setup.install(&setup.public(), &run_command).unwrap_err().0;
            assert!(message.contains(expected), "{message}");
            setup.assert_untouched();
        }
    }

    #[test]
    fn install_names_the_folder_it_cannot_write() {
        let setup = Setup::new(NEW);
        let bin = fs::canonicalize(setup.tmp.path()).unwrap().join("bin");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o500)).unwrap();
        let http = setup.public();
        let message = setup.install(&http, &run_command).unwrap_err().0;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(message, format!("cannot update: the folder {} is not writable", bin.display()));
        assert!(lock(&http.seen).is_empty()); // nothing downloaded in vain
        setup.assert_untouched();
    }

    #[test]
    fn sha256_and_command_timeout() {
        assert_eq!(sha256_hex(b"abc").unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let slow = run_command(&argv(&[&"/bin/sleep", &"5"]), Duration::from_millis(20));
        assert_eq!(slow.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
