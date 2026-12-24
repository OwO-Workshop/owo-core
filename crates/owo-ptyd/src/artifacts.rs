//! Session discovery and validated preview/launch effects owned by the PTY service.
use crate::multibox::CommandRunner;
use crate::service::PtydError;
use owo_ctl::artifacts::{
    artifact_kind_from_path, format_relative_age, is_external_open_artifact, ArtifactEntry,
};
use owo_ctl::{TccGateBlockReason, TccGateDecision, TccProtectedFolder, TccScopeGate};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Result of a TCC-gated artifact directory scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatedArtifactScan {
    pub files: Vec<ArtifactEntry>,
    pub tcc_paused: bool,
    pub paused_folder: Option<TccProtectedFolder>,
    pub paused_reason: Option<TccGateBlockReason>,
}

/// Reads a bounded, binary-safe UTF-8 lossy preview of `path` (capped at `max_bytes`).
#[must_use]
pub fn read_file_preview(path: &Path, max_bytes: usize) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return "[File unavailable]".to_owned();
    };
    if meta.is_dir() {
        return "[Directory]".to_owned();
    }
    let cap = max_bytes.clamp(64, 64 * 1024);
    let Ok(file) = File::open(path) else {
        return "[Unable to read file]".to_owned();
    };
    let mut buf = Vec::with_capacity(cap.min(meta.len() as usize));
    if file.take(cap as u64).read_to_end(&mut buf).is_err() {
        return "[Unable to read file]".to_owned();
    }
    if buf.is_empty() {
        return "[Empty file]".to_owned();
    }
    let check_len = buf.len().min(512);
    if buf[..check_len].contains(&0u8) {
        return format!("[Binary file — {} bytes]", meta.len());
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if (meta.len() as usize) > buf.len() {
        text.push_str("\n… [truncated]");
    }
    text
}

