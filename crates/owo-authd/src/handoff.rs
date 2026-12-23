//! Deterministic structured Agent Handoff Markdown generator and Tier 2/3
//! handoff execution helpers (`v2-master.md` §8).

use std::fmt::{self, Write as _};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::REDACTED;
use serde_json::{Map, Value};

use crate::error::AuthError;
use crate::keychain::CredentialBlob;
use crate::model::{validate_concrete_host_id, validate_slug, AuthProvider, SwitchTier};
use crate::secret_guard::reject_raw_credentials;

/// Default grace window allowing active Tier 2/3 coding agents to flush their
/// `handoff-<session_id>.md` file before termination.
pub const DEFAULT_HANDOFF_GRACE_TIMEOUT: Duration = Duration::from_secs(10);

/// Lower bound for configurable Tier 2/3 handoff grace timeouts.
pub const MIN_HANDOFF_GRACE_TIMEOUT: Duration = Duration::from_millis(250);

/// Upper bound for configurable Tier 2/3 handoff grace timeouts.
pub const MAX_HANDOFF_GRACE_TIMEOUT: Duration = Duration::from_secs(300);

const DEFAULT_HANDOFF_POLL_INTERVAL: Duration = Duration::from_millis(25);
const MIN_HANDOFF_POLL_INTERVAL: Duration = Duration::from_millis(5);
const MAX_NONEMPTY_CHECK_BYTES: u64 = 4_096;

/// Inputs used to render a Tier 2 or Tier 3 Agent Handoff Markdown checklist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffPlanInput {
    pub handoff_id: String,
    pub host_id: String,
    pub provider: AuthProvider,
    pub tier: SwitchTier,
    pub from_profile: Option<String>,
    pub to_profile: String,
    pub active_sessions: Vec<String>,
    pub config_dir: Option<String>,
}

