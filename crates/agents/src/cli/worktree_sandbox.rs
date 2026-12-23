//! "Run freely, but only inside the worktree": a launch mode between asking
//! for every command and skipping every check.
//!
//! The mode is stored as one OxiMux-only token ([`WORKTREE_SANDBOX_FLAG`]) in
//! the agent's launch args, so it travels through settings, profiles, fresh
//! launches, restores and resumes exactly like any other flag. No agent CLI
//! knows the token: the adapter replaces it here, at the one point every
//! terminal launch passes through, with that CLI's own sandbox options.
//!
//! What it covers is the agent's **shell commands**. Claude's file tools, hooks
//! and MCP servers run outside its sandbox, and both CLIs let a command move
//! any branch of the shared repository. It guards against accidents, not
//! against an agent that is trying to get out.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

/// The token stored in an agent's launch args. Never reaches a CLI.
pub const WORKTREE_SANDBOX_FLAG: &str = "--oximux-worktree-sandbox";

const CLAUDE_SKIP_PERMISSIONS: &str = "--dangerously-skip-permissions";
const CODEX_BYPASS: &str = "--dangerously-bypass-approvals-and-sandbox";

/// Package registries a sandboxed Claude command may reach. Anything else is
/// refused; the user widens the list with `sandbox.network.allowedDomains` in
/// their own Claude settings, which Claude adds to this one. GitHub is left out
/// on purpose: a push is the easiest way for work to leave the machine.
const PACKAGE_HOSTS: [&str; 4] =
    ["registry.npmjs.org", "crates.io", "index.crates.io", "static.crates.io"];

/// Whether `adapter_id` has a sandbox this mode can drive on this platform.
/// Claude's does not exist on native Windows.
pub fn supports_worktree_sandbox(adapter_id: &str) -> bool {
    match adapter_id {
        "claude-code" => !cfg!(windows),
        "codex" => true,
        _ => false,
    }
}

/// Replace the token in Claude's `args` with its sandbox options.
///
/// Claude honours only the LAST `--settings` it is given and drops the others
/// whole, so the sandbox is merged into the one that will win. When that one
/// cannot be merged into (a file path, say) the launch fails: adding a second
/// flag would silently cost either the sandbox or the status hooks.
pub(crate) fn expand_claude(args: &mut Vec<String>) -> Result<()> {
    if !take_token(args, CLAUDE_SKIP_PERMISSIONS) {
        return Ok(());
    }
    let mut writable = package_caches();
    // macOS tools (`mktemp`, `xcrun`) use the per-user temp folder whatever
    // `TMPDIR` Claude hands them. Codex already leaves it writable.
    if cfg!(target_os = "macos") {
        writable.extend(std::env::temp_dir().canonicalize());
    }
    let sandbox = claude_sandbox(&writable);
    // `--settings=<json>` is the same flag; split it so one path handles both.
    if let Some(i) = args.iter().rposition(|a| a.starts_with("--settings=")) {
        let value = args[i]["--settings=".len()..].to_string();
        args.splice(i..=i, ["--settings".to_string(), value]);
    }
    match args.iter().rposition(|a| a == "--settings") {
        Some(i) => {
            let value = args.get_mut(i + 1).context("--settings has no value")?;
            let Ok(Value::Object(mut settings)) = serde_json::from_str::<Value>(value) else {
                bail!(
                    "the worktree sandbox can't be combined with a --settings file; \
                     put its contents inline or turn the sandbox off"
                );
            };
            if settings.contains_key("sandbox") {
                bail!("--settings already configures a sandbox; turn the worktree sandbox off to use it");
            }
            settings.insert("sandbox".into(), sandbox);
            *value = Value::Object(settings).to_string();
        }
        None => args.extend(["--settings".to_string(), json!({ "sandbox": sandbox }).to_string()]),
    }
    // Nothing asks any more: the sandbox is the check.
    args.push(CLAUDE_SKIP_PERMISSIONS.to_string());
    Ok(())
}

/// Replace the token in Codex's `args` with its sandbox options.
///
/// Codex keeps `.git` read-only, which in a linked worktree means `git commit`
/// fails: the index, objects and refs live in the main repository. Exactly
/// those directories are opened. Opening the whole `.git` does not work (Codex
/// re-protects it) and would expose the shared config and hooks.
///
/// Codex's network switch is all or nothing, so it stays off. That also stops
/// a command from downloading a package or opening a local port.
pub(crate) fn expand_codex(args: &mut Vec<String>, worktree: &Path) {
    if !take_token(args, CODEX_BYPASS) {
        return;
    }
    let mut roots = git_write_dirs(worktree);
    roots.extend(package_caches());
    // A JSON array of strings is also a TOML one, which is what `-c` parses.
    let roots: Vec<_> = roots.iter().map(|p| p.to_string_lossy()).collect();
    args.extend([
        "--sandbox".to_string(),
        "workspace-write".to_string(),
        "--ask-for-approval".to_string(),
        "never".to_string(),
        "-c".to_string(),
        format!("sandbox_workspace_write.writable_roots={}", json!(roots)),
    ]);
}

/// Remove the token, and with it `skip_all`, which would undo the sandbox if
/// both were configured. `false` when the token is absent and nothing changed.
fn take_token(args: &mut Vec<String>, skip_all: &str) -> bool {
    if !args.iter().any(|a| a == WORKTREE_SANDBOX_FLAG) {
        return false;
    }
    args.retain(|a| a != WORKTREE_SANDBOX_FLAG && a != skip_all);
    true
}