fn collect_artifacts_from_dir_checked(
    dir: &Path,
    seen_paths: &mut HashSet<PathBuf>,
    items: &mut Vec<(SystemTime, String, &'static str, PathBuf)>,
) -> io::Result<()> {
    let rd = fs::read_dir(dir)?;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty() || name_str.starts_with('.') {
            continue;
        }
        let full = entry.path();
        let Ok(meta) = fs::symlink_metadata(&full) else {
            continue;
        };
        // Skip symlinks (e.g. `latest.html`), subdirectories, and special files.
        if !meta.file_type().is_file() {
            continue;
        }
        let Some(kind) = artifact_kind_from_path(&full) else {
            continue;
        };
        let dedup_key = fs::canonicalize(&full).unwrap_or_else(|_| full.clone());
        if !seen_paths.insert(dedup_key) {
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        items.push((mtime, name_str.to_owned(), kind, full));
    }
    Ok(())
}

fn collect_artifacts_from_dir(
    dir: &Path,
    seen_paths: &mut HashSet<PathBuf>,
    items: &mut Vec<(SystemTime, String, &'static str, PathBuf)>,
) {
    let _ = collect_artifacts_from_dir_checked(dir, seen_paths, items);
}

fn finalize_artifact_entries(
    mut items: Vec<(SystemTime, String, &'static str, PathBuf)>,
    max_items: usize,
) -> Vec<ArtifactEntry> {
    let now = SystemTime::now();
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    items
        .into_iter()
        .take(max_items)
        .map(|(mtime, title, kind, path)| {
            let updated_label = if mtime == UNIX_EPOCH {
                "—".to_owned()
            } else {
                now.duration_since(mtime).ok().map_or_else(
                    || "just now".to_owned(),
                    |d| format_relative_age(d.as_secs()),
                )
            };
            ArtifactEntry {
                title,
                kind: kind.to_owned(),
                updated_label,
                preview: String::new(),
                path: Some(path),
                remote_ref: None,
            }
        })
        .collect()
}

fn sanitize_session_dir_component(session_id: &str) -> Option<&str> {
    let trimmed = session_id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.starts_with('.')
        || trimmed.contains("..")
    {
        return None;
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        Some(trimmed)
    } else {
        None
    }
}

/// Scans an OwO artifacts directory behind [`TccScopeGate`], performing zero filesystem syscalls
/// against protected folders when DR is unstable, unapproved, or `EPERM`-latched.
#[must_use]
pub fn scan_artifacts_dir_gated(
    artifacts_dir: &Path,
    max_items: usize,
    gate: &mut TccScopeGate,
) -> GatedArtifactScan {
    if max_items == 0 {
        return GatedArtifactScan {
            files: Vec::new(),
            tcc_paused: false,
            paused_folder: None,
            paused_reason: None,
        };
    }
    if let TccGateDecision::Paused { folder, reason } = gate.gate_path(artifacts_dir) {
        return GatedArtifactScan {
            files: Vec::new(),
            tcc_paused: true,
            paused_folder: Some(folder),
            paused_reason: Some(reason),
        };
    }
    let mut seen_paths = HashSet::new();
    let mut items = Vec::new();
    if let Err(err) = collect_artifacts_from_dir_checked(artifacts_dir, &mut seen_paths, &mut items)
    {
        if let Some(folder) = gate.observe_io_error(artifacts_dir, &err) {
            return GatedArtifactScan {
                files: Vec::new(),
                tcc_paused: true,
                paused_folder: Some(folder),
                paused_reason: Some(TccGateBlockReason::EpermLatched),
            };
        }
    } else {
        gate.observe_success(artifacts_dir);
    }
    GatedArtifactScan {
        files: finalize_artifact_entries(items, max_items),
        tcc_paused: false,
        paused_folder: None,
        paused_reason: None,
    }
}

/// Scans session and workspace artifact directories behind [`TccScopeGate`].
///
/// Always checks `$OWO_HOME/artifacts` (unprotected) independently, and performs ZERO filesystem
/// syscalls against `session_cwd` or its workspace ancestors whenever `session_cwd` falls inside a
/// paused/unapproved/DR-unstable/EPERM-latched TCC folder.
#[must_use]
pub fn scan_session_artifacts_gated(
    session_id: &str,
    session_cwd: &Path,
    owo_home_override: Option<&Path>,
    max_items: usize,
    gate: &mut TccScopeGate,
) -> GatedArtifactScan {
    if max_items == 0 {
        return GatedArtifactScan {
            files: Vec::new(),
            tcc_paused: false,
            paused_folder: None,
            paused_reason: None,
        };
    }
    let Some(safe_sid) = sanitize_session_dir_component(session_id) else {
        return GatedArtifactScan {
            files: Vec::new(),
            tcc_paused: false,
            paused_folder: None,
            paused_reason: None,
        };
    };

    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut items: Vec<(SystemTime, String, &'static str, PathBuf)> = Vec::new();

    if let Some(owo_artifacts) = owo_home_override.map(|root| root.join("artifacts")) {
        for dir in [owo_artifacts.join(safe_sid), owo_artifacts] {
            if !gate.gate_path(&dir).is_allowed() {
                continue;
            }
            let Ok(canon_dir) = fs::canonicalize(&dir) else {
                continue;
            };
            if !visited_dirs.insert(canon_dir) {
                continue;
            }
            if let Err(err) = collect_artifacts_from_dir_checked(&dir, &mut seen_paths, &mut items)
            {
                let _ = gate.observe_io_error(&dir, &err);
            }
        }
    }

    // Fail closed BEFORE `fs::canonicalize(session_cwd)` or ancestor `.git` stat.
    if let TccGateDecision::Paused { folder, reason } = gate.gate_path(session_cwd) {
        return GatedArtifactScan {
            files: finalize_artifact_entries(items, max_items),
            tcc_paused: true,
            paused_folder: Some(folder),
            paused_reason: Some(reason),
        };
    }

    let cwd = match fs::canonicalize(session_cwd) {
        Ok(canon) => canon,
        Err(err) => {
            if let Some(folder) = gate.observe_io_error(session_cwd, &err) {
                return GatedArtifactScan {
                    files: finalize_artifact_entries(items, max_items),
                    tcc_paused: true,
                    paused_folder: Some(folder),
                    paused_reason: Some(TccGateBlockReason::EpermLatched),
                };
            }
            session_cwd.to_owned()
        }
    };
    let workspace_root = cwd
        .ancestors()
        .find(|p| gate.check_path(p).is_allowed() && p.join(".git").exists())
        .unwrap_or(&cwd);

    let ws_candidates = [
        session_cwd.join(".owo").join("artifacts").join(safe_sid),
        workspace_root.join(".owo").join("artifacts").join(safe_sid),
        session_cwd.join(".owo").join("artifacts"),
        workspace_root.join(".owo").join("artifacts"),
        workspace_root.join("artifacts"),
    ];

    let mut paused: Option<(TccProtectedFolder, TccGateBlockReason)> = None;
    for dir in ws_candidates {
        if let TccGateDecision::Paused { folder, reason } = gate.gate_path(&dir) {
            paused = Some((folder, reason));
            break;
        }
        let canon_dir = match fs::canonicalize(&dir) {
            Ok(c) => c,
            Err(err) => {
                if let Some(folder) = gate.observe_io_error(&dir, &err) {
                    paused = Some((folder, TccGateBlockReason::EpermLatched));
                    break;
                }
                continue;
            }
        };
        if !visited_dirs.insert(canon_dir) {
            continue;
        }
        if let Err(err) = collect_artifacts_from_dir_checked(&dir, &mut seen_paths, &mut items) {
            if let Some(folder) = gate.observe_io_error(&dir, &err) {
                paused = Some((folder, TccGateBlockReason::EpermLatched));
                break;
            }
        }
    }

    if let Some((folder, reason)) = paused {
        return GatedArtifactScan {
            files: finalize_artifact_entries(items, max_items),
            tcc_paused: true,
            paused_folder: Some(folder),
            paused_reason: Some(reason),
        };
    }

    gate.observe_success(session_cwd);
    GatedArtifactScan {
        files: finalize_artifact_entries(items, max_items),
        tcc_paused: false,
        paused_folder: None,
        paused_reason: None,
    }
}

/// Scans an OwO artifacts directory (`$OWO_HOME/artifacts/`) for real artifact files
/// (`.html`, `.md`, `.txt`, `.png`, `.json`, `.pdf`), skipping dotfiles, directories, symlinks,
/// and non-artifact files, sorted newest-first with real relative ages.
#[must_use]
pub fn scan_artifacts_dir(artifacts_dir: &Path, max_items: usize) -> Vec<ArtifactEntry> {
    if max_items == 0 {
        return Vec::new();
    }
    let mut seen_paths = HashSet::new();
    let mut items = Vec::new();
    collect_artifacts_from_dir(artifacts_dir, &mut seen_paths, &mut items);
    finalize_artifact_entries(items, max_items)
}

/// Scans the artifact directories visible to `session_id` and its `session_cwd`:
/// - `$OWO_HOME/artifacts/<session_id>/` (session-specific artifacts),
/// - `$OWO_HOME/artifacts/` (top-level global artifacts such as `artifact.sh` reports and Proof Artifacts),
/// - `<session_cwd>/.owo/artifacts/<session_id>/` and `<workspace_root>/.owo/artifacts/<session_id>/`,
/// - `<session_cwd>/.owo/artifacts/`, `<workspace_root>/.owo/artifacts/`, and `<workspace_root>/artifacts/`
///   (top-level regular files only; other sessions' subdirectories, dotfiles, and symlinks are never traversed).
///
/// Fails closed on invalid/traversal session identifiers.
#[must_use]
pub fn scan_session_artifacts(
    session_id: &str,
    session_cwd: &Path,
    owo_home_override: Option<&Path>,
    max_items: usize,
) -> Vec<ArtifactEntry> {
    if max_items == 0 {
        return Vec::new();
    }
    let Some(safe_sid) = sanitize_session_dir_component(session_id) else {
        return Vec::new();
    };
    let cwd = fs::canonicalize(session_cwd).unwrap_or_else(|_| session_cwd.to_owned());
    let workspace_root = cwd
        .ancestors()
        .find(|p| p.join(".git").exists())
        .unwrap_or(&cwd);
    let mut candidate_dirs: Vec<PathBuf> = Vec::with_capacity(7);
    if let Some(owo_artifacts) = owo_home_override.map(|root| root.join("artifacts")) {
        candidate_dirs.push(owo_artifacts.join(safe_sid));
        candidate_dirs.push(owo_artifacts);
    }
    candidate_dirs.push(session_cwd.join(".owo").join("artifacts").join(safe_sid));
    candidate_dirs.push(workspace_root.join(".owo").join("artifacts").join(safe_sid));
    candidate_dirs.push(session_cwd.join(".owo").join("artifacts"));
    candidate_dirs.push(workspace_root.join(".owo").join("artifacts"));
    candidate_dirs.push(workspace_root.join("artifacts"));

    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut items: Vec<(SystemTime, String, &'static str, PathBuf)> = Vec::new();
    for dir in candidate_dirs {
        let Ok(canon_dir) = fs::canonicalize(&dir) else {
            continue;
        };
        if !visited_dirs.insert(canon_dir) {
            continue;
        }
        collect_artifacts_from_dir(&dir, &mut seen_paths, &mut items);
    }
    finalize_artifact_entries(items, max_items)
}

/// Validate the same local file policy before preview or external launch.
fn validate_file(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("artifact path must be absolute".to_owned());
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err("artifact path must not contain relative segments".to_owned());
    }

    let meta = fs::symlink_metadata(path).map_err(|e| format!("artifact unavailable: {e}"))?;
    if !meta.file_type().is_file() {
        return Err("artifact path must be a regular non-symlink file".to_owned());
    }

    Ok(())
}

pub fn validate_artifact_path(path: &Path) -> Result<(), String> {
    validate_file(path)?;
    if artifact_kind_from_path(path).is_none() {
        return Err("unsupported artifact extension".to_owned());
    }
    Ok(())
}

pub(crate) fn open(
    path: &Path,
    runner: &dyn CommandRunner,
    store: &crate::db::PtydStore,
) -> Result<Value, PtydError> {
    let external_open = if path.extension().is_none() {
        // Legacy pulled files may be stored under host/sha256 without an extension;
        // check `cached.remote_path` for supported external-open classification.
        validate_file(path).map_err(PtydError::InvalidParams)?;
        let host = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let sha = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let Some(cached) = store
            .get_cached_artifact(host, sha)?
            .filter(|c| Path::new(&c.local_path) == path)
        else {
            return Err(PtydError::InvalidParams("Unknown cached artifact".into()));
        };
        let remote = Path::new(&cached.remote_path);
        if artifact_kind_from_path(remote).is_some() {
            is_external_open_artifact(remote)
        } else {
            false
        }
    } else {
        validate_artifact_path(path).map_err(PtydError::InvalidParams)?;
        is_external_open_artifact(path)
    };
    if !external_open {
        return Ok(json!({"opened":false,"path":path,"preview":read_file_preview(path, 6*1024)}));
    }
    let file = path
        .to_str()
        .ok_or_else(|| PtydError::InvalidParams("Expected UTF-8 path".into()))?
        .to_owned();
    let launch = |program: &str, args: &[String]| {
        runner.run(program, args).map_err(|e| match e {
            crate::multibox::MultiBoxError::Io { source, .. }
                if source.kind() == std::io::ErrorKind::TimedOut =>
            {
                PtydError::Ctl(owo_ctl::CtlError::Timeout(
                    "Artifact opener timed out".to_owned(),
                ))
            }
            other => PtydError::from(other),
        })
    };
    #[cfg(target_os = "macos")]
    let output = launch("/usr/bin/open", &["--".into(), file])?;
    #[cfg(not(target_os = "macos"))]
    let output = launch("xdg-open", &[file])?;
    if output.status_code != 0 {
        return Err(PtydError::Io {
            context: "Open artifact".into(),
            source: std::io::Error::other(format!(
                "Viewer exited with status {}",
                output.status_code
            )),
        });
    }
    Ok(json!({"opened":true,"path":path}))
}

pub(crate) fn session_history(home: &Path, id: &str) -> Vec<ArtifactEntry> {
    sanitize_session_dir_component(id).map_or_else(Vec::new, |s| {
        scan_artifacts_dir(&home.join("artifacts").join(s), 25)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn scan_session_artifacts_includes_top_level_global_files_and_fails_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "owo-ptyd-global-arts-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let owo_home = root.join("owo-home");
        let global_arts = owo_home.join("artifacts");
        let sess_dir = global_arts.join("sess-1");
        let other_sess_dir = global_arts.join("sess-2");
        let ws = root.join("repo");
        fs::create_dir_all(&sess_dir)?;
        fs::create_dir_all(&other_sess_dir)?;
        fs::create_dir_all(ws.join(".git"))?;
        fs::create_dir_all(ws.join(".owo/artifacts"))?;

        let global_report = global_arts.join("proof-report.html");
        let sess_plan = sess_dir.join("session-plan.md");
        let ws_note = ws.join(".owo/artifacts/workspace-note.md");
        let other_secret = other_sess_dir.join("other-only.md");
        let dotfile = global_arts.join(".hidden.md");
        let symlink_alias = global_arts.join("latest.html");

        fs::write(&global_report, "<h1>Proof</h1>")?;
        fs::write(&sess_plan, "# Plan")?;
        fs::write(&ws_note, "# Workspace")?;
        fs::write(&other_secret, "# Private")?;
        fs::write(&dotfile, "# Hidden")?;
        std::os::unix::fs::symlink(&global_report, &symlink_alias)?;

        let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::open(&ws_note)?.set_modified(base + Duration::from_secs(10))?;
        File::open(&sess_plan)?.set_modified(base + Duration::from_secs(20))?;
        File::open(&global_report)?.set_modified(base + Duration::from_secs(30))?;

        let entries = scan_session_artifacts("sess-1", &ws, Some(&owo_home), 25);
        let titles: Vec<&str> = entries.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["proof-report.html", "session-plan.md", "workspace-note.md"],
            "expected newest-first global + session + workspace artifacts"
        );
        assert!(
            !titles.iter().any(|t| matches!(*t, "other-only.md" | ".hidden.md" | "latest.html")),
            "must exclude sibling session subdirs, dotfiles, and symlinks"
        );

        let bounded = scan_session_artifacts("sess-1", &ws, Some(&owo_home), 2);
        assert_eq!(bounded.len(), 2);
        assert_eq!(bounded[0].title, "proof-report.html");

        let traversal = scan_session_artifacts("../sess-1", &ws, Some(&owo_home), 25);
        assert!(
            traversal.is_empty(),
            "traversal session_id must fail closed and never leak global or workspace files"
        );

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn scan_session_artifacts_gated_blocks_unhealthy_dr_and_latches_eperm_until_unlock()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "owo-ptyd-tcc-gate-470-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let fake_home = root.join("home");
        let owo_home = fake_home.join(".owo");
        let docs_ws = fake_home.join("Documents").join("workspace").join("repo");
        let ws_arts = docs_ws.join("artifacts");
        fs::create_dir_all(owo_home.join("artifacts"))?;
        fs::create_dir_all(docs_ws.join(".git"))?;
        fs::create_dir_all(&ws_arts)?;
        fs::write(owo_home.join("artifacts/global-note.md"), "# Global")?;
        fs::write(ws_arts.join("docs-report.md"), "# Protected")?;

        let mut gate = TccScopeGate::with_home(Some(fake_home));

        // 1. Default dr_stable == false -> global ~/.owo/artifacts still scans, protected Documents
        //    workspace is paused with 0 workspace syscalls.
        let r1 = scan_session_artifacts_gated("sess-1", &docs_ws, Some(&owo_home), 25, &mut gate);
        assert!(r1.tcc_paused);
        assert_eq!(r1.paused_folder, Some(TccProtectedFolder::Documents));
        assert_eq!(r1.paused_reason, Some(TccGateBlockReason::DrUnstable));
        assert_eq!(
            r1.files.iter().map(|f| f.title.as_str()).collect::<Vec<_>>(),
            vec!["global-note.md"]
        );

        // 2. DR stable but scope unapproved -> still paused.
        gate.set_dr_stable(true);
        let r2 = scan_session_artifacts_gated("sess-1", &docs_ws, Some(&owo_home), 25, &mut gate);
        assert!(r2.tcc_paused);
        assert_eq!(
            r2.paused_reason,
            Some(TccGateBlockReason::PermissionUnapproved)
        );
        assert!(!r2.files.iter().any(|f| f.title == "docs-report.md"));

        // 3. Explicit unlock against an unreadable dir (EPERM/EACCES) latches closed so follow-up
        //    scans perform 0 syscalls even after permissions are restored until explicit unlock.
        assert!(gate.unlock_scope(TccProtectedFolder::Documents));
        fs::set_permissions(&ws_arts, fs::Permissions::from_mode(0o000))?;
        let r3 = scan_session_artifacts_gated("sess-1", &docs_ws, Some(&owo_home), 25, &mut gate);
        fs::set_permissions(&ws_arts, fs::Permissions::from_mode(0o700))?;
        // Note: if running as root, chmod 000 might still be readable; handle both deterministically.
        if !r3.tcc_paused {
            gate.latch_eperm(TccProtectedFolder::Documents);
        } else {
            assert_eq!(r3.paused_reason, Some(TccGateBlockReason::EpermLatched));
        }

        // While latched, even though `ws_arts` is readable again, follow-up scan MUST stay paused.
        let r4 = scan_session_artifacts_gated("sess-1", &docs_ws, Some(&owo_home), 25, &mut gate);
        assert!(r4.tcc_paused);
        assert_eq!(r4.paused_reason, Some(TccGateBlockReason::EpermLatched));
        assert!(!r4.files.iter().any(|f| f.title == "docs-report.md"));

        // 4. Explicit user unlock clears the latch and scans workspace artifacts cleanly.
        assert!(gate.unlock_scope(TccProtectedFolder::Documents));
        let r5 = scan_session_artifacts_gated("sess-1", &docs_ws, Some(&owo_home), 25, &mut gate);
        assert!(!r5.tcc_paused);
        assert!(r5.files.iter().any(|f| f.title == "docs-report.md"));
        assert!(r5.files.iter().any(|f| f.title == "global-note.md"));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
