//! Session discovery and validated preview/launch effects owned by the PTY service.
use crate::multibox::CommandRunner;
use crate::service::PtydError;
use owo_ctl::artifacts::{
    artifact_kind_from_path, format_relative_age, is_external_open_artifact, ArtifactEntry,
};
use owo_ctl::{
    is_permission_denied_io_error, TccGateBlockReason, TccGateDecision, TccProtectedFolder,
    TccScopeGate,
};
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

impl GatedArtifactScan {
    #[must_use]
    pub const fn allowed(files: Vec<ArtifactEntry>) -> Self {
        Self {
            files,
            tcc_paused: false,
            paused_folder: None,
            paused_reason: None,
        }
    }

    #[must_use]
    pub const fn paused(
        files: Vec<ArtifactEntry>,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
    ) -> Self {
        Self {
            files,
            tcc_paused: true,
            paused_folder: Some(folder),
            paused_reason: Some(reason),
        }
    }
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

fn observe_io_err_with_symlink(
    gate: &mut TccScopeGate,
    primary: &Path,
    fallback: Option<&Path>,
    err: &io::Error,
) -> Option<TccProtectedFolder> {
    if !is_permission_denied_io_error(err) {
        return None;
    }
    gate.observe_io_error(primary, err)
        .or_else(|| fallback.and_then(|p| gate.observe_io_error(p, err)))
        .or_else(|| {
            fs::read_link(primary).ok().and_then(|target| {
                let resolved = if target.is_absolute() {
                    target
                } else {
                    primary.parent().map_or(target.clone(), |p| p.join(&target))
                };
                gate.observe_io_error(&resolved, err)
            })
        })
}

fn scan_artifacts_dir_impl(
    artifacts_dir: &Path,
    max_items: usize,
    mut gate: Option<&mut TccScopeGate>,
) -> GatedArtifactScan {
    if max_items == 0 {
        return GatedArtifactScan::allowed(Vec::new());
    }
    if let Some(ref mut g) = gate {
        if let TccGateDecision::Paused { folder, reason } = g.gate_path(artifacts_dir) {
            return GatedArtifactScan::paused(Vec::new(), folder, reason);
        }
    }
    let scan_dir = match fs::canonicalize(artifacts_dir) {
        Ok(canon) => {
            if let Some(ref mut g) = gate {
                if canon != artifacts_dir {
                    if let TccGateDecision::Paused { folder, reason } = g.gate_path(&canon) {
                        return GatedArtifactScan::paused(Vec::new(), folder, reason);
                    }
                }
            }
            canon
        }
        Err(err) => {
            if let Some(ref mut g) = gate {
                if let Some(folder) = observe_io_err_with_symlink(g, artifacts_dir, None, &err) {
                    return GatedArtifactScan::paused(
                        Vec::new(),
                        folder,
                        TccGateBlockReason::EpermLatched,
                    );
                }
            }
            return GatedArtifactScan::allowed(Vec::new());
        }
    };
    let mut seen_paths = HashSet::new();
    let mut items = Vec::new();
    if let Err(err) =
        collect_artifacts_from_dir_checked(artifacts_dir, &mut seen_paths, &mut items)
    {
        if let Some(ref mut g) = gate {
            if let Some(folder) =
                observe_io_err_with_symlink(g, &scan_dir, Some(artifacts_dir), &err)
            {
                return GatedArtifactScan::paused(
                    Vec::new(),
                    folder,
                    TccGateBlockReason::EpermLatched,
                );
            }
        }
    } else if let Some(ref mut g) = gate {
        g.observe_success(&scan_dir);
        g.observe_success(artifacts_dir);
    }
    GatedArtifactScan::allowed(finalize_artifact_entries(items, max_items))
}

fn scan_session_artifacts_impl(
    session_id: &str,
    session_cwd: &Path,
    owo_home_override: Option<&Path>,
    max_items: usize,
    mut gate: Option<&mut TccScopeGate>,
) -> GatedArtifactScan {
    if max_items == 0 {
        return GatedArtifactScan::allowed(Vec::new());
    }
    let Some(safe_sid) = sanitize_session_dir_component(session_id) else {
        return GatedArtifactScan::allowed(Vec::new());
    };

    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut items: Vec<(SystemTime, String, &'static str, PathBuf)> = Vec::new();

    if let Some(owo_artifacts) = owo_home_override.map(|root| root.join("artifacts")) {
        for dir in [owo_artifacts.join(safe_sid), owo_artifacts] {
            if let Some(ref mut g) = gate {
                if !g.gate_path(&dir).is_allowed() {
                    continue;
                }
            }
            let Ok(canon_dir) = fs::canonicalize(&dir) else {
                continue;
            };
            if let Some(ref mut g) = gate {
                if canon_dir != dir && !g.gate_path(&canon_dir).is_allowed() {
                    continue;
                }
            }
            if !visited_dirs.insert(canon_dir.clone()) {
                continue;
            }
            if let Err(err) = collect_artifacts_from_dir_checked(&dir, &mut seen_paths, &mut items)
            {
                if let Some(ref mut g) = gate {
                    let _ = observe_io_err_with_symlink(g, &canon_dir, Some(&dir), &err);
                }
            }
        }
    }

    // Fail closed BEFORE `fs::canonicalize(session_cwd)` or ancestor `.git` stat.
    if let Some(ref mut g) = gate {
        if let TccGateDecision::Paused { folder, reason } = g.gate_path(session_cwd) {
            return GatedArtifactScan::paused(
                finalize_artifact_entries(items, max_items),
                folder,
                reason,
            );
        }
    }

    let cwd = match fs::canonicalize(session_cwd) {
        Ok(canon) => {
            // Re-gate canonicalized path in case an unprotected symlink pointed INTO Documents.
            if let Some(ref mut g) = gate {
                if canon != session_cwd {
                    if let TccGateDecision::Paused { folder, reason } = g.gate_path(&canon) {
                        return GatedArtifactScan::paused(
                            finalize_artifact_entries(items, max_items),
                            folder,
                            reason,
                        );
                    }
                }
            }
            canon
        }
        Err(err) => {
            if let Some(ref mut g) = gate {
                if let Some(folder) = observe_io_err_with_symlink(g, session_cwd, None, &err) {
                    return GatedArtifactScan::paused(
                        finalize_artifact_entries(items, max_items),
                        folder,
                        TccGateBlockReason::EpermLatched,
                    );
                }
            }
            session_cwd.to_owned()
        }
    };

    let mut workspace_root = cwd.as_path();
    for ancestor in cwd.ancestors() {
        if let Some(ref g) = gate {
            if !g.check_path(ancestor).is_allowed() {
                break;
            }
        }
        match fs::symlink_metadata(ancestor.join(".git")) {
            Ok(_) => {
                workspace_root = ancestor;
                break;
            }
            Err(err) if is_permission_denied_io_error(&err) => {
                if let Some(ref mut g) = gate {
                    if let Some(folder) =
                        observe_io_err_with_symlink(g, ancestor, Some(session_cwd), &err)
                    {
                        return GatedArtifactScan::paused(
                            finalize_artifact_entries(items, max_items),
                            folder,
                            TccGateBlockReason::EpermLatched,
                        );
                    }
                }
                break;
            }
            Err(_) => {}
        }
    }

    let ws_candidates = [
        session_cwd.join(".owo").join("artifacts").join(safe_sid),
        workspace_root.join(".owo").join("artifacts").join(safe_sid),
        session_cwd.join(".owo").join("artifacts"),
        workspace_root.join(".owo").join("artifacts"),
        workspace_root.join("artifacts"),
    ];

    let mut paused: Option<(TccProtectedFolder, TccGateBlockReason)> = None;
    for dir in ws_candidates {
        if let Some(ref mut g) = gate {
            if let TccGateDecision::Paused { folder, reason } = g.gate_path(&dir) {
                paused = Some((folder, reason));
                break;
            }
        }
        let canon_dir = match fs::canonicalize(&dir) {
            Ok(c) => c,
            Err(err) => {
                if let Some(ref mut g) = gate {
                    if let Some(folder) =
                        observe_io_err_with_symlink(g, &dir, Some(session_cwd), &err)
                    {
                        paused = Some((folder, TccGateBlockReason::EpermLatched));
                        break;
                    }
                }
                continue;
            }
        };
        if let Some(ref mut g) = gate {
            if canon_dir != dir {
                if let TccGateDecision::Paused { folder, reason } = g.gate_path(&canon_dir) {
                    paused = Some((folder, reason));
                    break;
                }
            }
        }
        if !visited_dirs.insert(canon_dir.clone()) {
            continue;
        }
        if let Err(err) = collect_artifacts_from_dir_checked(&dir, &mut seen_paths, &mut items) {
            if let Some(ref mut g) = gate {
                if let Some(folder) =
                    observe_io_err_with_symlink(g, &canon_dir, Some(&dir), &err)
                {
                    paused = Some((folder, TccGateBlockReason::EpermLatched));
                    break;
                }
            }
        }
    }

    if let Some((folder, reason)) = paused {
        return GatedArtifactScan::paused(
            finalize_artifact_entries(items, max_items),
            folder,
            reason,
        );
    }

    if let Some(ref mut g) = gate {
        g.observe_success(&cwd);
        g.observe_success(session_cwd);
    }
    GatedArtifactScan::allowed(finalize_artifact_entries(items, max_items))
}

/// Scans an OwO artifacts directory behind [`TccScopeGate`], performing zero filesystem syscalls
/// against protected folders when DR is unstable, unapproved, or `EPERM`-latched.
#[must_use]
pub fn scan_artifacts_dir_gated(
    artifacts_dir: &Path,
    max_items: usize,
    gate: &mut TccScopeGate,
) -> GatedArtifactScan {
    scan_artifacts_dir_impl(artifacts_dir, max_items, Some(gate))
}

/// Scans session and workspace artifact directories behind [`TccScopeGate`].
#[must_use]
pub fn scan_session_artifacts_gated(
    session_id: &str,
    session_cwd: &Path,
    owo_home_override: Option<&Path>,
    max_items: usize,
    gate: &mut TccScopeGate,
) -> GatedArtifactScan {
    scan_session_artifacts_impl(session_id, session_cwd, owo_home_override, max_items, Some(gate))
}

/// Scans an OwO artifacts directory (`$OWO_HOME/artifacts/`) for real artifact files
/// (`.html`, `.md`, `.txt`, `.png`, `.json`, `.pdf`), skipping dotfiles, directories, symlinks,
/// and non-artifact files, sorted newest-first with real relative ages.
#[must_use]
pub fn scan_artifacts_dir(artifacts_dir: &Path, max_items: usize) -> Vec<ArtifactEntry> {
    scan_artifacts_dir_impl(artifacts_dir, max_items, None).files
}

/// Scans the artifact directories visible to `session_id` and its `session_cwd`.
/// Fails closed on invalid/traversal session identifiers.
#[must_use]
pub fn scan_session_artifacts(
    session_id: &str,
    session_cwd: &Path,
    owo_home_override: Option<&Path>,
    max_items: usize,
) -> Vec<ArtifactEntry> {
    scan_session_artifacts_impl(session_id, session_cwd, owo_home_override, max_items, None).files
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

pub(crate) fn session_history_gated(
    home: &Path,
    id: &str,
    gate: &mut TccScopeGate,
) -> GatedArtifactScan {
    sanitize_session_dir_component(id).map_or_else(
        || GatedArtifactScan::allowed(Vec::new()),
        |s| scan_artifacts_dir_gated(&home.join("artifacts").join(s), 25, gate),
    )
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
    fn scan_session_artifacts_gated_blocks_unhealthy_dr_symlinks_and_latches_eperm_until_unlock()
    -> Result<(), Box<dyn std::error::Error>> {
        use owo_ctl::TccScopePermission;
        use std::os::unix::fs::PermissionsExt;

        struct TempDirGuard {
            root: PathBuf,
            restore_mode: Option<PathBuf>,
        }
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                if let Some(ref p) = self.restore_mode {
                    let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
                }
                let _ = fs::remove_dir_all(&self.root);
            }
        }

        let root = std::env::temp_dir().join(format!(
            "owo-ptyd-tcc-gate-470-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let fake_home = root.join("home");
        let owo_home = fake_home.join(".owo");
        let docs_ws = fake_home.join("Documents").join("workspace").join("repo");
        let ws_arts = docs_ws.join("artifacts");
        let sym_into_docs = root.join("link-to-docs");
        let mut guard = TempDirGuard {
            root: root.clone(),
            restore_mode: Some(ws_arts.clone()),
        };
        fs::create_dir_all(owo_home.join("artifacts"))?;
        fs::create_dir_all(docs_ws.join(".git"))?;
        fs::create_dir_all(&ws_arts)?;
        std::os::unix::fs::symlink(&docs_ws, &sym_into_docs)?;
        fs::write(owo_home.join("artifacts/global-note.md"), "# Global")?;
        fs::write(ws_arts.join("docs-report.md"), "# Protected")?;

        let mut gate = TccScopeGate::with_home(Some(fake_home));

        // 0o000 while paused under DrUnaudited must stay DrUnaudited (proving 0 syscalls).
        fs::set_permissions(&ws_arts, fs::Permissions::from_mode(0o000))?;
        let r1 = scan_session_artifacts_gated("sess-1", &docs_ws, Some(&owo_home), 25, &mut gate);
        assert!(r1.tcc_paused);
        assert_eq!(r1.paused_folder, Some(TccProtectedFolder::Documents));
        assert_eq!(r1.paused_reason, Some(TccGateBlockReason::DrUnaudited));
        assert_eq!(
            r1.files.iter().map(|f| f.title.as_str()).collect::<Vec<_>>(),
            vec!["global-note.md"]
        );

        // Symlink outside Documents pointing INTO Documents must also fail closed.
        let r_sym =
            scan_session_artifacts_gated("sess-1", &sym_into_docs, Some(&owo_home), 25, &mut gate);
        assert!(r_sym.tcc_paused);
        assert_eq!(r_sym.paused_folder, Some(TccProtectedFolder::Documents));
        assert!(!r_sym.files.iter().any(|f| f.title == "docs-report.md"));

        // Direct scan_artifacts_dir_gated also pauses on DrUnaudited / DrUnstable / NotDetermined / Denied.
        let dir_unaudited = scan_artifacts_dir_gated(&ws_arts, 25, &mut gate);
        assert!(dir_unaudited.tcc_paused);
        assert_eq!(
            dir_unaudited.paused_reason,
            Some(TccGateBlockReason::DrUnaudited)
        );

        gate.set_dr_stable(false);
        let dir_dr = scan_artifacts_dir_gated(&ws_arts, 25, &mut gate);
        assert!(dir_dr.tcc_paused);
        assert_eq!(dir_dr.paused_reason, Some(TccGateBlockReason::DrUnstable));

        gate.set_dr_stable(true);
        for (perm, expected_reason) in [
            (
                TccScopePermission::NotDetermined,
                TccGateBlockReason::PermissionNotDetermined,
            ),
            (
                TccScopePermission::Denied,
                TccGateBlockReason::PermissionDenied,
            ),
        ] {
            gate.set_scope_permission(TccProtectedFolder::Documents, perm);
            let r_perm =
                scan_session_artifacts_gated("sess-1", &docs_ws, Some(&owo_home), 25, &mut gate);
            assert!(r_perm.tcc_paused);
            assert_eq!(r_perm.paused_reason, Some(expected_reason));
            assert!(!r_perm.files.iter().any(|f| f.title == "docs-report.md"));
        }

        // Explicit unlock against unreadable 0o000 dir must latch EpermLatched (non-root strict).
        assert!(gate.unlock_scope(TccProtectedFolder::Documents));
        let r3 = scan_session_artifacts_gated("sess-1", &docs_ws, Some(&owo_home), 25, &mut gate);
        fs::set_permissions(&ws_arts, fs::Permissions::from_mode(0o700))?;
        guard.restore_mode = None;
        // SAFETY: `geteuid()` is a standard POSIX query with no pointer arguments.
        let is_root = unsafe { libc::geteuid() } == 0;
        if is_root && !r3.tcc_paused {
            gate.latch_eperm(TccProtectedFolder::Documents);
        } else {
            assert!(r3.tcc_paused, "expected EPERM latch on unreadable protected dir");
            assert_eq!(r3.paused_reason, Some(TccGateBlockReason::EpermLatched));
        }

        let r4 = scan_session_artifacts_gated("sess-1", &docs_ws, Some(&owo_home), 25, &mut gate);
        assert!(r4.tcc_paused);
        assert_eq!(r4.paused_reason, Some(TccGateBlockReason::EpermLatched));
        assert!(!r4.files.iter().any(|f| f.title == "docs-report.md"));

        assert!(gate.unlock_scope(TccProtectedFolder::Documents));
        let r5 = scan_session_artifacts_gated("sess-1", &docs_ws, Some(&owo_home), 25, &mut gate);
        assert!(!r5.tcc_paused);
        assert!(r5.files.iter().any(|f| f.title == "docs-report.md"));
        assert!(r5.files.iter().any(|f| f.title == "global-note.md"));

        let dir_ok = scan_artifacts_dir_gated(&ws_arts, 25, &mut gate);
        assert!(!dir_ok.tcc_paused);
        assert!(dir_ok.files.iter().any(|f| f.title == "docs-report.md"));

        Ok(())
    }
}
