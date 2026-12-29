//! Cached workspace data and shared bounded process-group runner for `owo-auth-probe`.
use crate::{
    permissions::{is_bare_daemon_bundle_id, record_has_unstable_dr, HostPermissionRecord},
    probe::ProbeObservation,
    store::now_unix_ms,
    AuthConfig, AuthError, AuthProvider,
};
use owo_ctl::agent_profile::{
    parse_usage_txt, read_tail_bounded_nofollow, ProviderQuotaReading,
    MAX_LOCAL_TELEMETRY_READ_BYTES,
};
use owo_ctl::{
    aggregate_scope_permission, is_permission_denied_io_error, is_permission_denied_message,
    normalize_lexical_path, TccDrState, TccGateBlockReason, TccGateDecision, TccProtectedFolder,
    TccScopeGate, TccScopePermission,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

/// Default timeout for bounded `owo-auth-probe` helper invocations.
pub const DEFAULT_PROBE_HELPER_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_HELPER_STDERR_BYTES: u64 = 8_192;

pub(crate) fn default_probe_helper_path() -> Result<PathBuf, AuthError> {
    std::env::current_exe()
        .map_err(|source| AuthError::Io {
            context: "Find owo-auth-probe".into(),
            source,
        })
        .map(|exe| exe.with_file_name("owo-auth-probe"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    cwd: PathBuf,
}

#[derive(Deserialize)]
struct Report {
    issues: Option<Vec<Value>>,
    profiles: Vec<ProbeObservation>,
    quota: Option<ProviderQuotaReading>,
}
#[derive(Default)]
struct Snapshot {
    cwd: PathBuf,
    tickets: Vec<Value>,
    updated: Option<u64>,
    failed: bool,
}
#[derive(Default)]
struct Cache {
    active: Option<PathBuf>,
    snapshots: VecDeque<Snapshot>,
    profiles: Vec<ProbeObservation>,
    quota: Option<ProviderQuotaReading>,
}

#[derive(Default)]
pub(crate) struct Workspace {
    cache: Arc<Mutex<Cache>>,
    tcc_gate: Arc<Mutex<TccScopeGate>>,
    pub helper: Option<(PathBuf, std::time::Duration)>,
}

/// Runs an external helper binary in its own process group under a single bounded deadline,
/// reading stdout and stderr concurrently so pipe buffers cannot stall the child.
/// Kills the whole process group on timeout or cancellation and sanitizes failure details.
pub(crate) fn run_helper_bounded(
    helper: &Path,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<Vec<u8>> {
    use std::{
        io::{Error, ErrorKind, Read},
        os::unix::process::CommandExt,
        process::Stdio,
        time::Instant,
    };
    let mut cmd = Command::new(helper);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::other("probe output unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::other("probe stderr unavailable"))?;
    let deadline = Instant::now() + timeout;
    thread::scope(|scope| {
        let out_reader = scope.spawn(move || {
            let mut bytes = Vec::new();
            stdout
                .take((owo_ctl::MAX_FRAME_BYTES / 2 + 1) as u64)
                .read_to_end(&mut bytes)?;
            Ok::<_, Error>(bytes)
        });
        let err_reader = scope.spawn(move || {
            let mut bytes = Vec::new();
            stderr.take(MAX_HELPER_STDERR_BYTES).read_to_end(&mut bytes)?;
            Ok::<_, Error>(bytes)
        });
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                kill_helper_tree(&mut child)?;
                return Err(Error::new(ErrorKind::Interrupted, "probe cancelled"));
            }
            if Instant::now() >= deadline {
                kill_helper_tree(&mut child)?;
                return Err(Error::new(ErrorKind::TimedOut, "probe timed out"));
            }
            thread::sleep(Duration::from_millis(25));
        };
        let bytes = out_reader
            .join()
            .map_err(|_| Error::other("probe reader failed"))??;
        let err_bytes = err_reader
            .join()
            .map_err(|_| Error::other("probe stderr reader failed"))??;
        if !status.success() {
            let stderr_text = String::from_utf8_lossy(&err_bytes);
            let detail = sanitize_helper_failure(status.code(), &stderr_text);
            return Err(Error::other(detail));
        }
        if bytes.len() > owo_ctl::MAX_FRAME_BYTES / 2 {
            return Err(Error::other("probe output oversize"));
        }
        Ok(bytes)
    })
}

fn kill_helper_tree(child: &mut std::process::Child) -> std::io::Result<()> {
    // SAFETY: this is our still-unreaped child and its private process group.
    if unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) } != 0 {
        let _ = child.kill();
    }
    let _ = child.wait()?;
    Ok(())
}

fn sanitize_helper_failure(code: Option<i32>, stderr: &str) -> String {
    let trimmed = stderr.trim();
    let code_label = match code {
        Some(c) => format!("exited with status {c}"),
        None => "terminated by signal".to_owned(),
    };
    if trimmed.is_empty() {
        return format!("probe helper {code_label}");
    }
    if crate::secret_guard::reject_raw_credentials("probe_stderr", trimmed).is_err() {
        return format!("probe helper {code_label} (stderr redacted)");
    }
    let first_line: String = trimmed
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .chars()
        .take(180)
        .collect();
    if first_line.is_empty() {
        format!("probe helper {code_label}")
    } else {
        format!("probe helper {code_label}: {first_line}")
    }
}

/// Keep the whole helper process tree on a single deadline. Read concurrently
/// so a response larger than the OS pipe buffer cannot stall the helper.
fn refresh(
    helper: &Path,
    cwd: &Path,
    providers: &[String],
    timeout: Duration,
) -> std::io::Result<Report> {
    let mut args = Vec::with_capacity(providers.len().saturating_add(1));
    args.push("--workspace".to_owned());
    args.extend(providers.iter().cloned());
    let bytes = run_helper_bounded(helper, &args, Some(cwd), timeout, None)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn cached_usage() -> Option<ProviderQuotaReading> {
    let home = std::env::var_os("OWO_HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".owo")))?;
    let bytes = read_tail_bounded_nofollow(
        &home.join("cache/usage.txt"),
        MAX_LOCAL_TELEMETRY_READ_BYTES,
    )?;
    parse_usage_txt(&String::from_utf8_lossy(&bytes), now_unix_ms())
}

impl Cache {
    fn apply(&mut self, root: PathBuf, report: Option<Report>) {
        self.active = None;
        let mut snapshot = self
            .snapshots
            .iter()
            .position(|s| s.cwd == root)
            .and_then(|i| self.snapshots.remove(i))
            .unwrap_or_else(|| Snapshot {
                cwd: root,
                ..Snapshot::default()
            });
        snapshot.failed = true;
        if let Some(report) = report {
            if let Some(issues) = report.issues {
                snapshot.tickets = issues;
                snapshot.updated = Some(now_unix_ms());
                snapshot.failed = false;
            }
            self.profiles = report.profiles;
            if report.quota.is_some() {
                self.quota = report.quota;
            }
        }
        self.snapshots.push_front(snapshot);
        self.snapshots.truncate(32);
    }
}
impl Workspace {
    /// Overrides the `$HOME` used by this workspace's [`TccScopeGate`] (tests).
    pub fn set_tcc_home_override(&self, home: Option<PathBuf>) {
        if let Ok(mut gate) = self.tcc_gate.lock() {
            gate.set_home_override(home);
        }
    }

    /// Explicitly unlocks a paused protected folder scope when DR is healthy.
    pub fn unlock_tcc_scope(&self, folder: TccProtectedFolder) -> bool {
        self.tcc_gate
            .lock()
            .ok()
            .is_some_and(|mut gate| gate.unlock_scope(folder))
    }

    /// Returns canonical permission slugs (`documents_folder`, ...) for currently latched scopes.
    #[must_use]
    pub fn latched_folder_slugs(&self) -> Vec<&'static str> {
        self.tcc_gate
            .lock()
            .ok()
            .map(|gate| gate.latched_folder_slugs())
            .unwrap_or_default()
    }

    /// Synchronizes [`TccScopeGate`] DR health and fail-closed aggregated folder permissions from
    /// persisted local rows. Requires `dev.owo.authd` affirmatively stable and zero unstable
    /// Mux/bare-daemon rows.
    pub fn sync_tcc_from_permissions(&self, rows: &[HostPermissionRecord]) {
        let Ok(mut gate) = self.tcc_gate.lock() else {
            return;
        };
        let any_unstable = rows.iter().any(|r| {
            record_has_unstable_dr(r)
                && (r.bundle_id == "dev.owo.mux" || is_bare_daemon_bundle_id(&r.bundle_id))
        });
        let own_verified_stable = rows
            .iter()
            .any(|r| r.dr_stable && r.bundle_id == "dev.owo.authd");
        let dr_state = if any_unstable {
            TccDrState::Unstable
        } else if own_verified_stable {
            TccDrState::Stable
        } else {
            TccDrState::Unaudited
        };

        let mut aggregated: BTreeMap<TccProtectedFolder, (TccScopePermission, bool)> =
            BTreeMap::new();
        for row in rows {
            if !matches!(
                row.bundle_id.as_str(),
                "dev.owo.authd" | "dev.owo.auth-probe" | "dev.owo.mux" | "dev.owo.ptyd"
            ) {
                continue;
            }
            let Some(folder) = TccProtectedFolder::from_permission_slug(&row.permission) else {
                continue;
            };
            let perm = TccScopePermission::parse_status(row.status.as_str());
            let next = aggregate_scope_permission(aggregated.get(&folder).copied(), perm, false);
            aggregated.insert(folder, next);
        }
        gate.apply_permission_snapshot(dr_state, &aggregated);
    }

    fn build_reply(
        &self,
        cache: &Cache,
        snapshot: Option<&Snapshot>,
        refreshing: bool,
        paused: Option<(TccProtectedFolder, TccGateBlockReason)>,
        config: &AuthConfig,
    ) -> Result<Map<String, Value>, AuthError> {
        let profiles = cache
            .profiles
            .iter()
            .filter(|p| config.is_provider_enabled(p.provider))
            .collect::<Vec<_>>();
        let mut quota = Vec::new();
        if config.is_provider_enabled(AuthProvider::Agy) {
            quota.extend(cache.quota.clone());
        }
        if self.helper.is_none() {
            quota.extend(cached_usage());
        }
        let updated = snapshot.and_then(|s| s.updated);
        let failed = snapshot.is_some_and(|s| s.failed);
        let mut payload = json!({
            "refreshing": refreshing,
            "tickets": snapshot.map(|s| &s.tickets),
            "updated_unix_ms": updated,
            "failed": failed,
            "stale": failed || updated.is_none_or(|t| now_unix_ms().saturating_sub(t) > 300_000),
            "profiles": profiles,
            "quotas": quota,
        });
        if let Some((folder, reason)) = paused {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("tcc_paused".into(), Value::Bool(true));
                if let Some(slug) = folder.permission_slug() {
                    obj.insert("tcc_folder".into(), Value::String(slug.to_owned()));
                }
                if let Some(label) = folder.display_name() {
                    obj.insert("tcc_folder_label".into(), Value::String(label.to_owned()));
                }
                obj.insert("tcc_reason".into(), Value::String(reason.as_str().to_owned()));
            }
        }
        crate::service::to_json_map(&payload)
    }

    fn paused_reply(
        &self,
        cwd: &Path,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
        config: &AuthConfig,
    ) -> Result<Map<String, Value>, AuthError> {
        let lexical = normalize_lexical_path(cwd);
        let cache = self
            .cache
            .lock()
            .map_err(|_| AuthError::Conflict("Workspace cache unavailable".into()))?;
        let snapshot = cache
            .snapshots
            .iter()
            .find(|s| s.cwd == lexical || s.cwd == cwd);
        self.build_reply(&cache, snapshot, false, Some((folder, reason)), config)
    }

    pub fn query(
        &self,
        query: Query,
        start: bool,
        config: &AuthConfig,
    ) -> Result<Map<String, Value>, AuthError> {
        let cwd = query.cwd;
        if !cwd.is_absolute() || cwd.as_os_str().len() > 4096 {
            return Err(AuthError::InvalidParams(
                "Expected an absolute workspace directory".into(),
            ));
        }

        // Fail closed BEFORE any filesystem syscall (`canonicalize`) or helper spawn.
        let gate_decision = self
            .tcc_gate
            .lock()
            .map_err(|_| AuthError::Conflict("TCC gate unavailable".into()))?
            .gate_path(&cwd);
        if let TccGateDecision::Paused { folder, reason } = gate_decision {
            return self.paused_reply(&cwd, folder, reason, config);
        }

        let raw_cwd = cwd.clone();
        let cwd = match std::fs::canonicalize(&cwd) {
            Ok(canon) => canon,
            Err(err) => {
                if is_permission_denied_io_error(&err) {
                    let link_target = std::fs::read_link(&raw_cwd).ok().map(|t| {
                        if t.is_absolute() {
                            t
                        } else {
                            raw_cwd.parent().map_or(t.clone(), |p| p.join(&t))
                        }
                    });
                    if let Ok(mut gate) = self.tcc_gate.lock() {
                        let folder = gate
                            .observe_io_error(&raw_cwd, &err)
                            .or_else(|| {
                                link_target
                                    .as_deref()
                                    .and_then(|t| gate.observe_io_error(t, &err))
                            });
                        if let Some(folder) = folder {
                            drop(gate);
                            return self.paused_reply(
                                &raw_cwd,
                                folder,
                                TccGateBlockReason::EpermLatched,
                                config,
                            );
                        }
                    }
                    // Never spawn helper on an EPERM-denied directory even if unclassified.
                    return Err(AuthError::Io {
                        context: "Access workspace directory".into(),
                        source: err,
                    });
                }
                cwd
            }
        };
        // Re-check canonicalized path in case a symlink outside Documents pointed INTO Documents.
        if cwd != raw_cwd {
            let canon_decision = self
                .tcc_gate
                .lock()
                .map_err(|_| AuthError::Conflict("TCC gate unavailable".into()))?
                .gate_path(&cwd);
            if let TccGateDecision::Paused { folder, reason } = canon_decision {
                return self.paused_reply(&cwd, folder, reason, config);
            }
        }
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| AuthError::Conflict("Workspace cache unavailable".into()))?;
        if start {
            if let Some(active) = &cache.active {
                if active != &cwd {
                    return Err(AuthError::Conflict(
                        "Another workspace is refreshing. Retry when complete.".into(),
                    ));
                }
            } else {
                let (helper, timeout) = match &self.helper {
                    Some(fixture) => fixture.clone(),
                    None => (default_probe_helper_path()?, DEFAULT_PROBE_HELPER_TIMEOUT),
                };
                let providers = config.enabled_provider_names();
                let root = cwd.clone();
                let orig_root = raw_cwd;
                let shared = self.cache.clone();
                let gate_shared = self.tcc_gate.clone();
                thread::Builder::new()
                    .name("workspace-probe".into())
                    .spawn(move || {
                        let report = match refresh(&helper, &root, &providers, timeout) {
                            Ok(rep) => {
                                if rep.issues.is_some() {
                                    if let Ok(mut gate) = gate_shared.lock() {
                                        gate.observe_success(&root);
                                        gate.observe_success(&orig_root);
                                    }
                                }
                                Some(rep)
                            }
                            Err(err) => {
                                let msg = err.to_string();
                                if is_permission_denied_io_error(&err)
                                    || is_permission_denied_message(&msg)
                                {
                                    if let Ok(mut gate) = gate_shared.lock() {
                                        let _ = gate
                                            .observe_io_error(&root, &err)
                                            .or_else(|| gate.observe_error_message(&root, &msg))
                                            .or_else(|| gate.observe_io_error(&orig_root, &err))
                                            .or_else(|| {
                                                gate.observe_error_message(&orig_root, &msg)
                                            });
                                    }
                                }
                                eprintln!("Workspace refresh failed: {msg}");
                                None
                            }
                        };
                        let Ok(mut cache) = shared.lock() else {
                            eprintln!("Workspace cache unavailable");
                            return;
                        };
                        cache.apply(root, report);
                    })
                    .map_err(|source| AuthError::Io {
                        context: "Start workspace refresh".into(),
                        source,
                    })?;
                cache.active = Some(cwd.clone());
            }
        }
        let snapshot = cache.snapshots.iter().find(|s| s.cwd == cwd);
        self.build_reply(
            &cache,
            snapshot,
            cache.active.as_ref() == Some(&cwd),
            None,
            config,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, time::Duration};

    #[test]
    fn timeout_is_bounded_and_never_retries() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("owo-probe-{}", std::process::id()));
        fs::create_dir(&root)?;
        let helper = root.join("probe");
        fs::write(&helper, "#!/bin/sh\necho called >> calls\nsleep 10\n")?;
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
        let result = refresh(&helper, &root, &[], Duration::from_secs(2));
        let calls = fs::read_to_string(root.join("calls"))?;
        fs::remove_dir_all(&root)?;
        assert_eq!(calls, "called\n");
        assert!(matches!(result,Err(e) if e.kind()==std::io::ErrorKind::TimedOut));
        Ok(())
    }

    #[test]
    fn cache_apply_clears_failed_on_empty_issues_and_preserves_tickets_on_gh_error() {
        let mut cache = Cache::default();
        let dir = PathBuf::from("/tmp/owo-non-git-workspace");

        // Non-git or disabled-gh report with empty issues clears failed & updates timestamp.
        cache.apply(
            dir.clone(),
            Some(Report {
                issues: Some(Vec::new()),
                profiles: Vec::new(),
                quota: None,
            }),
        );
        let snap = cache.snapshots.front();
        assert!(snap.is_some_and(|s| !s.failed && s.updated.is_some() && s.tickets.is_empty()));

        // Seed cached ticket, then simulate an actual `gh` error (`issues: None`).
        cache.apply(
            dir.clone(),
            Some(Report {
                issues: Some(vec![json!({"number": 42, "title": "Cached"})]),
                profiles: Vec::new(),
                quota: None,
            }),
        );
        let prev_updated = cache.snapshots.front().and_then(|s| s.updated);
        cache.apply(
            dir,
            Some(Report {
                issues: None,
                profiles: Vec::new(),
                quota: None,
            }),
        );
        let after_err = cache.snapshots.front();
        assert!(
            after_err.is_some_and(|s| s.failed && s.updated == prev_updated && s.tickets.len() == 1)
        );
    }

    #[test]
    fn query_canonicalizes_cwd_cache_keys_across_symlinks() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = std::env::temp_dir().join(format!(
            "owo-authd-cwd-canon-{}",
            std::process::id()
        ));
        let real = root.join("real-repo");
        let link = root.join("link-repo");
        fs::create_dir_all(&real)?;
        std::os::unix::fs::symlink(&real, &link)?;

        let ws = Workspace::default();
        let canon = fs::canonicalize(&real)?;
        ws.cache
            .lock()
            .map_err(|_| "lock poisoned")?
            .apply(
                canon,
                Some(Report {
                    issues: Some(vec![json!({"number": 7, "title": "Canonical hit"})]),
                    profiles: Vec::new(),
                    quota: None,
                }),
            );

        let reply = ws.query(Query { cwd: link }, false, &AuthConfig::default())?;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(reply.get("failed"), Some(&Value::Bool(false)));
        assert_eq!(reply.get("stale"), Some(&Value::Bool(false)));
        let tickets = reply
            .get("tickets")
            .and_then(Value::as_array)
            .ok_or("expected cached tickets via symlinked cwd")?;
        assert_eq!(tickets.len(), 1);
        assert_eq!(tickets[0]["title"], "Canonical hit");
        Ok(())
    }

    #[test]
    fn tcc_gate_blocks_protected_folder_with_zero_spawns_until_explicit_unlock()
    -> Result<(), Box<dyn std::error::Error>> {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!(
            "owo-authd-tcc-gate-470-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let _guard = TempDirGuard(root.clone());
        let fake_home = root.join("home");
        let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
        let symlink_into_docs = root.join("link-to-docs");
        fs::create_dir_all(&docs_repo)?;
        std::os::unix::fs::symlink(&docs_repo, &symlink_into_docs)?;

        let calls_file = root.join("calls");
        let eperm_flag = root.join("eperm");
        let helper = root.join("probe");
        fs::write(
            &helper,
            format!(
                "#!/bin/sh\necho called >> '{}'\nif [ -e '{}' ]; then echo 'Operation not permitted' >&2; exit 1; fi\necho '{{\"issues\":[{{\"number\":470,\"title\":\"Unlocked\"}}],\"profiles\":[],\"quota\":null}}'\n",
                calls_file.display(),
                eperm_flag.display()
            ),
        )?;
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;

        let ws = Workspace {
            helper: Some((helper, Duration::from_secs(2))),
            ..Workspace::default()
        };
        ws.set_tcc_home_override(Some(fake_home));

        let r1 = ws.query(
            Query {
                cwd: docs_repo.clone(),
            },
            true,
            &AuthConfig::default(),
        )?;
        assert_eq!(r1.get("tcc_paused"), Some(&Value::Bool(true)));
        assert_eq!(
            r1.get("tcc_reason"),
            Some(&Value::String("dr_unaudited".into()))
        );
        assert_eq!(r1.get("refreshing"), Some(&Value::Bool(false)));
        assert!(!calls_file.exists());
        assert_eq!(ws.latched_folder_slugs(), vec!["documents_folder"]);

        ws.tcc_gate
            .lock()
            .map_err(|_| "gate lock")?
            .set_dr_state(TccDrState::Unstable);
        let r1_unstable = ws.query(
            Query {
                cwd: docs_repo.clone(),
            },
            true,
            &AuthConfig::default(),
        )?;
        assert_eq!(r1_unstable.get("tcc_paused"), Some(&Value::Bool(true)));
        assert_eq!(
            r1_unstable.get("tcc_reason"),
            Some(&Value::String("dr_unstable".into()))
        );
        assert!(!calls_file.exists());

        // Symlink outside Documents pointing INTO Documents must also fail closed with 0 spawns.
        let r_sym = ws.query(
            Query {
                cwd: symlink_into_docs,
            },
            true,
            &AuthConfig::default(),
        )?;
        assert_eq!(r_sym.get("tcc_paused"), Some(&Value::Bool(true)));
        assert!(!calls_file.exists());

        ws.tcc_gate
            .lock()
            .map_err(|_| "gate lock")?
            .set_dr_state(TccDrState::Stable);
        let r2 = ws.query(
            Query {
                cwd: docs_repo.clone(),
            },
            true,
            &AuthConfig::default(),
        )?;
        assert_eq!(r2.get("tcc_paused"), Some(&Value::Bool(true)));
        assert_eq!(r2.get("tcc_reason"), Some(&Value::String("unapproved".into())));
        assert!(!calls_file.exists());

        // Explicit not_determined and denied scopes also produce 0 spawns.
        for (perm, expected) in [
            (TccScopePermission::NotDetermined, "not_determined"),
            (TccScopePermission::Denied, "denied"),
        ] {
            ws.tcc_gate
                .lock()
                .map_err(|_| "gate lock")?
                .set_scope_permission(TccProtectedFolder::Documents, perm);
            let r_perm = ws.query(
                Query {
                    cwd: docs_repo.clone(),
                },
                true,
                &AuthConfig::default(),
            )?;
            assert_eq!(r_perm.get("tcc_paused"), Some(&Value::Bool(true)));
            assert_eq!(r_perm.get("tcc_reason"), Some(&Value::String(expected.into())));
            assert!(!calls_file.exists());
        }

        fs::write(&eperm_flag, b"1")?;
        assert!(ws.unlock_tcc_scope(TccProtectedFolder::Documents));
        let r3 = ws.query(
            Query {
                cwd: docs_repo.clone(),
            },
            true,
            &AuthConfig::default(),
        )?;
        assert_eq!(r3.get("refreshing"), Some(&Value::Bool(true)));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if ws.latched_folder_slugs().contains(&"documents_folder") {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ws.latched_folder_slugs(), vec!["documents_folder"]);
        assert_eq!(fs::read_to_string(&calls_file)?.lines().count(), 1);

        let r4 = ws.query(
            Query {
                cwd: docs_repo.clone(),
            },
            true,
            &AuthConfig::default(),
        )?;
        assert_eq!(r4.get("tcc_paused"), Some(&Value::Bool(true)));
        assert_eq!(
            r4.get("tcc_reason"),
            Some(&Value::String("eperm_latched".into()))
        );
        assert_eq!(fs::read_to_string(&calls_file)?.lines().count(), 1);

        fs::remove_file(&eperm_flag)?;
        assert!(ws.unlock_tcc_scope(TccProtectedFolder::Documents));
        let _ = ws.query(
            Query {
                cwd: docs_repo.clone(),
            },
            true,
            &AuthConfig::default(),
        )?;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut unlocked_title = None;
        while std::time::Instant::now() < deadline {
            let status = ws.query(
                Query {
                    cwd: docs_repo.clone(),
                },
                false,
                &AuthConfig::default(),
            )?;
            if status.get("refreshing") == Some(&Value::Bool(false)) {
                unlocked_title = status
                    .get("tickets")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|t| t.get("title"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if unlocked_title.is_some() {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(unlocked_title.as_deref(), Some("Unlocked"));
        assert_eq!(fs::read_to_string(&calls_file)?.lines().count(), 2);
        assert!(ws.latched_folder_slugs().is_empty());

        Ok(())
    }
}
