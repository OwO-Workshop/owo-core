//! Session discovery and validated preview/launch effects owned by the PTY service.
use crate::multibox::CommandRunner;
use crate::service::PtydError;
use owo_ctl::artifacts::{
    artifact_kind_from_path, format_relative_age, is_external_open_artifact, ArtifactEntry,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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

fn collect_artifacts_from_dir(
    dir: &Path,
    seen_paths: &mut HashSet<PathBuf>,
    items: &mut Vec<(SystemTime, String, &'static str, PathBuf)>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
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
}
