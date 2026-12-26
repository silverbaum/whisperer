//! Self-update from the newest vX.Y.Z release on GitHub, or, where that can't be read anonymously
//! (private repository, rate limit), with git from the newest tag, which has the same files in dist/.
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
/// For git, which knows the user's SSH key or password for GitHub.
const REMOTES: [&str; 2] = [URL, "ssh://git@github.com/silverbaum/whisperer.git"];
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
    let mut command = Command::new(&argv[0]);
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    let mut child = command
        .args(&argv[1..])
        .env("GIT_TERMINAL_PROMPT", "0") // never wait for a password nobody will type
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

/// Run git with the words that `words` makes for a remote, on the first of `REMOTES` it can read.
fn git(run: &Run, timeout: Duration, words: &dyn Fn(&str) -> Vec<OsString>) -> Result<Output, UpdateError> {
    // gh's login, if there is one, for a git that has none of its own.
    let base = argv(&[&"git", &"-c", &"credential.https://github.com.helper=!gh auth git-credential"]);
    let mut why = String::new();
    for remote in REMOTES {
        why = match run(&[base.clone(), words(remote)].concat(), timeout) {
            Ok(output) if output.status.success() => return Ok(output),
            // The first line names the problem, the rest is general advice.
            Ok(output) => String::from_utf8_lossy(&output.stderr).lines().next().unwrap_or("git failed").to_string(),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => format!("no answer in {} s", timeout.as_secs()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(error(format!("could not read {URL}: git isn't installed (xcode-select --install)")));
            }
            Err(e) => return Err(error(format!("could not run git: {e}"))),
        };
    }
    Err(error(format!(
        "could not read {URL}: {}. While it is private, git needs an SSH key of a GitHub account with access to it, \
         or run `gh auth login`",
        why.trim_end_matches('.')
    )))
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

enum Answer {
    Found(Value),
    /// GitHub doesn't answer strangers (any more), or there is no such thing: the HTTP status.
    Refused(u16),
}

const RELEASES: &str = "releases?per_page=30";

/// Ask GitHub's API about the repository.
fn api(http: &dyn Http, path: &str) -> Result<Answer, UpdateError> {
    let response = get(http, &format!("https://api.github.com/repos/{REPO}/{path}"), CHECK_TIMEOUT)?;
    match response.status {
        200 => Ok(Answer::Found(response.json().ok_or_else(|| error("GitHub sent an unexpected answer"))?)),
        status @ (401 | 403 | 404 | 429) => Ok(Answer::Refused(status)),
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
    let tags: Vec<String> = match api(http, RELEASES)? {
        Answer::Found(releases) => releases
            .as_array()
            .ok_or_else(|| error("GitHub sent an unexpected answer"))?
            .iter()
            .filter(|r| r["draft"] != true && r["prerelease"] != true)
            .filter_map(|r| r["tag_name"].as_str().map(str::to_string))
            .collect(),
        Answer::Refused(_) => {
            let list = |remote: &str| argv(&[&"ls-remote", &"--tags", &"--refs", &remote]);
            let output = git(run, CHECK_TIMEOUT, &list)?;
            let lines = String::from_utf8_lossy(&output.stdout);
            lines.lines().filter_map(|l| Some(l.split_once("refs/tags/")?.1.to_string())).collect()
        }
    };
    let tags = tags.into_iter().filter(|tag| tag.starts_with('v'));
    let latest = tags.filter_map(|tag| Some((parse_version(&tag)?, tag))).max().map(|(_, tag)| tag);
    Ok(Check { current: env!("CARGO_PKG_VERSION").to_string(), latest, url: URL.to_string() })
}

// ---------------------------------------------------------------- installing

/// A directory beside the installed file (so that renaming into place is atomic), removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn beside(file: &Path) -> Result<Scratch, UpdateError> {
        let dir = file.parent().unwrap_or(Path::new("/"));
        Self::remove_abandoned(dir);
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

    /// Remove what updates that were killed left in `dir`, but nothing of one that still runs.
    fn remove_abandoned(dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let pid = name.to_str().and_then(|n| n.strip_prefix(".whisperer-update-")?.split_once('-')?.0.parse().ok());
            if pid.is_some_and(is_dead) && entry.file_type().is_ok_and(|t| t.is_dir()) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

/// Whether there is certainly no process `pid`. One of another user counts as alive.
fn is_dead(pid: libc::pid_t) -> bool {
    // Zero and below mean groups of processes. Signal 0 only asks.
    pid > 0 && unsafe { libc::kill(pid, 0) } == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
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

/// The processor in the names of the release's files. `arm64`: what macOS says about it, if it does.
fn arch_for(arm64: Option<bool>) -> &'static str {
    match arm64 {
        Some(true) => "aarch64",
        Some(false) => "x86_64",
        None => std::env::consts::ARCH,
    }
}

/// This Mac's processor. A program for Intel, which runs on Apple silicon under Rosetta, would
/// otherwise keep installing itself.
fn machine_arch(run: &Run) -> &'static str {
    let output = run(&argv(&[&"/usr/sbin/sysctl", &"-n", &"hw.optional.arm64"]), CHECK_TIMEOUT);
    arch_for(output.ok().filter(|o| o.status.success()).and_then(|o| match o.stdout.trim_ascii() {
        b"1" => Some(true),
        b"0" => Some(false),
        _ => None,
    }))
}

/// Fetch the release's files `names` into `dir`.
fn download(http: &dyn Http, run: &Run, tag: &str, names: &[&str], dir: &Path) -> Result<(), UpdateError> {
    let save = |name: &str, data: &[u8]| {
        fs::write(dir.join(name), data).map_err(|e| error(format!("could not save {name}: {e}")))
    };
    let no_build = || {
        error(format!(
            "release {tag} has no build for this Mac ({}); build it with: cargo install --git {URL} --tag {tag}",
            names[0]
        ))
    };
    let release = match api(http, &format!("releases/tags/{tag}"))? {
        Answer::Found(release) => Some(release),
        // A private repository hides the list as well. A transient error on the probe falls back
        // to git rather than aborting an update that could succeed.
        Answer::Refused(404) if matches!(api(http, RELEASES), Ok(Answer::Found(_))) => {
            return Err(error(format!("there is no release {tag}")));
        }
        Answer::Refused(_) => None,
    };
    let Some(release) = release else {
        let repo = dir.join("git");
        let local = |words: &[OsString]| {
            let words = [argv(&[&"git", &"-C", &dir]), words.to_vec()].concat();
            run(&words, INSTALL_TIMEOUT).map_err(|e| error(format!("could not run git: {e}")))
        };
        let init = local(&argv(&[&"init", &"--quiet", &"--template=", &repo]))?;
        if !init.status.success() {
            return Err(error(format!("could not prepare the download with git: {}", last_line(&init))));
        }
        let tag = format!("refs/tags/{tag}");
        git(run, INSTALL_TIMEOUT, &|remote| argv(&[&"-C", &repo, &"fetch", &"--quiet", &"--depth=1", &remote, &tag]))?;
        for name in names {
            let file = local(&argv(&[&"-C", &repo, &"show", &format!("FETCH_HEAD:dist/{name}")]))?;
            if !file.status.success() {
                return Err(no_build());
            }
            save(name, &file.stdout)?;
        }
        return Ok(());
    };
    let has = |name: &&str| release["assets"].as_array().is_some_and(|all| all.iter().any(|a| a["name"] == **name));
    if !names.iter().all(has) {
        return Err(no_build());
    }
    for name in names {
        let response = get(http, &format!("{URL}/releases/download/{tag}/{name}"), INSTALL_TIMEOUT)?;
        if response.status != 200 {
            return Err(error(format!("could not download {name}: HTTP {}", response.status)));
        }
        save(name, &response.body)?;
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

    let asset = format!("whisperer-{}-apple-darwin.tar.gz", machine_arch(run));
    let checksum = format!("{asset}.sha256");
    download(http, run, tag, &[&asset, &checksum], dir)?;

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

    fn no_git(_: &[OsString], _: Duration) -> io::Result<Output> {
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
            let asset = format!("whisperer-{}-apple-darwin.tar.gz", machine_arch(&run_command));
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
        let check = check_with(&http, &no_git, &setup.link).unwrap();
        assert_eq!(check.latest.as_deref(), Some("v0.10.0"));
        assert_eq!(check.current, env!("CARGO_PKG_VERSION"));
        assert_eq!(check.url, URL);
        let seen = lock(&http.seen);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].headers, [("User-Agent".to_string(), "whisperer".to_string())]);

        let none = Fake::default().ok(LIST, "[]");
        assert_eq!(check_with(&none, &no_git, &setup.link).unwrap().latest, None);
    }

    /// A repository with the tags v0.9.2 and, with the release's files in dist/, v9.9.9.
    fn repository(setup: &Setup) -> PathBuf {
        let repo = setup.tmp.path().join("repo");
        let git = |words: &[&dyn AsRef<OsStr>]| {
            let who = argv(&[&"git", &"-c", &"user.name=t", &"-c", &"user.email=t@example.com"]);
            let unsigned = argv(&[&"-c", &"commit.gpgsign=false", &"-c", &"tag.gpgsign=false", &"-C", &repo]);
            let output = run_command(&[who, unsigned, argv(words)].concat(), INSTALL_TIMEOUT).unwrap();
            assert!(output.status.success(), "{}", last_line(&output));
        };
        fs::create_dir_all(repo.join("dist")).unwrap();
        git(&[&"init", &"--quiet", &"--template="]);
        git(&[&"commit", &"--quiet", &"--allow-empty", &"-m", &"old"]);
        for tag in ["v0.9.2", "v10.0.0-rc1", "w11.0.0"] {
            git(&[&"tag", &tag]);
        }
        fs::write(repo.join("dist").join(&setup.asset), &setup.archive).unwrap();
        fs::write(repo.join("dist").join(format!("{}.sha256", setup.asset)), &setup.sum).unwrap();
        git(&[&"add", &"--force", &"dist"]);
        git(&[&"commit", &"--quiet", &"-m", &"new"]);
        git(&[&"tag", &"--annotate", &"v9.9.9", &"-m", &"notes"]);
        repo
    }

    /// Runs commands with `repo` in the place of the SSH remote; there is no login for the other.
    fn over_ssh(repo: &Path) -> impl Fn(&[OsString], Duration) -> io::Result<Output> {
        move |command, timeout| {
            if command.iter().any(|word| word == REMOTES[0]) {
                return output(128, "", "fatal: could not read Username for 'https://github.com'\n");
            }
            let local = |word: &OsString| if word == REMOTES[1] { repo.into() } else { word.clone() };
            run_command(&command.iter().map(local).collect::<Vec<_>>(), timeout)
        }
    }

    #[test]
    fn a_private_repository_is_read_with_git() {
        let setup = Setup::new(NEW);
        let repo = repository(&setup);
        let run = over_ssh(&repo);
        let check = check_with(&Fake::default(), &run, &setup.link).unwrap();
        assert_eq!(check.latest.as_deref(), Some("v9.9.9"));
        assert_eq!(setup.install(&Fake::default(), &run).unwrap(), "9.9.9");
        assert!(fs::read_to_string(&setup.file).unwrap().contains(NEW));
        setup.assert_clean();
    }

    #[test]
    fn a_tag_without_a_program_changes_nothing() {
        let setup = Setup::new(NEW);
        let repo = repository(&setup);
        let run = over_ssh(&repo);
        let install = |tag: &str| {
            let found = Check { current: "0.1.0".into(), latest: Some(tag.into()), url: URL.into() };
            install_with(&Fake::default(), &run, &setup.link, &found).unwrap_err().0
        };
        assert!(install("v0.9.2").contains("has no build for this Mac"));
        assert!(install("v8.8.8").contains("refs/tags/v8.8.8"));
        setup.assert_untouched();
    }

    #[test]
    fn a_missing_release_of_a_public_repository_is_not_taken_for_a_private_one() {
        let setup = Setup::new(NEW);
        let git = |command: &[OsString], timeout| {
            assert_ne!(command[0], "git", "asked git");
            run_command(command, timeout)
        };
        let http = Fake::default().ok(LIST, r#"[{"tag_name": "v1.0.0"}]"#);
        assert_eq!(setup.install(&http, &git).unwrap_err().0, "there is no release v9.9.9");
        setup.assert_untouched();

        // The rate limit says nothing about the release: git knows.
        let repo = repository(&setup);
        let limited = Fake::default().ok(LIST, "[]").on(TAGGED, 403, &[], "");
        assert_eq!(setup.install(&limited, &over_ssh(&repo)).unwrap(), "9.9.9");
    }

    #[test]
    fn a_git_folder_that_cannot_be_made_is_the_error() {
        let setup = Setup::new(NEW);
        let run = |command: &[OsString], timeout| {
            assert!(!command.iter().any(|word| word == "fetch"), "went on without a repository");
            if command.iter().any(|word| word == "init") {
                return output(128, "", "hint: x\nfatal: cannot mkdir: No space left on device\n");
            }
            run_command(command, timeout)
        };
        assert_eq!(
            setup.install(&Fake::default(), &run).unwrap_err().0,
            "could not prepare the download with git: fatal: cannot mkdir: No space left on device"
        );
        setup.assert_untouched();
    }

    #[test]
    fn redirects_stay_on_https_and_end() {
        let setup = Setup::new(NEW);
        let asset = setup.download_url(&setup.asset);
        for headers in [&[("location", "http://files.example/a")][..], &[("location", "/a")], &[]] {
            let http = setup.public().on(&asset, 302, headers, "");
            let message = setup.install(&http, &run_command).unwrap_err().0;
            assert_eq!(message, "GitHub redirected to an address that isn't https");
            assert_eq!(lock(&http.seen).last().unwrap().url, asset, "went there");
        }
        let endless = setup.public().on(&asset, 302, &[("location", &asset)], "");
        assert_eq!(setup.install(&endless, &run_command).unwrap_err().0, "GitHub redirected too many times");
        assert_eq!(lock(&endless.seen).iter().filter(|r| r.url == asset).count(), MAX_REDIRECTS + 1);
        setup.assert_untouched();
    }

    #[test]
    fn a_link_in_the_archive_is_not_the_program() {
        let mut setup = Setup::new(NEW);
        let build = setup.tmp.path().join("linked");
        fs::create_dir(&build).unwrap();
        symlink("/bin/echo", build.join("whisperer")).unwrap();
        let archive = build.join(&setup.asset);
        let tar = argv(&[&"/usr/bin/tar", &"-czf", &archive, &"-C", &build, &"whisperer"]);
        assert!(run_command(&tar, INSTALL_TIMEOUT).unwrap().status.success());
        setup.archive = fs::read(&archive).unwrap();
        setup.sum = format!("{}  {}\n", sha256_hex(&setup.archive).unwrap(), setup.asset);
        let message = setup.install(&setup.public(), &run_command).unwrap_err().0;
        assert!(message.ends_with("does not contain the whisperer program"), "{message}");
        setup.assert_untouched();
    }

    #[test]
    fn what_a_killed_update_left_is_removed() {
        let setup = Setup::new(NEW);
        let bin = setup.file.parent().unwrap();
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let abandoned = bin.join(format!(".whisperer-update-{dead}-123"));
        fs::create_dir_all(abandoned.join("git")).unwrap();
        fs::write(abandoned.join("whisperer"), "half").unwrap();
        // Of a running process (this one, and launchd, which belongs to root), or nobody's.
        let mut kept: Vec<String> = [std::process::id().to_string(), "1".into(), "0".into(), "-5".into(), "x".into()]
            .map(|pid| format!(".whisperer-update-{pid}-123"))
            .into();
        kept.push(".whisperer-update-123".into());
        for name in &kept {
            fs::create_dir(bin.join(name)).unwrap();
        }
        let file = format!(".whisperer-update-{dead}-file");
        fs::write(bin.join(&file), "").unwrap();
        kept.extend([file, "whisperer".into()]);

        assert_eq!(setup.install(&setup.public(), &run_command).unwrap(), "9.9.9");
        let mut left: Vec<String> =
            fs::read_dir(bin).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        kept.sort();
        assert_eq!(left, kept);
    }

    #[test]
    fn the_program_is_for_the_processor_and_not_for_rosetta() {
        assert_eq!(arch_for(Some(true)), "aarch64");
        assert_eq!(arch_for(Some(false)), "x86_64");
        assert_eq!(arch_for(None), std::env::consts::ARCH);
        assert_eq!(machine_arch(&|_, _| output(0, "1\n", "")), "aarch64");
        assert_eq!(machine_arch(&|_, _| output(0, "0\n", "")), "x86_64");
        // An Intel Mac doesn't know the name.
        assert_eq!(machine_arch(&|_, _| output(1, "", "unknown oid")), std::env::consts::ARCH);
        assert_eq!(machine_arch(&no_git), std::env::consts::ARCH);
    }

    #[test]
    fn check_errors_say_what_to_do() {
        let setup = Setup::new(NEW);
        let message = |http: &Fake, run: &Run| check_with(http, run, &setup.link).unwrap_err().0;
        let private = Fake::default();
        assert_eq!(
            message(&private, &no_git),
            "could not read https://github.com/silverbaum/whisperer: git isn't installed (xcode-select --install)"
        );
        let denied = |_: &[OsString], _| {
            output(128, "", "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote\n")
        };
        let said = message(&private, &denied);
        assert!(said.contains("whisperer: git@github.com: Permission denied (publickey). While"), "{said}");
        assert!(said.ends_with("or run `gh auth login`"));
        let slow = |_: &[OsString], _| Err(io::ErrorKind::TimedOut.into());
        assert!(message(&private, &slow).contains("no answer in 20 s"));
        let broken = Fake::default().on(LIST, 500, &[], "");
        assert!(message(&broken, &no_git).contains("HTTP 500"));
        assert_eq!(message(&Fake::default().ok(LIST, "<html>"), &no_git), "GitHub sent an unexpected answer");

        let mut offline = Fake::default();
        offline.answers.insert(LIST.into(), Err(HttpError::Other("dns failed\u{2026}".into())));
        assert_eq!(message(&offline, &no_git), "could not reach GitHub: dns failed\u{2026}");
        offline.answers.insert(LIST.into(), Err(HttpError::Timeout));
        assert_eq!(message(&offline, &no_git), "no answer from GitHub in 20 s");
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
                let message = check_with(&http, &no_git, &exe).unwrap_err().0;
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

    #[test]
    fn download_falls_back_to_git_if_release_list_probe_errors() {
        let setup = Setup::new(NEW);
        let mut http = Fake::default().on(TAGGED, 404, &[], "");
        http.answers.insert(LIST.into(), Err(HttpError::Timeout));
        let dir = tempfile::tempdir().unwrap();
        let names = [setup.asset.as_str(), "checksum.sha256"];
        let err = download(&http, &no_git, "v9.9.9", &names, dir.path()).unwrap_err().0;
        assert!(err.contains("could not run git"), "expected git fallback, got: {err}");
    }
}
