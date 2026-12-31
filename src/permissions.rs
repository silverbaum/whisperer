//! macOS privacy permissions whisperer depends on.
//!
//! macOS grants these to the app that launched whisperer (Terminal, iTerm, Ghostty, VS Code…), not
//! to whisperer, so messages name that app.

use std::process::{Command, Stdio};
use std::sync::OnceLock;

use objc2::runtime::AnyClass;
use objc2::{class, msg_send};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString};
use objc2_foundation::NSString;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Permission {
    InputMonitoring,
    Accessibility,
    Microphone,
    /// Meetings only: dictation never asks for it.
    ScreenRecording,
}

use Permission::*;

/// What dictation needs, in the order it is shown.
pub const DICTATION: [Permission; 3] = [InputMonitoring, Accessibility, Microphone];

impl Permission {
    /// As System Settings calls it.
    pub fn name(self) -> &'static str {
        match self {
            InputMonitoring => "Input Monitoring",
            Accessibility => "Accessibility",
            Microphone => "Microphone",
            ScreenRecording => "Screen & System Audio Recording",
        }
    }

    /// What breaks without it.
    pub fn why(self) -> &'static str {
        match self {
            InputMonitoring => "hotkey",
            Accessibility => "pasting",
            Microphone => "recording",
            ScreenRecording => "meeting recording",
        }
    }

    fn pane(self) -> &'static str {
        match self {
            InputMonitoring => "Privacy_ListenEvent",
            Accessibility => "Privacy_Accessibility",
            Microphone => "Privacy_Microphone",
            ScreenRecording => "Privacy_ScreenCapture",
        }
    }
}

// ---------------------------------------------------------------- which app

const TERM_PROGRAMS: [(&str, &str); 10] = [
    ("Apple_Terminal", "Terminal"),
    ("iTerm.app", "iTerm"),
    ("ghostty", "Ghostty"),
    ("vscode", "Visual Studio Code"),
    ("WezTerm", "WezTerm"),
    ("WarpTerminal", "Warp"),
    ("kitty", "kitty"),
    ("Hyper", "Hyper"),
    ("tabby", "Tabby"),
    ("zed", "Zed"),
];

fn host_app_from(term_program: Option<&str>, ppid: u32, ps: &dyn Fn(u32) -> Option<String>) -> String {
    let known = term_program
        .and_then(|program| TERM_PROGRAMS.iter().find(|(p, _)| *p == program))
        .map(|(_, name)| (*name).to_string());
    known.or_else(|| app_from_parents(ppid, ps)).unwrap_or_else(|| "your terminal app".into())
}

/// The app macOS will attribute whisperer's permission requests to.
pub fn host_app() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let program = std::env::var("TERM_PROGRAM").ok();
        host_app_from(program.as_deref(), std::os::unix::process::parent_id(), &ps)
    })
}

/// "PPID COMMAND" of a process. `ps`, because only it may look at root's processes, and Terminal
/// starts shells through root's `login`.
fn ps(pid: u32) -> Option<String> {
    let out =
        Command::new("ps").args(["-o", "ppid=,comm=", "-p", &pid.to_string()]).stderr(Stdio::null()).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Walk up the process tree to the first process inside an .app bundle.
fn app_from_parents(mut pid: u32, ps: &dyn Fn(u32) -> Option<String>) -> Option<String> {
    for _ in 0..20 {
        let line = ps(pid)?;
        let (ppid, command) = line.split_once(' ')?;
        if let Some((bundle, _)) = command.split_once(".app/") {
            return Some(bundle.rsplit('/').next().unwrap_or(bundle).to_string());
        }
        pid = ppid.trim().parse().ok().filter(|&p| p > 1)?;
    }
    None
}

// ---------------------------------------------------------------- checks

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrustedWithOptions(options: *const CFDictionary) -> u8;
    static kAXTrustedCheckOptionPrompt: &'static CFString;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOHIDCheckAccess(request: u32) -> u32;
    fn IOHIDRequestAccess(request: u32) -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    static AVMediaTypeAudio: &'static NSString;
}

const LISTEN_EVENT: u32 = 1; // kIOHIDRequestTypeListenEvent

/// Whether the permission is granted. A microphone permission macOS hasn't asked about yet counts
/// as granted: it asks on the first recording.
pub fn granted(p: Permission) -> bool {
    unsafe {
        match p {
            InputMonitoring => IOHIDCheckAccess(LISTEN_EVENT) == 0,
            Accessibility => AXIsProcessTrustedWithOptions(std::ptr::null()) != 0,
            Microphone => {
                let class: &AnyClass = class!(AVCaptureDevice);
                let status: isize = msg_send![class, authorizationStatusForMediaType: AVMediaTypeAudio];
                !matches!(status, 1 | 2) // restricted, denied
            }
            ScreenRecording => may_hear_apps(CGPreflightScreenCaptureAccess(), || crate::meeting::tap::probe().is_ok()),
        }
    }
}

/// Full Screen Recording is enough for a process tap. Only without it is macOS's lighter "System Audio
/// Recording Only" probed for, because that creates a tap for a moment, and macOS may ask about it.
fn may_hear_apps(screen_recording: bool, probe: impl FnOnce() -> bool) -> bool {
    screen_recording || probe()
}

