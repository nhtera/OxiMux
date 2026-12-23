//! "Run freely, but only inside the worktree": a launch mode between asking
//! for every command and skipping every check.
//!
//! The mode is stored as one OxiMux-only token ([`WORKTREE_SANDBOX_FLAG`]) in
//! Claude Code's launch args, so it travels through settings, profiles, fresh
//! launches, restores and resumes exactly like any other flag. The CLI does not
//! know the token: the adapter replaces it here, at the one point every terminal
//! launch passes through, with Claude's own sandbox options.
//!
//! What it covers is the agent's **shell commands**. Claude's file tools, hooks
//! and MCP servers run outside the sandbox, and a command can still move any
//! branch of the shared repository. It guards against accidents, not against an
//! agent that is trying to get out.
//!
//! Codex has a sandbox too, but its network switch is all or nothing: no package
//! installs and no local ports, which reads as a broken agent. Not offered yet.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

/// The token stored in an agent's launch args. Never reaches a CLI.
pub const WORKTREE_SANDBOX_FLAG: &str = "--oximux-worktree-sandbox";

const CLAUDE_SKIP_PERMISSIONS: &str = "--dangerously-skip-permissions";

/// Package registries a sandboxed Claude command may reach. Anything else is
/// refused; the user widens the list with `sandbox.network.allowedDomains` in
/// their own Claude settings, which Claude adds to this one. GitHub is left out
/// on purpose: a push is the easiest way for work to leave the machine.
const PACKAGE_HOSTS: [&str; 4] =
    ["registry.npmjs.org", "crates.io", "index.crates.io", "static.crates.io"];

/// Whether `adapter_id` has a sandbox this mode can drive on this platform.
/// Claude's does not exist on native Windows.
pub fn supports_worktree_sandbox(adapter_id: &str) -> bool {
    adapter_id == "claude-code" && !cfg!(windows)
}

/// Replace the token in Claude's `args` with its sandbox options.
///
/// Claude honours only the LAST `--settings` it is given and drops the others
/// whole, so the sandbox is merged into the one that will win. When that one
/// cannot be merged into (a file path, say) the launch fails: adding a second
/// flag would silently cost either the sandbox or the status hooks.
pub(crate) fn expand_claude(args: &mut Vec<String>) -> Result<()> {
    if !args.iter().any(|a| a == WORKTREE_SANDBOX_FLAG) {
        return Ok(());
    }
    args.retain(|a| a != WORKTREE_SANDBOX_FLAG && a != CLAUDE_SKIP_PERMISSIONS);
    let mut writable = package_caches();
    // macOS tools (`mktemp`, `xcrun`) use the per-user temp folder whatever
    // `TMPDIR` Claude hands them.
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
}
