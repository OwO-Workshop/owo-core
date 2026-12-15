//! Dev-only sandbox for tests that spawn OwO binaries.
//!
//! Every test that spawns `owo`, `owod` or an `owo-*` binary builds the command with
//! [`OwoSandbox::command`], so the child never sees the developer's real `HOME`, `~/.owo`,
//! control socket or temp dir, and any live launchd action fails loudly (`OWO_LAUNCHCTL=forbid`).
//! `tests/enforcement.rs` fails when a test file spawns a binary any other way.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Prefix of every sandbox root. Kept short so sockets inside stay under the 104-byte `sun_path`.
pub const SANDBOX_PREFIX: &str = "/tmp/owosb-";

/// The call [`unsandboxed_spawns`] looks for.
pub const SPAWN_CALL: &str = "Command::new(";

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A private temp root that doubles as `HOME` for spawned OwO binaries. Removed on drop.
#[derive(Debug)]
pub struct OwoSandbox {
    root: PathBuf,
}

impl OwoSandbox {
    /// Creates a fresh `0700` root under [`SANDBOX_PREFIX`] with `.owo/` and `tmp/` inside.
    pub fn new() -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let root = PathBuf::from(format!(
            "{SANDBOX_PREFIX}{}-{}-{nanos}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        // `create_dir`, not `create_dir_all`: never adopt a directory someone else made.
        fs::create_dir(&root)?;
        let sandbox = Self { root };
        fs::set_permissions(&sandbox.root, fs::Permissions::from_mode(0o700))?;
        for dir in [sandbox.owo_home(), sandbox.tmpdir()] {
            fs::create_dir(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(sandbox)
    }

    /// The sandbox root, which is also the child's `HOME`.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `$OWO_HOME` for the child (`<root>/.owo`).
    #[must_use]
    pub fn owo_home(&self) -> PathBuf {
        self.root.join(".owo")
    }

    /// `$OWO_CTL_SOCK` for the child (`<root>/owod.sock`, not created).
    #[must_use]
    pub fn ctl_sock(&self) -> PathBuf {
        self.root.join("owod.sock")
    }

    /// `$TMPDIR` for the child (`<root>/tmp`).
    #[must_use]
    pub fn tmpdir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// A command for `bin` with `HOME`, `OWO_HOME`, `OWO_CTL_SOCK` and `TMPDIR` inside the
    /// sandbox and `OWO_LAUNCHCTL=forbid`. Tests may override the paths with other sandbox paths.
    #[must_use]
    pub fn command(&self, bin: impl AsRef<OsStr>) -> Command {
        let mut cmd = Command::new(bin);
        cmd.env("HOME", &self.root)
            .env("OWO_HOME", self.owo_home())
            .env("OWO_CTL_SOCK", self.ctl_sock())
            .env("TMPDIR", self.tmpdir())
            .env("OWO_LAUNCHCTL", "forbid");
        cmd
    }
}

impl Drop for OwoSandbox {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.root) {
            eprintln!(
                "owo-test-support: could not remove {}: {err}",
                self.root.display()
            );
        }
    }
}

/// Returns the 1-based line numbers in `src` that spawn a process other than through
/// [`OwoSandbox::command`]: a [`SPAWN_CALL`] whose argument is not a string literal (so it could
/// name an OwO binary), or is a literal whose file name starts with `owo`.
#[must_use]
pub fn unsandboxed_spawns(src: &str) -> Vec<usize> {
    src.lines()
        .enumerate()
        .filter(|(_, line)| {
            line.match_indices(SPAWN_CALL)
                .any(|(at, _)| !is_safe_literal_program(&line[at + SPAWN_CALL.len()..]))
        })
        .map(|(idx, _)| idx + 1)
        .collect()
}

fn is_safe_literal_program(arg: &str) -> bool {
    let Some(literal) = arg.trim_start().strip_prefix('"') else {
        return false;
    };
    let Some(end) = literal.find('"') else {
        return false;
    };
    let name = literal[..end].rsplit('/').next().unwrap_or_default();
    !name.is_empty() && !name.starts_with("owo")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_flags_variable_and_owo_spawns_and_allows_system_literals() {
        let src = [
            r#"let a = Command::new("/bin/cat");"#,
            r#"let b = std::process::Command::new(env!("CARGO_BIN_EXE_owo"));"#,
            r"let c = Command::new(bin);",
            r#"let d = Command::new("owod");"#,
            r#"let e = Command::new("/usr/local/bin/owo-mux");"#,
            r"let f = sandbox.command(bin);",
            r"let g = Command::new(",
            r#"let h = Command::new("/bin/ps"); let i = Command::new(x);"#,
        ]
        .join("\n");
        assert_eq!(unsandboxed_spawns(&src), vec![2, 3, 4, 5, 7, 8]);
    }

    #[test]
    fn sandbox_command_pins_every_path_inside_the_root_and_forbids_launchctl() -> io::Result<()> {
        let sandbox = OwoSandbox::new()?;
        let root = sandbox.root().to_path_buf();
        assert!(root.to_str().is_some_and(|r| r.starts_with(SANDBOX_PREFIX)));
        assert!(sandbox.owo_home().is_dir() && sandbox.tmpdir().is_dir());
        let cmd = sandbox.command("/usr/bin/true");
        let envs: Vec<(String, String)> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
            .collect();
        for key in ["HOME", "OWO_HOME", "OWO_CTL_SOCK", "TMPDIR"] {
            let value = envs
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| Path::new(v))
                .ok_or_else(|| io::Error::other(format!("{key} not set")))?;
            assert!(value.starts_with(&root), "{key}={}", value.display());
        }
        assert!(envs.contains(&("OWO_LAUNCHCTL".to_owned(), "forbid".to_owned())));
        drop(sandbox);
        assert!(!root.exists(), "sandbox root must be removed on drop");
        Ok(())
    }
}