/// Renders a deterministic, secret-free Agent Handoff Markdown flow for Tier 2/3 switches.
pub fn render_handoff_markdown(input: &HandoffPlanInput) -> Result<String, AuthError> {
    if !input.tier.requires_handoff() {
        return Err(AuthError::InvalidParams(format!(
            "tier '{}' does not use Agent Handoff Markdown",
            input.tier.as_str()
        )));
    }
    let host_id = validate_concrete_host_id(Some(&input.host_id))?;
    validate_slug("handoff_id", &input.handoff_id)?;
    validate_slug("to_profile", &input.to_profile)?;
    if let Some(ref from) = input.from_profile {
        validate_slug("from_profile", from)?;
    }
    for sid in &input.active_sessions {
        validate_slug("session_id", sid)?;
    }
    if let Some(ref dir) = input.config_dir {
        if dir.is_empty()
            || dir.len() > 256
            || dir.bytes().any(|b| b < 0x20 || b == 0x7F || b == b'`')
        {
            return Err(AuthError::InvalidParams(
                "config_dir must be 1..=256 printable bytes without backticks".to_owned(),
            ));
        }
        reject_raw_credentials("config_dir", dir)?;
    }

    let from_label = input.from_profile.as_deref().unwrap_or("<none>");
    let mut md = String::with_capacity(1024);

    let _ = writeln!(md, "# Agent Handoff: {} ({})", input.provider.as_str(), host_id);
    let _ = writeln!(md);
    let _ = writeln!(md, "- **Handoff ID:** `{}`", input.handoff_id);
    let _ = writeln!(md, "- **Host:** `{host_id}`");
    let _ = writeln!(md, "- **Provider:** `{}`", input.provider.as_str());
    let _ = writeln!(md, "- **Switch Tier:** `{}`", input.tier.as_str());
    let _ = writeln!(
        md,
        "- **Profile Transition:** `{from_label}` -> `{}`",
        input.to_profile
    );
    if let Some(ref dir) = input.config_dir {
        let _ = writeln!(md, "- **Target Config Dir:** `{dir}`");
    }
    let _ = writeln!(md);

    let _ = writeln!(md, "## Phase 1 — Capture Session Handoff Notes");
    if input.active_sessions.is_empty() {
        let _ = writeln!(
            md,
            "- No active `{}` sessions recorded on host `{host_id}`; proceed directly to Phase 2.",
            input.provider.as_str()
        );
    } else {
        let _ = writeln!(
            md,
            "- Prompt each active `{}` session via `session.send` to write a concise handoff file:",
            input.provider.as_str()
        );
        for sid in &input.active_sessions {
            let _ = writeln!(md, "  - `{sid}` -> `<scratch>/handoff-{sid}.md`");
        }
    }
    let _ = writeln!(md);

    let _ = writeln!(md, "## Phase 2 — Stop Sessions & Rotate Profile");
    match input.tier {
        SwitchTier::Tier2Handoff => {
            let _ = writeln!(
                md,
                "- Cleanly stop active `{}` sessions on `{host_id}`.",
                input.provider.as_str()
            );
            let _ = writeln!(
                md,
                "- Confirm via `auth.switch_confirm` (`handoff_id = {}`) to activate profile `{}` and inject Keychain env `{}`.",
                input.handoff_id,
                input.to_profile,
                input.provider.child_env_var()
            );
            let _ = writeln!(
                md,
                "- Note: Same-account token refreshes may use native `--resume <session_id>`, while cross-account switches respawn cleanly."
            );
        }
        SwitchTier::Tier3Handoff => {
            if input.provider == AuthProvider::Codex {
                let _ = writeln!(
                    md,
                    "- Cleanly stop active `codex` sessions on `{host_id}` and swap `CODEX_HOME` for profile `{}`.",
                    input.to_profile
                );
            } else {
                let _ = writeln!(
                    md,
                    "- Cleanly stop active `{}` sessions on `{host_id}` for fresh-session profile `{}`.",
                    input.provider.as_str(),
                    input.to_profile
                );
            }
            let _ = writeln!(
                md,
                "- Confirm via `auth.switch_confirm` (`handoff_id = {}`) to activate profile `{}` and inject Keychain env `{}`.",
                input.handoff_id,
                input.to_profile,
                input.provider.child_env_var()
            );
            let _ = writeln!(
                md,
                "- Attach redacted `owo-log` context summary only; never copy raw credentials into handoff notes."
            );
        }
        SwitchTier::Tier1Instant => {}
    }
    let _ = writeln!(md);

    let _ = writeln!(md, "## Phase 3 — Respawn & Resume");
    if input.active_sessions.is_empty() {
        let _ = writeln!(
            md,
            "- Launch new `{}` sessions under profile `{}` on `{host_id}`.",
            input.provider.as_str(),
            input.to_profile
        );
    } else {
        for sid in &input.active_sessions {
            let _ = writeln!(
                md,
                "- Respawn session `{sid}` under `{}` and prompt it to read `<scratch>/handoff-{sid}.md`.",
                input.to_profile
            );
        }
    }
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "> Security boundary: zero raw credentials appear in this handoff document; secrets remain in macOS Keychain."
    );

    reject_raw_credentials("handoff_markdown", &md)?;
    Ok(md)
}

/// Validates a configurable Tier 2/3 handoff grace timeout within safe bounds.
pub fn validate_handoff_grace_timeout(timeout: Duration) -> Result<Duration, AuthError> {
    if timeout < MIN_HANDOFF_GRACE_TIMEOUT || timeout > MAX_HANDOFF_GRACE_TIMEOUT {
        return Err(AuthError::InvalidParams(format!(
            "handoff grace timeout {}ms must be within {}ms..={}ms",
            timeout.as_millis(),
            MIN_HANDOFF_GRACE_TIMEOUT.as_millis(),
            MAX_HANDOFF_GRACE_TIMEOUT.as_millis()
        )));
    }
    Ok(timeout)
}

