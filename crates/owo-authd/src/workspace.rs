//! Cached workspace data. Only an explicit refresh starts the separate probe binary.
use crate::{probe::ProbeObservation, store::now_unix_ms, AuthConfig, AuthError, AuthProvider};
use owo_ctl::agent_profile::{
    parse_usage_txt, read_tail_bounded_nofollow, ProviderQuotaReading,
    MAX_LOCAL_TELEMETRY_READ_BYTES,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    thread,
};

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
    pub helper: Option<(PathBuf, std::time::Duration)>,
}

/// Keep the whole helper process tree on a single deadline. Read concurrently
/// so a response larger than the OS pipe buffer cannot stall the helper.
fn refresh(
    helper: &Path,
    cwd: &Path,
    providers: &[String],
    timeout: std::time::Duration,
) -> std::io::Result<Report> {
    use std::{
        io::{Error, Read},
        os::unix::process::CommandExt,
        process::Stdio,
        time::{Duration, Instant},
    };
    let mut child = Command::new(helper)
        .arg("--workspace")
        .args(providers)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::other("probe output unavailable"))?;
    let deadline = Instant::now() + timeout;
    thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let mut bytes = Vec::new();
            stdout
                .take((owo_ctl::MAX_FRAME_BYTES / 2 + 1) as u64)
                .read_to_end(&mut bytes)?;
            Ok::<_, Error>(bytes)
        });
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                // SAFETY: this is our still-unreaped child and its private process group.
                if unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) } != 0 {
                    child.kill()?;
                }
                child.wait()?;
                return Err(Error::new(std::io::ErrorKind::TimedOut, "probe timed out"));
            }
            thread::sleep(Duration::from_millis(25));
        };
        let bytes = reader
            .join()
            .map_err(|_| Error::other("probe reader failed"))??;
        if !status.success() || bytes.len() > owo_ctl::MAX_FRAME_BYTES / 2 {
            return Err(Error::other("probe unavailable or oversize"));
        }
        Ok(serde_json::from_slice(&bytes)?)
    })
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
                    None => (
                        std::env::current_exe()
                            .map_err(|source| AuthError::Io {
                                context: "Find owo-auth-probe".into(),
                                source,
                            })?
                            .with_file_name("owo-auth-probe"),
                        std::time::Duration::from_secs(30),
                    ),
                };
                let providers = config.enabled_provider_names();
                let root = cwd.clone();
                let shared = self.cache.clone();
                thread::Builder::new()
                    .name("workspace-probe".into())
                    .spawn(move || {
                        let report = refresh(&helper, &root, &providers, timeout)
                            .map_err(|err| eprintln!("Workspace refresh failed: {err}"))
                            .ok();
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
        crate::service::to_json_map(&json!({
            "refreshing":cache.active.as_ref()==Some(&cwd),
            "tickets":snapshot.map(|s|&s.tickets),
            "updated_unix_ms":updated,
            "failed":failed,
            "stale":failed || updated.is_none_or(|t|now_unix_ms().saturating_sub(t)>300_000),
            "profiles":profiles,
            "quotas":quota,
        }))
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
}
