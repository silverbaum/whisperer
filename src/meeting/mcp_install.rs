//! `whisperer mcp install`: register the meetings MCP server with Claude Code and/or Claude
//! Desktop.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value, json};

use crate::config::Env;
use crate::util::{resolve_links, write_atomic_mode};

const TARGETS: [&str; 2] = ["claude", "desktop"];

#[derive(Debug, PartialEq, Eq)]
struct InstallError(String);

struct RunOutput {
    code: i32,
    stdout: String,
    stderr: String,
}

type Runner<'a> = &'a mut dyn FnMut(&[String]) -> io::Result<RunOutput>;

fn run_external(argv: &[String]) -> io::Result<RunOutput> {
    let out = Command::new(&argv[0]).args(&argv[1..]).output()?;
    let code = out.status.code().or_else(|| out.status.signal().map(|s| -s)).unwrap_or(-1);
    Ok(RunOutput {
        code,
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

fn desktop_config_path(env: &Env) -> PathBuf {
    env.home().join("Library/Application Support/Claude/claude_desktop_config.json")
}

fn which(env: &Env, name: &str) -> Option<PathBuf> {
    let path_var = env.get("PATH")?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(name);
        if let Ok(meta) = fs::metadata(&candidate)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Some(candidate);
        }
    }
    None
}

/// Absolute whisperer executable + "mcp" (apps started from the Dock don't see ~/.local/bin).
/// Symlinks are not resolved to a versioned path; prefers `~/.local/bin/whisperer` when it points
/// to this executable.
fn server_command(env: &Env, exe: Option<&Path>) -> Result<Vec<String>, InstallError> {
    let exe = exe.ok_or_else(|| {
        InstallError("cannot find the whisperer executable; run this as `whisperer mcp install`".into())
    })?;
    let local_bin = env.home().join(".local/bin/whisperer");
    let chosen = match (fs::canonicalize(&local_bin), fs::canonicalize(exe)) {
        (Ok(a), Ok(b)) if a == b => local_bin.as_path(),
        _ => exe,
    };
    let cmd = chosen
        .to_str()
        .ok_or_else(|| InstallError(format!("executable path is not valid UTF-8: {}", chosen.display())))?;
    Ok(vec![cmd.to_string(), "mcp".into()])
}

fn register_claude(env: &Env, command: &[String], runner: Runner<'_>) -> Result<(), InstallError> {
    let Some(claude) = which(env, "claude") else {
        return Err(InstallError("Claude Code CLI (`claude`) not found on PATH".into()));
    };
    let claude = claude.to_string_lossy().into_owned();
    // May not be registered yet: ignore any failure.
    let _ =
        runner(&[claude.clone(), "mcp".into(), "remove".into(), "--scope".into(), "user".into(), "whisperer".into()]);
    let mut add =
        vec![claude, "mcp".into(), "add".into(), "--scope".into(), "user".into(), "whisperer".into(), "--".into()];
    add.extend(command.iter().cloned());
    let r = runner(&add).map_err(|e| InstallError(format!("could not run `claude mcp add`: {e}")))?;
    if r.code != 0 {
        let detail = format!("{}{}", r.stderr, r.stdout);
        let detail = detail.trim();
        return Err(InstallError(format!("`claude mcp add` failed (exit {}): {detail}", r.code)));
    }
    Ok(())
}

fn register_desktop(command: &[String], path: &Path) -> Result<(), InstallError> {
    let mut data: Map<String, Value> = match fs::read_to_string(path) {
        Ok(text) if text.is_empty() => Map::new(),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return Err(InstallError(format!("{} is not a JSON object; fix or move it and retry", path.display())));
            }
            Err(e) => {
                return Err(InstallError(format!("cannot read {}: {e}; fix or move it and retry", path.display())));
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Map::new(),
        Err(e) => {
            return Err(InstallError(format!("cannot read {}: {e}; fix or move it and retry", path.display())));
        }
    };
    if !data.get("mcpServers").is_some_and(Value::is_object) {
        data.insert("mcpServers".into(), Value::Object(Map::new()));
    }
    if let Some(Value::Object(servers)) = data.get_mut("mcpServers") {
        servers.insert("whisperer".into(), json!({"command": command[0], "args": &command[1..]}));
    }
    let mut out = serde_json::to_string_pretty(&Value::Object(data)).expect("Value serialization is infallible");
    out.push('\n');
    // The file can hold other servers' tokens: keep its mode, and make a new one private.
    let target = resolve_links(path);
    let mode = fs::metadata(&target).map(|m| m.permissions().mode() & 0o7777).unwrap_or(0o600);
    write_atomic_mode(path, out.as_bytes(), mode)
        .map_err(|e| InstallError(format!("cannot write {}: {e}", path.display())))?;
    Ok(())
}

fn desktop_msg(env: &Env) -> String {
    let path = desktop_config_path(env);
    let home = env.home();
    let shown = match path.strip_prefix(&home) {
        Ok(rel) if !rel.as_os_str().is_empty() => format!("~/{}", rel.display()),
        _ => path.display().to_string(),
    };
    format!("Claude Desktop ({shown}); restart Claude Desktop to pick it up")
}

fn install_with(
    env: &Env,
    targets: &[String],
    exe: Option<&Path>,
    runner: Runner<'_>,
    out: &mut dyn FnMut(&str),
) -> i32 {
    let chosen: Vec<&str> =
        if targets.is_empty() { vec!["claude"] } else { targets.iter().map(String::as_str).collect() };
    let unknown: Vec<&str> = chosen.iter().copied().filter(|t| !TARGETS.contains(t)).collect();
    if !unknown.is_empty() {
        out(&format!("unknown target {}; choose from {}", unknown.join(", "), TARGETS.join(", ")));
        return 1;
    }
    let command = match server_command(env, exe) {
        Ok(c) => c,
        Err(e) => {
            out(&e.0);
            return 1;
        }
    };
    let mut rc = 0;
    let mut seen: Vec<&str> = Vec::new();
    for t in chosen {
        if seen.contains(&t) {
            continue;
        }
        seen.push(t);
        let res = match t {
            "claude" => register_claude(env, &command, runner),
            "desktop" => register_desktop(&command, &desktop_config_path(env)),
            _ => unreachable!(),
        };
        match res {
            Ok(()) => {
                let label = if t == "desktop" { desktop_msg(env) } else { "Claude Code (user scope)".to_string() };
                out(&format!("registered whisperer MCP server with {label}"));
            }
            Err(e) => {
                out(&format!("{t}: {}", e.0));
                rc = 1;
            }
        }
    }
    rc
}

/// Register with every target ("claude", "desktop"; empty: claude), saying what happened through
/// `out`. Returns the exit code.
pub fn install(env: &Env, targets: &[String], out: &mut dyn FnMut(&str)) -> i32 {
    let exe = std::env::current_exe().ok();
    install_with(env, targets, exe.as_deref(), &mut run_external, out)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn make_executable(path: &Path) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, "#!/bin/sh\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn server_command_prefers_local_bin_and_preserves_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let versioned = tmp.path().join("cellar/v1.2.3/whisperer");
        make_executable(&versioned);
        let env = Env::of(&[("HOME", home.to_str().unwrap())]);

        // Without ~/.local/bin/whisperer, keeps symlink path unresolved.
        let brew_link = tmp.path().join("brew/bin/whisperer");
        fs::create_dir_all(brew_link.parent().unwrap()).unwrap();
        symlink(&versioned, &brew_link).unwrap();
        assert_eq!(
            server_command(&env, Some(&brew_link)).unwrap(),
            vec![brew_link.to_string_lossy().into_owned(), "mcp".into()]
        );

        // When ~/.local/bin/whisperer points to a different binary, does not use it.
        let other = tmp.path().join("other/whisperer");
        make_executable(&other);
        let local_bin = home.join(".local/bin/whisperer");
        fs::create_dir_all(local_bin.parent().unwrap()).unwrap();
        symlink(&other, &local_bin).unwrap();
        assert_eq!(
            server_command(&env, Some(&versioned)).unwrap(),
            vec![versioned.to_string_lossy().into_owned(), "mcp".into()]
        );

        // When ~/.local/bin/whisperer points to this executable, prefers ~/.local/bin/whisperer.
        fs::remove_file(&local_bin).unwrap();
        symlink(&versioned, &local_bin).unwrap();
        assert_eq!(
            server_command(&env, Some(&versioned)).unwrap(),
            vec![local_bin.to_string_lossy().into_owned(), "mcp".into()]
        );
        // Also when invoked through another symlink to the same versioned binary.
        assert_eq!(
            server_command(&env, Some(&brew_link)).unwrap(),
            vec![local_bin.to_string_lossy().into_owned(), "mcp".into()]
        );

        // Missing executable errors clearly.
        assert!(server_command(&env, None).is_err());
    }

    #[test]
    fn claude_target_remove_add_failures_and_missing_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let claude = bin.join("claude");
        make_executable(&claude);
        let env = Env::of(&[("PATH", bin.to_str().unwrap())]);

        let mut calls: Vec<Vec<String>> = Vec::new();
        {
            let mut ok_runner = |argv: &[String]| -> io::Result<RunOutput> {
                calls.push(argv.to_vec());
                let code = if argv.get(2).map(String::as_str) == Some("add") { 0 } else { 1 };
                Ok(RunOutput { code, stdout: "out".into(), stderr: "boom".into() })
            };
            register_claude(&env, &["/w".into(), "mcp".into()], &mut ok_runner).unwrap();
        }
        assert_eq!(
            calls[0],
            vec![
                claude.to_string_lossy().into_owned(),
                "mcp".into(),
                "remove".into(),
                "--scope".into(),
                "user".into(),
                "whisperer".into(),
            ]
        );
        assert_eq!(
            calls[1],
            vec![
                claude.to_string_lossy().into_owned(),
                "mcp".into(),
                "add".into(),
                "--scope".into(),
                "user".into(),
                "whisperer".into(),
                "--".into(),
                "/w".into(),
                "mcp".into(),
            ]
        );

        // Failed `claude mcp add` surfaces stderr/stdout detail.
        let mut fail_runner = |_argv: &[String]| -> io::Result<RunOutput> {
            Ok(RunOutput { code: 1, stdout: "out".into(), stderr: "boom".into() })
        };
        let err = register_claude(&env, &["/w".into(), "mcp".into()], &mut fail_runner).unwrap_err();
        assert!(err.0.contains("boom"), "{}", err.0);

        // Spawn error is reported clearly.
        let mut io_err_runner = |_argv: &[String]| -> io::Result<RunOutput> {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "nope"))
        };
        let err = register_claude(&env, &["/w".into(), "mcp".into()], &mut io_err_runner).unwrap_err();
        assert!(err.0.contains("could not run `claude mcp add`"), "{}", err.0);

        // Missing `claude` on PATH.
        let mut unused_runner = |_: &[String]| -> io::Result<RunOutput> { unreachable!() };
        let empty_env = Env::of(&[("PATH", tmp.path().join("none").to_str().unwrap())]);
        let err = register_claude(&empty_env, &["/w".into(), "mcp".into()], &mut unused_runner).unwrap_err();
        assert!(err.0.contains("not found"), "{}", err.0);

        // Non-executable file named `claude` on PATH is ignored.
        let non_exec_dir = tmp.path().join("nonexec");
        fs::create_dir_all(&non_exec_dir).unwrap();
        fs::write(non_exec_dir.join("claude"), "").unwrap();
        let ne_env = Env::of(&[("PATH", non_exec_dir.to_str().unwrap())]);
        assert!(register_claude(&ne_env, &["/w".into(), "mcp".into()], &mut unused_runner).is_err());
    }

    #[test]
    fn desktop_creates_merges_preserves_order_and_mode_and_rejects_invalid() {
        let tmp = tempfile::tempdir().unwrap();

        // Creates nested parent dirs with mode 0600.
        let p = tmp.path().join("a/b/c.json");
        register_desktop(&["/w".into(), "mcp".into()], &p).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&p).unwrap()).unwrap(),
            json!({"mcpServers": {"whisperer": {"command": "/w", "args": ["mcp"]}}})
        );
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);

        // Keeps existing mode (0640) on update.
        fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
        register_desktop(&["/w2".into(), "mcp".into()], &p).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640);

        // Preserves other keys and their exact order while updating whisperer.
        let q = tmp.path().join("ordered.json");
        fs::write(
            &q,
            r#"{"z_first": 1, "theme": "dark", "mcpServers": {"o": {"command": "x"}, "whisperer": {"command": "old"}, "a_last": {"command": "y"}}, "tail": true}"#,
        )
        .unwrap();
        register_desktop(&["/w".into(), "mcp".into()], &q).unwrap();
        register_desktop(&["/w2".into(), "mcp".into()], &q).unwrap();
        let text = fs::read_to_string(&q).unwrap();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        let top_keys: Vec<&str> = parsed.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(top_keys, vec!["z_first", "theme", "mcpServers", "tail"]);
        let srv_keys: Vec<&str> = parsed["mcpServers"].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(srv_keys, vec!["o", "whisperer", "a_last"]);
        assert_eq!(parsed["mcpServers"]["o"], json!({"command": "x"}));
        assert_eq!(parsed["mcpServers"]["whisperer"], json!({"command": "/w2", "args": ["mcp"]}));
        assert!(text.ends_with('\n'));

        // Empty file is treated as empty object.
        let empty = tmp.path().join("empty.json");
        fs::write(&empty, "").unwrap();
        register_desktop(&["/w".into(), "mcp".into()], &empty).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&empty).unwrap()).unwrap(),
            json!({"mcpServers": {"whisperer": {"command": "/w", "args": ["mcp"]}}})
        );

        // Non-object mcpServers is replaced while keeping other keys and their order.
        let non_obj = tmp.path().join("non_obj.json");
        fs::write(&non_obj, r#"{"first": 1, "mcpServers": null, "last": 2}"#).unwrap();
        register_desktop(&["/w".into(), "mcp".into()], &non_obj).unwrap();
        let parsed: Value = serde_json::from_str(&fs::read_to_string(&non_obj).unwrap()).unwrap();
        assert_eq!(
            parsed.as_object().unwrap().keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["first", "mcpServers", "last"]
        );
        assert_eq!(parsed["mcpServers"]["whisperer"], json!({"command": "/w", "args": ["mcp"]}));

        // Symlinked config updates target and keeps the symlink intact.
        let real_cfg = tmp.path().join("dotfiles/claude.json");
        fs::create_dir_all(real_cfg.parent().unwrap()).unwrap();
        fs::write(&real_cfg, r#"{"theme": "light"}"#).unwrap();
        let link_cfg = tmp.path().join("link.json");
        symlink(&real_cfg, &link_cfg).unwrap();
        register_desktop(&["/w".into(), "mcp".into()], &link_cfg).unwrap();
        assert!(fs::symlink_metadata(&link_cfg).unwrap().file_type().is_symlink());
        let linked: Value = serde_json::from_str(&fs::read_to_string(&real_cfg).unwrap()).unwrap();
        assert_eq!(linked["theme"], "light");
        assert_eq!(linked["mcpServers"]["whisperer"], json!({"command": "/w", "args": ["mcp"]}));

        // Invalid JSON and non-object JSON are rejected and left untouched.
        let bad = tmp.path().join("bad.json");
        fs::write(&bad, b"{nope").unwrap();
        assert!(register_desktop(&["/w".into(), "mcp".into()], &bad).is_err());
        assert_eq!(fs::read(&bad).unwrap(), b"{nope");

        let arr = tmp.path().join("arr.json");
        fs::write(&arr, b"[1, 2]").unwrap();
        let err = register_desktop(&["/w".into(), "mcp".into()], &arr).unwrap_err();
        assert!(err.0.contains("not a JSON object"), "{}", err.0);
        assert_eq!(fs::read(&arr).unwrap(), b"[1, 2]");
    }

    #[test]
    fn install_routing_dedup_unknown_and_partial_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let bin = tmp.path().join("bin");
        let exe = bin.join("whisperer");
        let claude = bin.join("claude");
        make_executable(&exe);
        make_executable(&claude);
        let env = Env::of(&[("HOME", home.to_str().unwrap()), ("PATH", bin.to_str().unwrap())]);

        let calls = std::cell::Cell::new(0usize);
        let mut runner = |argv: &[String]| -> io::Result<RunOutput> {
            if argv.get(2).map(String::as_str) == Some("add") {
                calls.set(calls.get() + 1);
            }
            Ok(RunOutput { code: 0, stdout: String::new(), stderr: String::new() })
        };

        // Empty targets -> claude; duplicate targets -> deduplicated.
        let mut out = Vec::new();
        assert_eq!(install_with(&env, &[], Some(&exe), &mut runner, &mut |s| out.push(s.to_string())), 0);
        assert_eq!(calls.get(), 1);
        assert_eq!(out, vec!["registered whisperer MCP server with Claude Code (user scope)"]);

        out.clear();
        assert_eq!(
            install_with(
                &env,
                &["claude".into(), "claude".into(), "desktop".into()],
                Some(&exe),
                &mut runner,
                &mut |s| out.push(s.to_string())
            ),
            0
        );
        assert_eq!(calls.get(), 2);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[1],
            "registered whisperer MCP server with Claude Desktop (~/Library/Application Support/Claude/claude_desktop_config.json); restart Claude Desktop to pick it up"
        );

        // Unknown target fails before running anything.
        out.clear();
        assert_eq!(install_with(&env, &["bogus".into()], Some(&exe), &mut runner, &mut |s| out.push(s.to_string())), 1);
        assert_eq!(out, vec!["unknown target bogus; choose from claude, desktop"]);

        // One target succeeds while the other fails -> exit 1, both reported.
        fs::write(desktop_config_path(&env), b"{broken").unwrap();
        out.clear();
        assert_eq!(
            install_with(&env, &["claude".into(), "desktop".into()], Some(&exe), &mut runner, &mut |s| out
                .push(s.to_string())),
            1
        );
        assert_eq!(out[0], "registered whisperer MCP server with Claude Code (user scope)");
        assert!(out[1].starts_with("desktop: cannot read "), "{}", out[1]);
    }
}