/// Show the system's own prompt where there is one (which also puts the app on the list in System
/// Settings), then open the right pane.
///
/// If the terminal has `NSAudioCaptureUsageDescription` (VS Code, not Ghostty, Terminal or iTerm), macOS
/// may already have asked about system audio when `granted` probed for it, and then this asks a second
/// question. It asks anyway: the probe fails the same way whether or not macOS asked, and for the
/// other terminals nothing else puts them on the list. macOS shows this prompt only once per app.
pub fn request(p: Permission) {
    unsafe {
        match p {
            InputMonitoring => {
                IOHIDRequestAccess(LISTEN_EVENT);
            }
            Accessibility => {
                let options: CFRetained<CFDictionary<CFString, CFBoolean>> =
                    CFDictionary::from_slices(&[kAXTrustedCheckOptionPrompt], &[CFBoolean::new(true)]);
                AXIsProcessTrustedWithOptions((&raw const *options).cast());
            }
            ScreenRecording => {
                CGRequestScreenCaptureAccess();
            }
            Microphone => {}
        }
    }
    open_settings(p);
}

pub fn open_settings(p: Permission) {
    open_url(&format!("x-apple.systempreferences:com.apple.preference.security?{}", p.pane()));
}

/// Open a URL with its default app.
pub fn open_url(url: &str) {
    let child = Command::new("open").arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    if let Ok(mut child) = child {
        std::thread::spawn(move || child.wait());
    }
}

/// "iTerm needs Input Monitoring (hotkey) and Accessibility (pasting)"
pub fn summary(host: &str, missing: &[Permission]) -> String {
    let items: Vec<String> = missing.iter().map(|p| format!("{} ({})", p.name(), p.why())).collect();
    let list = match items.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => items.concat(),
    };
    format!("{host} needs {list}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_permissions_read_as_a_sentence() {
        assert_eq!(summary("iTerm", &[]), "iTerm needs ");
        assert_eq!(summary("iTerm", &[InputMonitoring]), "iTerm needs Input Monitoring (hotkey)");
        assert_eq!(
            summary("iTerm", &[InputMonitoring, Accessibility]),
            "iTerm needs Input Monitoring (hotkey) and Accessibility (pasting)"
        );
        assert_eq!(
            summary("iTerm", &DICTATION),
            "iTerm needs Input Monitoring (hotkey), Accessibility (pasting) and Microphone (recording)"
        );
    }

    #[test]
    fn a_tap_is_only_probed_without_screen_recording() {
        assert!(may_hear_apps(true, || panic!("no tap may be made when Screen Recording is on")));
        assert!(may_hear_apps(false, || true), "System Audio Recording Only");
        assert!(!may_hear_apps(false, || false));
    }

    #[test]
    fn permission_metadata_and_dictation_set() {
        assert!(!DICTATION.contains(&ScreenRecording));
        assert_eq!(DICTATION, [InputMonitoring, Accessibility, Microphone]);
        let cases = [
            (InputMonitoring, "Input Monitoring", "hotkey", "Privacy_ListenEvent"),
            (Accessibility, "Accessibility", "pasting", "Privacy_Accessibility"),
            (Microphone, "Microphone", "recording", "Privacy_Microphone"),
            (ScreenRecording, "Screen & System Audio Recording", "meeting recording", "Privacy_ScreenCapture"),
        ];
        for (perm, name, why, pane) in cases {
            assert_eq!(perm.name(), name);
            assert_eq!(perm.why(), why);
            assert_eq!(perm.pane(), pane);
        }
    }

    #[test]
    fn host_app_resolves_term_program_then_parent_bundle_then_fallback() {
        let never_ps = |_: u32| -> Option<String> { panic!("ps should not be called when TERM_PROGRAM matches") };
        for (env_val, expected) in TERM_PROGRAMS {
            assert_eq!(host_app_from(Some(env_val), 50, &never_ps), expected);
        }

        let tree = |pid| {
            Some(match pid {
                50 => "40 -zsh".to_string(),
                40 => "30 login".into(),
                30 => "1 /Applications/My Term.app/Contents/MacOS/My Term".into(),
                20 => "1 sshd".into(),
                _ => String::new(),
            })
        };
        assert_eq!(host_app_from(None, 50, &tree), "My Term");
        assert_eq!(host_app_from(Some("unknown-term"), 50, &tree), "My Term");
        assert_eq!(host_app_from(None, 20, &tree), "your terminal app");
        assert_eq!(host_app_from(None, 99, &tree), "your terminal app");
    }

    #[test]
    fn the_host_app_is_the_nearest_app_bundle_above() {
        let tree = |pid| {
            Some(match pid {
                50 => "40 -zsh".to_string(),
                40 => "30 login".into(),
                30 => "1 /Applications/My Term.app/Contents/MacOS/My Term".into(),
                20 => "1 sshd".into(),
                _ => String::new(),
            })
        };
        assert_eq!(app_from_parents(50, &tree).as_deref(), Some("My Term"));
        assert_eq!(app_from_parents(20, &tree), None);
        assert_eq!(app_from_parents(99, &tree), None);

        // Depth limit prevents infinite loops on cyclic or deeply nested process trees.
        let deep = |pid: u32| Some(format!("{} -sh", pid + 1));
        assert_eq!(app_from_parents(10, &deep), None);
        let cycle = |pid: u32| Some(format!("{pid} -sh"));
        assert_eq!(app_from_parents(10, &cycle), None);
    }
}