/// Prepares the deterministic `<scratch_dir>/handoff-<session_id>.md` path, hardening
/// `scratch_dir` to `0700`, refusing symlinks, and deleting any pre-existing stale file
/// from an earlier switch so the next switch never observes stale output in 0ms.
pub fn prepare_clean_handoff_file(
    scratch_dir: &Path,
    session_id: &str,
) -> Result<PathBuf, AuthError> {
    validate_slug("session_id", session_id)?;
    ensure_hardened_handoff_dir(scratch_dir)?;

    let path = scratch_dir.join(format!("handoff-{session_id}.md"));
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(AuthError::SymlinkRefused(path));
            }
            if meta.is_dir() {
                return Err(AuthError::InvalidParams(format!(
                    "handoff file path '{}' is a directory",
                    path.display()
                )));
            }
            fs::remove_file(&path)
                .map_err(|err| AuthError::io("remove stale handoff file", err))?;
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(AuthError::io("inspect handoff file", err)),
    }
    Ok(path)
}

/// Verifies that `path` exists as a regular non-symlink file containing at least one
/// non-whitespace byte (`O_NOFOLLOW`), preventing 0-byte or blank files from ending the
/// grace window prematurely.
pub fn is_non_empty_handoff_file(path: &Path) -> Result<bool, AuthError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(AuthError::io("stat handoff file", err)),
    };
    if meta.file_type().is_symlink() {
        return Err(AuthError::SymlinkRefused(path.to_path_buf()));
    }
    if !meta.is_file() || meta.len() == 0 {
        return Ok(false);
    }

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(AuthError::SymlinkRefused(path.to_path_buf()));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(AuthError::io("open handoff file", err)),
    };
    let fd_meta = file
        .metadata()
        .map_err(|err| AuthError::io("fstat handoff file", err))?;
    if !fd_meta.is_file() || fd_meta.len() == 0 {
        return Ok(false);
    }

    let mut sample = Vec::new();
    file.take(MAX_NONEMPTY_CHECK_BYTES)
        .read_to_end(&mut sample)
        .map_err(|err| AuthError::io("read handoff file", err))?;
    Ok(sample.iter().any(|b| !b.is_ascii_whitespace()))
}

/// Result of waiting for active Tier 2/3 sessions to write non-empty handoff files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffWaitOutcome {
    pub completed: Vec<PathBuf>,
    pub missing: Vec<PathBuf>,
    pub elapsed: Duration,
    pub timed_out: bool,
}

/// Polls until every path in `paths` is a non-empty regular file or `grace_timeout` elapses.
pub fn wait_for_handoff_files(
    paths: &[PathBuf],
    grace_timeout: Duration,
    poll_interval: Option<Duration>,
) -> Result<HandoffWaitOutcome, AuthError> {
    if paths.is_empty() {
        return Ok(HandoffWaitOutcome {
            completed: Vec::new(),
            missing: Vec::new(),
            elapsed: Duration::ZERO,
            timed_out: false,
        });
    }
    let started = Instant::now();
    let sleep_step = poll_interval
        .unwrap_or(DEFAULT_HANDOFF_POLL_INTERVAL)
        .max(MIN_HANDOFF_POLL_INTERVAL);

    loop {
        let mut completed = Vec::with_capacity(paths.len());
        let mut missing = Vec::new();
        for path in paths {
            if is_non_empty_handoff_file(path)? {
                completed.push(path.clone());
            } else {
                missing.push(path.clone());
            }
        }
        let elapsed = started.elapsed();
        if missing.is_empty() {
            return Ok(HandoffWaitOutcome {
                completed,
                missing,
                elapsed,
                timed_out: false,
            });
        }
        if elapsed >= grace_timeout {
            return Ok(HandoffWaitOutcome {
                completed,
                missing,
                elapsed,
                timed_out: true,
            });
        }
        let remaining = grace_timeout.saturating_sub(elapsed);
        thread::sleep(sleep_step.min(remaining));
    }
}