fn claude_sandbox(writable: &[PathBuf]) -> Value {
    json!({
        "enabled": true,
        // Refuse to start rather than run unprotected (Linux without bubblewrap).
        "failIfUnavailable": true,
        // Without these two, skip-permissions lets a command ask for, and get,
        // a run outside the sandbox or a connection to any host.
        "allowUnsandboxedCommands": false,
        "network": {
            "strictAllowlist": true,
            "allowedDomains": PACKAGE_HOSTS,
            // Dev servers and tests that open a local port (macOS blocks them otherwise).
            "allowLocalBinding": true,
        },
        "filesystem": { "allowWrite": writable },
    })
}

/// The parts of the shared repository a commit from a linked worktree writes.
/// Empty for a primary checkout, whose `.git` Codex offers no way to open.
fn git_write_dirs(worktree: &Path) -> Vec<PathBuf> {
    let Some((git_dir, common)) = oximux_git::linked_git_dirs(worktree) else {
        return Vec::new();
    };
    let shared = ["objects", "refs", "logs"].map(|d| common.join(d));
    std::iter::once(git_dir).chain(shared).filter(|p| p.is_dir()).collect()
}

/// Download caches a dependency install writes. Not `~/.cargo` as a whole:
/// `~/.cargo/bin` is on the user's PATH.
fn package_caches() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    [".cargo/registry", ".cargo/git", ".npm"]
        .map(|d| home.join(d))
        .into_iter()
        .filter(|p| p.is_dir())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn settings(args: &[String]) -> Value {
        let i = args.iter().rposition(|a| a == "--settings").expect("--settings");
        serde_json::from_str(&args[i + 1]).unwrap()
    }

    #[test]
    fn args_without_the_token_are_untouched() {
        let before = args(&["--settings", "/some/file.json", CLAUDE_SKIP_PERMISSIONS]);
        let mut a = before.clone();
        expand_claude(&mut a).unwrap();
        assert_eq!(a, before);
        let before = args(&[CODEX_BYPASS]);
        let mut a = before.clone();
        expand_codex(&mut a, Path::new("/nowhere"));
        assert_eq!(a, before);
    }

    #[test]
    fn claude_gets_a_closed_sandbox_and_no_prompts() {
        let mut a = args(&["--verbose", WORKTREE_SANDBOX_FLAG]);
        expand_claude(&mut a).unwrap();
        assert!(!a.iter().any(|x| x == WORKTREE_SANDBOX_FLAG));
        assert!(a.iter().any(|x| x == "--verbose"));
        assert_eq!(a.iter().filter(|x| *x == CLAUDE_SKIP_PERMISSIONS).count(), 1);
        let s = &settings(&a)["sandbox"];
        assert_eq!(s["enabled"], true);
        assert_eq!(s["failIfUnavailable"], true);
        assert_eq!(s["allowUnsandboxedCommands"], false);
        assert_eq!(s["network"]["strictAllowlist"], true);
    }

    #[test]
    fn claude_keeps_the_status_hooks_in_the_one_settings_flag() {
        for given in [
            args(&["--settings", r#"{"hooks":{"Stop":[]}}"#, WORKTREE_SANDBOX_FLAG]),
            args(&[r#"--settings={"hooks":{"Stop":[]}}"#, WORKTREE_SANDBOX_FLAG]),
        ] {
            let mut a = given;
            expand_claude(&mut a).unwrap();
            assert_eq!(a.iter().filter(|x| *x == "--settings").count(), 1);
            let s = settings(&a);
            assert!(s["hooks"]["Stop"].is_array(), "hooks must survive the merge");
            assert_eq!(s["sandbox"]["enabled"], true);
        }
    }

    #[test]
    fn claude_refuses_settings_it_cannot_merge() {
        for value in ["/home/me/settings.json", r#"{"sandbox":{"enabled":false}}"#] {
            let mut a = args(&["--settings", value, WORKTREE_SANDBOX_FLAG]);
            assert!(expand_claude(&mut a).is_err(), "{value} must not launch unprotected");
        }
    }

    #[test]
    fn codex_opens_only_what_a_commit_needs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let common = root.join("main/.git");
        let git_dir = common.join("worktrees/wt");
        for d in ["objects", "refs", "logs", "hooks", "worktrees/wt"] {
            std::fs::create_dir_all(common.join(d)).unwrap();
        }
        std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
        let wt = root.join("wt");
        std::fs::create_dir(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", git_dir.display())).unwrap();

        assert_eq!(
            git_write_dirs(&wt),
            vec![git_dir, common.join("objects"), common.join("refs"), common.join("logs")]
        );
        assert!(git_write_dirs(&root.join("main")).is_empty());

        let mut a = args(&[WORKTREE_SANDBOX_FLAG, CODEX_BYPASS]);
        expand_codex(&mut a, &wt);
        assert_eq!(a[..5], args(&["--sandbox", "workspace-write", "--ask-for-approval", "never", "-c"]));
        let value = a[5].strip_prefix("sandbox_workspace_write.writable_roots=").unwrap();
        let parsed: toml::Table = toml::from_str(&format!("v={value}")).expect("codex parses TOML");
        assert!(parsed["v"].as_array().unwrap().len() >= 4);
        assert_eq!(a.len(), 6, "the bypass flag must be gone");
    }
}
