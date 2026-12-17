//! Shared sandboxed command launcher and unsandboxed-spawn enforcement for `crates/owo-cli/tests/*`.
#![allow(dead_code)]

use std::path::{Component, Path, PathBuf};
use std::process::Command;

use owo_cli::doctor_backup::ManifestDiscoveryRoots;

/// Prefix every `owo-cli` integration test temp root lives under.
const SANDBOX_ROOT_PREFIX: &str = "/tmp/owo";

/// Validates that `path` sits strictly under `/tmp/owo*` with no `..` traversal components.
pub fn assert_sandbox_root(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let in_root = path
        .to_str()
        .is_some_and(|p| p.starts_with(SANDBOX_ROOT_PREFIX));
    let escapes = path.components().any(|c| c == Component::ParentDir);
    if in_root && !escapes {
        Ok(())
    } else {
        Err(format!(
            "'{}' is outside {SANDBOX_ROOT_PREFIX}*; tests must never reach live HOME or LaunchAgents",
            path.display()
        )
        .into())
    }
}

/// The sole sanctioned way `crates/owo-cli/tests/*` spawns the `owo` binary.
///
/// Pins `HOME`, `OWO_HOME`, `TMPDIR`, `OWO_LAUNCHCTL=forbid`, `OWO_APP_LAUNCH=forbid`, and
/// `OWO_APP_BUNDLE_DIRS=""`, and clears host prefix/socket/signing variables so tests can never
/// touch the developer's live `~/Library/LaunchAgents`, `launchd`, `/Applications/OwO *.app`,
/// or `~/.config/owo/owo.toml`.
pub fn sandboxed_owo_cmd(
    home: &Path,
    owo_home: &Path,
) -> Result<Command, Box<dyn std::error::Error>> {
    assert_sandbox_root(home)?;
    assert_sandbox_root(owo_home)?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_owo"));
    cmd.env("HOME", home)
        .env("OWO_HOME", owo_home)
        .env("TMPDIR", home)
        .env("OWO_LAUNCHCTL", "forbid")
        .env("OWO_APP_LAUNCH", "forbid")
        .env("OWO_APP_BUNDLE_DIRS", "")
        .env_remove("HOMEBREW_PREFIX")
        .env_remove("OWO_PREFIX")
        .env_remove("OWO_CTL_SOCK")
        .env_remove("OWO_DEV_CERT")
        .env_remove("OWO_CODESIGN_IDENTITY")
        .env_remove("OWO_TEAM_ID")
        .env_remove("OWO_TEST_BIN_DIR")
        .env_remove("OWO_MACROS_BIN");
    Ok(cmd)
}

/// Builds hermetically isolated [`ManifestDiscoveryRoots`] with empty `app_bundle_dirs` and
/// `legacy_toml_path: None` so library calls never touch live `/Applications`, `~/Applications`,
/// or `$HOME/.config/owo/owo.toml`.
#[must_use]
pub fn isolated_roots(
    owo_home: &Path,
    install_prefix: Option<PathBuf>,
) -> ManifestDiscoveryRoots {
    ManifestDiscoveryRoots {
        install_prefix,
        owo_home: owo_home.to_path_buf(),
        app_bundle_dirs: Vec::new(),
        legacy_toml_path: None,
    }
}

/// Scans Rust test source code and returns `(1-based line, trimmed line)` for every direct
/// `Command::new(...)` call that could spawn `owo`, `owod`, or `owo-*` outside `sandboxed_owo_cmd`.
#[must_use]
pub fn find_unsandboxed_owo_spawns(source: &str) -> Vec<(usize, String)> {
    let mut violations = Vec::new();
    for (idx, raw_line) in source.lines().enumerate() {
        let mut cursor = raw_line.split("//").next().unwrap_or("");
        while let Some(pos) = cursor.find("Command::new(") {
            let arg = cursor[pos + "Command::new(".len()..].trim();
            let is_safe_non_owo_literal = arg.starts_with('"')
                && !arg.starts_with("\"owo\"")
                && !arg.starts_with("\"owod\"")
                && !arg.starts_with("\"owo-")
                && !arg.contains("/owo\"")
                && !arg.contains("/owod\"")
                && !arg.contains("/owo-");
            if !is_safe_non_owo_literal {
                violations.push((idx + 1, raw_line.trim().to_owned()));
                break;
            }
            cursor = &cursor[pos + "Command::new(".len()..];
        }
    }
    violations
}