/// Builds non-secret child environment variables for a Tier 2/3 provider profile.
#[must_use]
pub fn profile_env_vars(
    provider: AuthProvider,
    target_profile: &str,
    config_dir: Option<&str>,
) -> Vec<(String, String)> {
    let mut vars = vec![
        ("OWO_AUTH_PROVIDER".to_owned(), provider.as_str().to_owned()),
        ("OWO_AUTH_PROFILE".to_owned(), target_profile.to_owned()),
    ];
    if let Some(dir) = config_dir.filter(|d| !d.is_empty()) {
        vars.push(("OWO_AUTH_CONFIG_DIR".to_owned(), dir.to_owned()));
        match provider {
            AuthProvider::Claude => vars.push(("CLAUDE_CONFIG_DIR".to_owned(), dir.to_owned())),
            AuthProvider::Codex => vars.push(("CODEX_HOME".to_owned(), dir.to_owned())),
            _ => {}
        }
    }
    vars
}

/// Zeroizing in-memory Tier 2/3 handoff dispatch payload carrying non-secret metadata,
/// cleaned handoff file paths, configurable grace timeout, and the optional resolved
/// Keychain `(ENV_VAR, CredentialBlob)` pair for direct child process env injection.
pub struct HandoffDispatchRequest {
    pub handoff_id: String,
    pub host_id: String,
    pub provider: AuthProvider,
    pub from_profile: Option<String>,
    pub to_profile: String,
    pub tier: SwitchTier,
    pub active_sessions: Vec<String>,
    pub handoff_files: Vec<PathBuf>,
    pub config_dir: Option<String>,
    pub grace_timeout: Duration,
    pub profile_env: Vec<(String, String)>,
    keychain_env: Option<(String, CredentialBlob)>,
}

impl HandoffDispatchRequest {
    /// Constructs a validated Tier 2/3 handoff dispatch request from a [`HandoffPlanInput`]
    /// without exposing raw credentials to metadata fields.
    pub fn new(
        plan: HandoffPlanInput,
        handoff_files: Vec<PathBuf>,
        grace_timeout: Duration,
        keychain_env: Option<(String, CredentialBlob)>,
    ) -> Result<Self, AuthError> {
        let host_id = validate_concrete_host_id(Some(&plan.host_id))?;
        validate_slug("handoff_id", &plan.handoff_id)?;
        validate_slug("to_profile", &plan.to_profile)?;
        if let Some(ref from) = plan.from_profile {
            validate_slug("from_profile", from)?;
        }
        for sid in &plan.active_sessions {
            validate_slug("session_id", sid)?;
        }
        if let Some(ref dir) = plan.config_dir {
            reject_raw_credentials("config_dir", dir)?;
        }
        let grace_timeout = validate_handoff_grace_timeout(grace_timeout)?;
        if let Some((ref var_name, ref blob)) = keychain_env {
            if var_name.is_empty()
                || !var_name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            {
                return Err(AuthError::InvalidParams(
                    "invalid child env variable name".to_owned(),
                ));
            }
            let _ = blob.as_str()?;
        }
        let profile_env = profile_env_vars(
            plan.provider,
            &plan.to_profile,
            plan.config_dir.as_deref(),
        );
        Ok(Self {
            handoff_id: plan.handoff_id,
            host_id,
            provider: plan.provider,
            from_profile: plan.from_profile,
            to_profile: plan.to_profile,
            tier: plan.tier,
            active_sessions: plan.active_sessions,
            handoff_files,
            config_dir: plan.config_dir,
            grace_timeout,
            profile_env,
            keychain_env,
        })
    }

    /// Returns the target Keychain environment variable name (never its value).
    #[must_use]
    pub fn keychain_env_var(&self) -> Option<&str> {
        self.keychain_env.as_ref().map(|(k, _)| k.as_str())
    }

    /// Exposes the `(ENV_VAR, CredentialBlob)` reference strictly for in-memory child env injection.
    #[must_use]
    pub fn keychain_credential(&self) -> Option<(&str, &CredentialBlob)> {
        self.keychain_env
            .as_ref()
            .map(|(var, blob)| (var.as_str(), blob))
    }

    /// Injects both non-secret profile env vars and any resolved Keychain credential directly
    /// into a child [`Command`] without persisting or logging secret bytes.
    pub fn apply_child_env(&self, cmd: &mut Command) -> Result<(), AuthError> {
        for (key, value) in &self.profile_env {
            cmd.env(key, value);
        }
        if let Some((ref var_name, ref blob)) = self.keychain_env {
            cmd.env(var_name, blob.as_str()?);
        }
        Ok(())
    }

    /// Builds metadata-only JSON arguments for `ptyd.auth_handoff` (zero raw credentials).
    pub fn to_ptyd_arguments(&self) -> Result<Map<String, Value>, AuthError> {
        let grace_ms = u64::try_from(self.grace_timeout.as_millis()).unwrap_or(u64::MAX);
        let mut args = Map::new();
        args.insert(
            "provider".to_owned(),
            Value::String(self.provider.as_str().to_owned()),
        );
        args.insert(
            "target_profile".to_owned(),
            Value::String(self.to_profile.clone()),
        );
        args.insert(
            "tier".to_owned(),
            Value::String(self.tier.as_str().to_owned()),
        );
        args.insert("handoff_grace_ms".to_owned(), Value::from(grace_ms));
        if let Some(ref dir) = self.config_dir {
            args.insert("config_dir".to_owned(), Value::String(dir.clone()));
        }
        if let Some(var_name) = self.keychain_env_var() {
            args.insert(
                "keychain_env_var".to_owned(),
                Value::String(var_name.to_owned()),
            );
        }
        let serialized = serde_json::to_string(&args)
            .map_err(|err| AuthError::json("serialize ptyd handoff arguments", err))?;
        reject_raw_credentials("ptyd_handoff_arguments", &serialized)?;
        Ok(args)
    }
}

impl fmt::Debug for HandoffDispatchRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandoffDispatchRequest")
            .field("handoff_id", &self.handoff_id)
            .field("host_id", &self.host_id)
            .field("provider", &self.provider)
            .field("from_profile", &self.from_profile)
            .field("to_profile", &self.to_profile)
            .field("tier", &self.tier)
            .field("active_sessions", &self.active_sessions)
            .field("handoff_files", &self.handoff_files)
            .field("config_dir", &self.config_dir)
            .field("grace_timeout", &self.grace_timeout)
            .field("profile_env", &self.profile_env)
            .field("keychain_env_var", &self.keychain_env_var())
            .field(
                "keychain_env_value",
                &if self.keychain_env.is_some() {
                    REDACTED
                } else {
                    "<none>"
                },
            )
            .finish()
    }
}

/// Formats and sanitizes a `ptyd.auth_handoff` `ResErr` or dispatch error for logs and wire
/// responses, redacting both recognized credential patterns and any active in-memory credential.
#[must_use]
pub fn format_handoff_dispatch_error(
    provider: AuthProvider,
    target_profile: &str,
    raw_error: &str,
    active_credential: Option<&CredentialBlob>,
) -> String {
    let trimmed = raw_error.trim();
    let contains_active = active_credential
        .and_then(|blob| blob.as_str().ok())
        .is_some_and(|raw| !raw.is_empty() && trimmed.contains(raw));
    let detail = if trimmed.is_empty() {
        "handoff dispatch failed".to_owned()
    } else if contains_active || reject_raw_credentials("handoff_dispatch_error", trimmed).is_err()
    {
        "(error details redacted)".to_owned()
    } else {
        let first_line: String = trimmed
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .trim()
            .chars()
            .take(180)
            .collect();
        if first_line.is_empty() {
            "handoff dispatch failed".to_owned()
        } else {
            first_line
        }
    };
    format!(
        "ptyd.auth_handoff failed for '{}' -> '{}': {detail}",
        provider.as_str(),
        target_profile
    )
}

fn ensure_hardened_handoff_dir(scratch_dir: &Path) -> Result<(), AuthError> {
    if let Err(err) = fs::symlink_metadata(scratch_dir) {
        if err.kind() == ErrorKind::NotFound {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(scratch_dir)
                .map_err(|io_err| AuthError::io("create handoff scratch dir", io_err))?;
        } else {
            return Err(AuthError::io("inspect handoff scratch dir", err));
        }
    }
    let dir_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(scratch_dir)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                AuthError::SymlinkRefused(scratch_dir.to_path_buf())
            } else if err.raw_os_error() == Some(libc::ENOTDIR) {
                AuthError::InvalidParams(format!(
                    "handoff scratch path '{}' is not a directory",
                    scratch_dir.display()
                ))
            } else {
                AuthError::io("open handoff scratch dir", err)
            }
        })?;
    let meta = dir_fd
        .metadata()
        .map_err(|err| AuthError::io("fstat handoff scratch dir", err))?;
    // SAFETY: `geteuid` is an atomic POSIX query with no memory-safety preconditions.
    let expected_uid = unsafe { libc::geteuid() };
    let actual_uid = meta.uid();
    if actual_uid != expected_uid {
        return Err(AuthError::InsecurePermissions {
            path: scratch_dir.to_path_buf(),
            mode: meta.mode() & 0o777,
            uid: actual_uid,
            expected_uid,
            reason: "handoff scratch dir owner UID mismatch".to_owned(),
        });
    }
    dir_fd
        .set_permissions(fs::Permissions::from_mode(0o700))
        .map_err(|err| AuthError::io("harden handoff scratch dir", err))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn unique_scratch(label: &str) -> Result<PathBuf, AuthError> {
        let dir = std::env::temp_dir().join(format!(
            "owo-authd-handoff-{label}-{}-{}",
            std::process::id(),
            crate::store::now_unix_ms()
        ));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|err| AuthError::io("create test scratch dir", err))?;
        Ok(dir)
    }

    #[test]
    fn prepare_clean_handoff_file_deletes_stale_file_and_refuses_symlinks() -> Result<(), AuthError>
    {
        let scratch = unique_scratch("stale")?;
        let first = prepare_clean_handoff_file(&scratch, "ses_claude_01")?;
        fs::write(&first, "# stale handoff from switch 1\n")
            .map_err(|err| AuthError::io("write stale handoff", err))?;
        assert!(is_non_empty_handoff_file(&first)?);

        // Second switch on the same session must remove the stale file before prompting.
        let second = prepare_clean_handoff_file(&scratch, "ses_claude_01")?;
        assert_eq!(first, second);
        assert!(!second.exists());
        assert!(!is_non_empty_handoff_file(&second)?);

        // Symlinked handoff path must fail closed.
        let outside = scratch.join("outside.txt");
        fs::write(&outside, "data").map_err(|err| AuthError::io("write outside", err))?;
        let sym_path = scratch.join("handoff-ses_sym_01.md");
        symlink(&outside, &sym_path).map_err(|err| AuthError::io("create symlink", err))?;
        assert!(matches!(
            prepare_clean_handoff_file(&scratch, "ses_sym_01"),
            Err(AuthError::SymlinkRefused(_))
        ));
        assert!(matches!(
            is_non_empty_handoff_file(&sym_path),
            Err(AuthError::SymlinkRefused(_))
        ));

        let _ = fs::remove_dir_all(&scratch);
        Ok(())
    }

    #[test]
    fn wait_for_handoff_files_requires_non_empty_content_and_respects_grace_timeout(
    ) -> Result<(), AuthError> {
        let scratch = unique_scratch("wait")?;
        let path = prepare_clean_handoff_file(&scratch, "ses_codex_01")?;
        // Empty and whitespace-only files must not satisfy readiness.
        fs::write(&path, "   \n\t  ").map_err(|err| AuthError::io("write whitespace", err))?;
        assert!(!is_non_empty_handoff_file(&path)?);

        let timed = wait_for_handoff_files(
            std::slice::from_ref(&path),
            Duration::from_millis(60),
            Some(Duration::from_millis(10)),
        )?;
        assert!(timed.timed_out);
        assert_eq!(timed.missing, vec![path.clone()]);
        assert!(timed.elapsed >= Duration::from_millis(50));

        // Simulate agent flushing real handoff notes mid-window after stale cleanup.
        let fresh = prepare_clean_handoff_file(&scratch, "ses_codex_01")?;
        let writer_path = fresh.clone();
        let writer = thread::spawn(move || -> Result<(), AuthError> {
            thread::sleep(Duration::from_millis(45));
            fs::write(&writer_path, "## Next steps\nContinue migration.\n")
                .map_err(|err| AuthError::io("write delayed handoff", err))
        });
        let outcome = wait_for_handoff_files(
            std::slice::from_ref(&fresh),
            Duration::from_millis(600),
            Some(Duration::from_millis(10)),
        )?;
        writer
            .join()
            .map_err(|_| AuthError::InvalidParams("handoff writer thread panicked".to_owned()))??;
        assert!(!outcome.timed_out);
        assert_eq!(outcome.completed, vec![fresh]);
        assert!(outcome.elapsed >= Duration::from_millis(35));

        fs::remove_dir_all(&scratch).map_err(|err| AuthError::io("cleanup scratch", err))?;
        Ok(())
    }

    #[test]
    fn dispatch_request_injects_child_env_and_redacts_debug_and_errors() -> Result<(), AuthError> {
        let sample_prefix = ["s", "k", "-", "a", "n", "t", "-"].concat();
        let sample_val = format!("{sample_prefix}HandoffChildEnvFixture0123456789");
        let blob = CredentialBlob::from_utf8(sample_val.clone())?;
        let req = HandoffDispatchRequest::new(
            HandoffPlanInput {
                handoff_id: "hnd_1".to_owned(),
                host_id: "local".to_owned(),
                provider: AuthProvider::Claude,
                tier: SwitchTier::Tier2Handoff,
                from_profile: Some("personal".to_owned()),
                to_profile: "team-pro".to_owned(),
                active_sessions: vec!["ses_claude_01".to_owned()],
                config_dir: Some("/tmp/claude-team".to_owned()),
            },
            Vec::new(),
            DEFAULT_HANDOFF_GRACE_TIMEOUT,
            Some(("ANTHROPIC_API_KEY".to_owned(), blob)),
        )?;

        let dbg_text = format!("{req:?}");
        assert!(!dbg_text.contains(&sample_val));
        assert!(dbg_text.contains(REDACTED));
        assert!(dbg_text.contains("ANTHROPIC_API_KEY"));

        let ptyd_args = req.to_ptyd_arguments()?;
        let args_json = serde_json::to_string(&ptyd_args)
            .map_err(|err| AuthError::json("serialize args", err))?;
        assert!(!args_json.contains(&sample_val));
        assert_eq!(
            ptyd_args.get("handoff_grace_ms").and_then(Value::as_u64),
            Some(10_000)
        );
        assert_eq!(
            ptyd_args.get("keychain_env_var").and_then(Value::as_str),
            Some("ANTHROPIC_API_KEY")
        );

        let mut cmd = Command::new("/usr/bin/env");
        cmd.env_clear();
        req.apply_child_env(&mut cmd)?;
        let out = cmd
            .output()
            .map_err(|err| AuthError::io("run env check", err))?;
        let env_out = String::from_utf8_lossy(&out.stdout);
        assert!(env_out.contains(&format!("ANTHROPIC_API_KEY={sample_val}")));
        assert!(env_out.contains("CLAUDE_CONFIG_DIR=/tmp/claude-team"));
        assert!(env_out.contains("OWO_AUTH_PROFILE=team-pro"));

        let err_msg = format_handoff_dispatch_error(
            AuthProvider::Claude,
            "team-pro",
            &format!("upstream failed with {sample_val}"),
            req.keychain_credential().map(|(_, b)| b),
        );
        assert!(!err_msg.contains(&sample_val));
        assert!(err_msg.contains("redacted"));

        // Non-prefixed opaque credential must also be redacted when passed via active_credential.
        let opaque_blob = CredentialBlob::from_utf8("OpaqueUnprefixedFixture987654321")?;
        let opaque_err = format_handoff_dispatch_error(
            AuthProvider::Claude,
            "team-pro",
            "upstream rejected OpaqueUnprefixedFixture987654321",
            Some(&opaque_blob),
        );
        assert!(!opaque_err.contains("OpaqueUnprefixedFixture987654321"));
        assert!(opaque_err.contains("redacted"));
        Ok(())
    }
}
