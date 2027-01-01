//! Offline storage health diagnostics and safe self-healing for `owo-calcd --doctor [--fix]`.
//!
//! Safety guarantees:
//! - Read-only `--doctor` (`fix == false`) NEVER mutates permissions, creates `-shm` sidecars on
//!   a cleanly closed WAL DB, or alters SQLite rows.
//! - Symlinks at `<data_dir>` (with or without trailing `/`), `calc.db`, `calc.db-wal`,
//!   `calc.db-shm`, `workbooks/`, `workbooks/<wb_id>/`, or `.mmd` mirrors are NEVER followed or
//!   silently unlinked (`O_NOFOLLOW` / `symlink_metadata`).
//! - Foreign UID, special mode bits (`0o7000`), and group/world-writable modes (`0o022`) fail
//!   closed without auto-chmod (possible tampering requires operator inspection).
//! - Under `--fix`, `.tmp` deletion and DB repairs acquire `<db>.lock` first so live `owo-calcd`
//!   writes are never raced. Externally modified `disk_diverged` `.mmd` mirrors and orphaned
//!   `.mmd` files are NEVER overwritten or deleted.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use owo_ctl::UmaskGuard;
use owo_ctl::sqlite_fs::{
    append_suffix, check_not_symlink, ensure_dir_0700, fsync_dir, harden_regular_file_0600,
    open_regular_nofollow, read_sqlite_header_user_version,
};
use owo_sqlite::{DEFAULT_BUSY_TIMEOUT_MS, DbLock, SqliteError};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::core::limits::{MAX_TAB_REVISIONS, MAX_TAB_REVISIONS_BYTES};
use crate::store::StoreError;
use crate::store::backing::{ManagedSlug, WorkbookId, managed_mirror_path};
use crate::store::hardened::{HardenedWorkbookStore, inspect_managed_mirror};

/// Individual check severity in a [`DoctorReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorStatus {
    Pass,
    Warn,
    Fail,
}

/// Single diagnostic check item emitted by `owo-calcd --doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub id: String,
    pub status: DoctorStatus,
    pub detail: String,
}

/// Full structured report produced by [`run_doctor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub fix_mode: bool,
    pub data_dir: String,
    pub checks: Vec<DoctorCheck>,
    pub symlink_violations: usize,
    pub orphan_tmp_files: usize,
    pub missing_mirrors: usize,
    pub stale_clean_mirrors: usize,
    pub diverged_mirrors: usize,
    pub orphaned_mirrors: usize,
    pub revision_rows: usize,
    pub revision_bytes: usize,
    pub max_tab_revisions_observed: usize,
    pub max_tab_revisions_limit: usize,
    pub max_tab_revisions_bytes_limit: usize,
    pub repaired_actions: Vec<String>,
}

#[derive(Default)]
struct FsScan {
    dirs: Vec<PathBuf>,
    regular_files: Vec<PathBuf>,
    mmd_files: Vec<PathBuf>,
    tmp_files: Vec<PathBuf>,
    symlinks: Vec<PathBuf>,
    scan_errors: Vec<String>,
}

fn scan_calc_tree(root: &Path) -> FsScan {
    let mut scan = FsScan::default();
    let clean = owo_ctl::strip_trailing_slashes(root);
    let Ok(meta) = fs::symlink_metadata(&clean) else {
        return scan;
    };
    if meta.file_type().is_symlink() {
        scan.symlinks.push(clean);
        return scan;
    }
    if !meta.is_dir() {
        scan.scan_errors
            .push(format!("'{}' is not a directory", clean.display()));
        return scan;
    }
    scan.dirs.push(clean.clone());
    scan_dir_recursive(&clean, &mut scan, 0);
    scan.dirs.sort();
    scan.regular_files.sort();
    scan.mmd_files.sort();
    scan.tmp_files.sort();
    scan.symlinks.sort();
    scan
}

fn scan_dir_recursive(dir: &Path, scan: &mut FsScan, depth: usize) {
    if depth > 8 {
        scan.scan_errors.push(format!(
            "exceeded maximum scan depth under '{}'",
            dir.display()
        ));
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => {
            scan.scan_errors
                .push(format!("read_dir '{}': {err}", dir.display()));
            return;
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => paths.push(e.path()),
            Err(err) => scan.scan_errors.push(format!("dir entry error: {err}")),
        }
    }
    paths.sort();

    for path in paths {
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                scan.scan_errors
                    .push(format!("lstat '{}': {err}", path.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            scan.symlinks.push(path);
            continue;
        }
        if meta.is_dir() {
            scan.dirs.push(path.clone());
            scan_dir_recursive(&path, scan, depth + 1);
        } else if meta.is_file() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if name.ends_with(".tmp") {
                scan.tmp_files.push(path.clone());
            } else if name.ends_with(".mmd") {
                scan.mmd_files.push(path.clone());
            }
            scan.regular_files.push(path);
        }
    }
}

fn inspect_mode_and_owner(
    path: &Path,
    expected_mode: u32,
    expected_uid: u32,
) -> Result<Option<String>, String> {
    let clean = owo_ctl::strip_trailing_slashes(path);
    let meta =
        fs::symlink_metadata(&clean).map_err(|err| format!("lstat '{}': {err}", clean.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("symlink refused at '{}'", clean.display()));
    }
    let uid = meta.uid();
    let mode = meta.permissions().mode() & 0o7777;
    if uid != expected_uid {
        return Err(format!(
            "'{}' owned by uid {uid}, expected {expected_uid}",
            clean.display()
        ));
    }
    if (mode & 0o7000) != 0 {
        return Err(format!(
            "'{}' has disallowed special mode bits ({mode:04o}); inspect manually",
            clean.display()
        ));
    }
    if (mode & 0o022) != 0 {
        return Err(format!(
            "'{}' is group/world-writable ({mode:04o}, possible tampering); inspect manually",
            clean.display()
        ));
    }
    if mode != expected_mode {
        return Ok(Some(format!(
            "'{}' has mode {mode:04o}, expected {expected_mode:04o}",
            clean.display()
        )));
    }
    Ok(None)
}

struct ManagedTabRow {
    wb_id: String,
    tab_id: String,
    slug: String,
    source_text: String,
    last_written_sha256: String,
    sync_state: String,
}

fn query_all_managed_tabs_ro(conn: &Connection) -> Result<Vec<ManagedTabRow>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT wb_id, tab_id, slug, source_text, last_written_sha256, sync_state
             FROM tabs
             WHERE backing_kind = 'managed' AND tombstoned_at_ms IS NULL
             ORDER BY wb_id ASC, sort_order ASC, tab_id ASC",
        )
        .map_err(|err| format!("prepare managed tabs query: {err}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(ManagedTabRow {
                wb_id: row.get(0)?,
                tab_id: row.get(1)?,
                slug: row.get(2)?,
                source_text: row.get(3)?,
                last_written_sha256: row.get(4)?,
                sync_state: row.get(5)?,
            })
        })
        .map_err(|err| format!("query managed tabs: {err}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| format!("read managed tab row: {err}"))?);
    }
    Ok(out)
}

struct RevisionBudgetStats {
    rows: usize,
    bytes: usize,
    max_per_tab: usize,
    linked_repo_rows: usize,
}

fn query_revision_budget_ro(conn: &Connection) -> Result<RevisionBudgetStats, String> {
    let rows_i64: i64 = conn
        .query_row("SELECT COUNT(*) FROM tab_revisions", [], |r| r.get(0))
        .map_err(|err| format!("query tab_revisions count: {err}"))?;
    let bytes_i64: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(byte_len), 0) FROM tab_revisions",
            [],
            |r| r.get(0),
        )
        .map_err(|err| format!("query tab_revisions bytes: {err}"))?;
    let max_per_tab_i64: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(cnt), 0) FROM (
                SELECT COUNT(*) AS cnt FROM tab_revisions GROUP BY wb_id, tab_id
             )",
            [],
            |r| r.get(0),
        )
        .map_err(|err| format!("query tab_revisions max per tab: {err}"))?;
    let linked_rows_i64: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tab_revisions r
             JOIN tabs t ON t.wb_id = r.wb_id AND t.tab_id = r.tab_id
             WHERE t.backing_kind = 'linked_repo'",
            [],
            |r| r.get(0),
        )
        .map_err(|err| format!("query linked_repo revision count: {err}"))?;
    Ok(RevisionBudgetStats {
        rows: usize::try_from(rows_i64).unwrap_or(0),
        bytes: usize::try_from(bytes_i64).unwrap_or(0),
        max_per_tab: usize::try_from(max_per_tab_i64).unwrap_or(0),
        linked_repo_rows: usize::try_from(linked_rows_i64).unwrap_or(0),
    })
}

fn verify_optional_sidecar_regular_nofollow(path: &Path) -> Result<bool, String> {
    match check_not_symlink(path) {
        Ok(None) => Ok(false),
        Ok(Some(meta)) => {
            if !meta.is_file() {
                return Err(format!("SQLite sidecar '{}' is not a regular file", path.display()));
            }
            let _ = open_regular_nofollow(path).map_err(|err| err.to_string())?;
            Ok(true)
        }
        Err(err) => Err(err.to_string()),
    }
}

fn encode_sqlite_file_uri(path: &Path) -> Result<String, String> {
    let raw = path
        .to_str()
        .ok_or_else(|| format!("database path '{}' is not valid UTF-8", path.display()))?;
    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            other => encoded.push(other),
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    Ok(encoded)
}

fn open_calc_db_readonly_no_mutate(db_path: &Path) -> Result<Connection, String> {
    // Check parent dir, db file, and WAL/SHM sidecars via `O_NOFOLLOW` before touching SQLite.
    if let Some(parent) = db_path.parent() {
        check_not_symlink(parent).map_err(|err| err.to_string())?;
    }
    let _ver = read_sqlite_header_user_version(db_path).map_err(|err| err.to_string())?;
    let has_wal = verify_optional_sidecar_regular_nofollow(&append_suffix(db_path, "-wal"))?;
    let has_shm = verify_optional_sidecar_regular_nofollow(&append_suffix(db_path, "-shm"))?;

    let conn = if !has_wal && !has_shm {
        // Cleanly closed DB with zero WAL sidecars: `immutable=1` guarantees SQLite creates zero
        // `-shm` files on disk during read-only `--doctor`.
        let uri = encode_sqlite_file_uri(db_path)?;
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|err| format!("open read-only immutable '{}': {err}", db_path.display()))?
    } else {
        // Active WAL present: restrict umask so SQLite can never create a 0644 `-shm` sidecar.
        let _umask = UmaskGuard::restrict_077().map_err(|err| err.to_string())?;
        Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|err| format!("open read-only '{}': {err}", db_path.display()))?
    };

    conn.busy_timeout(Duration::from_millis(u64::from(DEFAULT_BUSY_TIMEOUT_MS)))
        .map_err(|err| format!("set busy_timeout: {err}"))?;
    conn.pragma_update(None, "query_only", "ON")
        .map_err(|err| format!("set query_only=ON: {err}"))?;
    Ok(conn)
}

fn run_pragma_integrity_check(conn: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("PRAGMA integrity_check;")
        .map_err(|err| format!("prepare PRAGMA integrity_check: {err}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|err| format!("query PRAGMA integrity_check: {err}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| format!("read PRAGMA integrity_check row: {err}"))?);
    }
    Ok(out)
}

fn skipped_root_report(
    clean_data_dir: &Path,
    fix: bool,
    symlink_violations: usize,
    symlink_detail: String,
    dir_detail: String,
) -> DoctorReport {
    let checks = vec![
        DoctorCheck {
            id: "symlink_mirrors".to_owned(),
            status: if symlink_violations > 0 {
                DoctorStatus::Fail
            } else {
                DoctorStatus::Pass
            },
            detail: symlink_detail,
        },
        DoctorCheck {
            id: "data_dir_perms".to_owned(),
            status: DoctorStatus::Fail,
            detail: dir_detail,
        },
        DoctorCheck {
            id: "orphan_tmp_files".to_owned(),
            status: DoctorStatus::Warn,
            detail: "skipped (calc data_dir failed root safety validation)".to_owned(),
        },
        DoctorCheck {
            id: "file_perms".to_owned(),
            status: DoctorStatus::Warn,
            detail: "skipped (calc data_dir failed root safety validation)".to_owned(),
        },
        DoctorCheck {
            id: "db_integrity".to_owned(),
            status: DoctorStatus::Warn,
            detail: "skipped (calc data_dir failed root safety validation)".to_owned(),
        },
        DoctorCheck {
            id: "mirrors".to_owned(),
            status: DoctorStatus::Warn,
            detail: "skipped (calc data_dir failed root safety validation)".to_owned(),
        },
        DoctorCheck {
            id: "tab_revisions_budget".to_owned(),
            status: DoctorStatus::Warn,
            detail: "skipped (calc data_dir failed root safety validation)".to_owned(),
        },
    ];
    DoctorReport {
        ok: false,
        fix_mode: fix,
        data_dir: clean_data_dir.display().to_string(),
        checks,
        symlink_violations,
        orphan_tmp_files: 0,
        missing_mirrors: 0,
        stale_clean_mirrors: 0,
        diverged_mirrors: 0,
        orphaned_mirrors: 0,
        revision_rows: 0,
        revision_bytes: 0,
        max_tab_revisions_observed: 0,
        max_tab_revisions_limit: MAX_TAB_REVISIONS,
        max_tab_revisions_bytes_limit: MAX_TAB_REVISIONS_BYTES,
        repaired_actions: Vec::new(),
    }
}

/// Runs `owo-calcd --doctor` (or `--doctor --fix`) strictly scoped to `data_dir`.
pub fn run_doctor(data_dir: &Path, fix: bool) -> Result<DoctorReport, StoreError> {
    let clean_data_dir = owo_ctl::strip_trailing_slashes(data_dir);
    let expected_uid = owo_ctl::transport::current_euid();
    let workbooks_dir = clean_data_dir.join("workbooks");
    let db_path = clean_data_dir.join("calc.db");

    // 0. Inspect `data_dir` itself with `symlink_metadata` (trailing slashes already stripped).
    // If `data_dir` is a symlink or non-directory, fail closed immediately without touching any
    // child path under `data_dir`.
    let root_meta = match fs::symlink_metadata(&clean_data_dir) {
        Ok(m) => Some(m),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(StoreError::Backend(format!(
                "lstat '{}': {err}",
                clean_data_dir.display()
            )));
        }
    };
    if let Some(ref meta) = root_meta {
        if meta.file_type().is_symlink() {
            let msg = format!(
                "refused symlink at calc data_dir '{}' (never followed or auto-deleted)",
                clean_data_dir.display()
            );
            return Ok(skipped_root_report(
                &clean_data_dir,
                fix,
                1,
                msg.clone(),
                msg,
            ));
        }
        if !meta.is_dir() {
            return Ok(skipped_root_report(
                &clean_data_dir,
                fix,
                0,
                "zero symlinks found at calc data_dir".to_owned(),
                format!("'{}' is not a directory", clean_data_dir.display()),
            ));
        }
    }

    let mut checks = Vec::with_capacity(8);
    let mut repaired_actions = Vec::new();

    if root_meta.is_none() && fix {
        ensure_dir_0700(&clean_data_dir).map_err(crate::store::map_ctl_store_err)?;
        ensure_dir_0700(&workbooks_dir).map_err(crate::store::map_ctl_store_err)?;
        repaired_actions.push(format!(
            "created 0700 directories under '{}'",
            clean_data_dir.display()
        ));
    }

    // 1. Scan directory tree (never following symlinks).
    let scan = scan_calc_tree(&clean_data_dir);

    // Check 1: Symlink mirrors & tree entries (`O_NOFOLLOW`).
    let symlink_violations = scan.symlinks.len();
    if symlink_violations > 0 {
        let listed = scan
            .symlinks
            .iter()
            .take(5)
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        checks.push(DoctorCheck {
            id: "symlink_mirrors".to_owned(),
            status: DoctorStatus::Fail,
            detail: format!(
                "refused {symlink_violations} symlink(s) under calc storage (never followed or auto-deleted): {listed}"
            ),
        });
    } else if !scan.scan_errors.is_empty() {
        checks.push(DoctorCheck {
            id: "symlink_mirrors".to_owned(),
            status: DoctorStatus::Fail,
            detail: scan.scan_errors.join("; "),
        });
    } else {
        checks.push(DoctorCheck {
            id: "symlink_mirrors".to_owned(),
            status: DoctorStatus::Pass,
            detail: "zero symlinks found under calc storage".to_owned(),
        });
    }

    // Check 2: Directory permissions (`0700`).
    let mut dir_failures = Vec::new();
    if fs::symlink_metadata(&clean_data_dir).is_err() {
        checks.push(DoctorCheck {
            id: "data_dir_perms".to_owned(),
            status: DoctorStatus::Warn,
            detail: format!(
                "'{}' does not exist yet (run --doctor --fix or open a workbook)",
                clean_data_dir.display()
            ),
        });
    } else {
        for dir in &scan.dirs {
            match inspect_mode_and_owner(dir, 0o700, expected_uid) {
                Ok(None) => {}
                Ok(Some(msg)) => {
                    if fix {
                        match ensure_dir_0700(dir) {
                            Ok(()) => repaired_actions
                                .push(format!("tightened directory '{}' to 0700", dir.display())),
                            Err(err) => dir_failures.push(err.to_string()),
                        }
                    } else {
                        dir_failures.push(msg);
                    }
                }
                Err(fatal) => dir_failures.push(fatal),
            }
        }
        if dir_failures.is_empty() {
            checks.push(DoctorCheck {
                id: "data_dir_perms".to_owned(),
                status: DoctorStatus::Pass,
                detail: format!("{} directory(s) verified at mode 0700", scan.dirs.len()),
            });
        } else {
            checks.push(DoctorCheck {
                id: "data_dir_perms".to_owned(),
                status: DoctorStatus::Fail,
                detail: dir_failures.join("; "),
            });
        }
    }

    // Check 3: File permissions (`0600`) on all non-`.tmp` regular files under `calc/`.
    let mut file_failures = Vec::new();
    let files_to_check: Vec<&PathBuf> = scan
        .regular_files
        .iter()
        .filter(|p| {
            !p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".tmp"))
        })
        .collect();
    for file_path in &files_to_check {
        match inspect_mode_and_owner(file_path, 0o600, expected_uid) {
            Ok(None) => {}
            Ok(Some(msg)) => {
                if fix {
                    match harden_regular_file_0600(file_path) {
                        Ok(()) => repaired_actions
                            .push(format!("tightened file '{}' to 0600", file_path.display())),
                        Err(err) => file_failures.push(err.to_string()),
                    }
                } else {
                    file_failures.push(msg);
                }
            }
            Err(fatal) => file_failures.push(fatal),
        }
    }
    if file_failures.is_empty() {
        checks.push(DoctorCheck {
            id: "file_perms".to_owned(),
            status: DoctorStatus::Pass,
            detail: format!("{} file(s) verified at mode 0600", files_to_check.len()),
        });
    } else {
        checks.push(DoctorCheck {
            id: "file_perms".to_owned(),
            status: DoctorStatus::Fail,
            detail: file_failures.join("; "),
        });
    }

    // Acquire exclusive `<db>.lock` under `--fix` BEFORE removing `.tmp` files so we NEVER unlink
    // an in-flight staging file owned by a running `owo-calcd` process.
    let mut writer_locked = false;
    let mut fix_lock: Option<DbLock> = None;
    let db_exists_now = matches!(
        fs::symlink_metadata(&db_path),
        Ok(ref m) if !m.file_type().is_symlink() && m.is_file()
    );
    if fix && db_exists_now && dir_failures.is_empty() && file_failures.is_empty() {
        match DbLock::acquire(&db_path) {
            Ok(lock) => {
                fix_lock = Some(lock);
            }
            Err(SqliteError::WriterLocked { .. }) => {
                writer_locked = true;
            }
            Err(err) => {
                checks.push(DoctorCheck {
                    id: "writer_lock".to_owned(),
                    status: DoctorStatus::Fail,
                    detail: format!("failed to acquire calc.db writer lock for --fix: {err}"),
                });
            }
        }
    }

    // Check 4: Orphan `.tmp` files (removed safely under `--fix` only when unlocked, dirs are
    // clean, and `.tmp` is owned by current UID; symlinks are never touched).
    let mut remaining_tmp = 0usize;
    let mut tmp_errors = Vec::new();
    let can_remove_tmp = fix && !writer_locked && dir_failures.is_empty();
    for tmp in &scan.tmp_files {
        if can_remove_tmp {
            match check_not_symlink(tmp) {
                Ok(Some(meta)) if meta.is_file() => {
                    if meta.uid() != expected_uid {
                        remaining_tmp = remaining_tmp.saturating_add(1);
                        tmp_errors.push(format!(
                            "refusing to remove '{}' owned by uid {}",
                            tmp.display(),
                            meta.uid()
                        ));
                        continue;
                    }
                    match fs::remove_file(tmp) {
                        Ok(()) => {
                            if let Some(parent) = tmp.parent() {
                                if let Err(err) = fsync_dir(parent) {
                                    tmp_errors.push(format!(
                                        "fsync_dir '{}': {err}",
                                        parent.display()
                                    ));
                                }
                            }
                            repaired_actions
                                .push(format!("removed orphan .tmp file '{}'", tmp.display()));
                        }
                        Err(err) => {
                            remaining_tmp = remaining_tmp.saturating_add(1);
                            tmp_errors.push(format!("remove '{}': {err}", tmp.display()));
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    remaining_tmp = remaining_tmp.saturating_add(1);
                    tmp_errors.push(err.to_string());
                }
            }
        } else {
            remaining_tmp = remaining_tmp.saturating_add(1);
        }
    }
    if remaining_tmp > 0 || !tmp_errors.is_empty() {
        let mut notes = Vec::new();
        if writer_locked && fix {
            notes.push("skipped under --fix because live owo-calcd holds calc.db.lock".to_owned());
        }
        if !dir_failures.is_empty() && fix {
            notes.push("skipped under --fix due to directory permission/tamper failure".to_owned());
        }
        if !tmp_errors.is_empty() {
            notes.push(tmp_errors.join("; "));
        }
        let extra = if notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", notes.join("; "))
        };
        checks.push(DoctorCheck {
            id: "orphan_tmp_files".to_owned(),
            status: DoctorStatus::Fail,
            detail: format!(
                "{remaining_tmp} orphan .tmp file(s) present under calc storage{extra}"
            ),
        });
    } else {
        checks.push(DoctorCheck {
            id: "orphan_tmp_files".to_owned(),
            status: DoctorStatus::Pass,
            detail: if scan.tmp_files.is_empty() {
                "zero orphan .tmp files".to_owned()
            } else {
                format!("removed {} orphan .tmp file(s)", scan.tmp_files.len())
            },
        });
    }

    // Release probe lock before read-only integrity check and optional `HardenedWorkbookStore::open`.
    drop(fix_lock);

    // Check 5: `calc.db` `PRAGMA integrity_check` (refuses symlinks on DB, `-wal`, and `-shm`).
    let db_exists = match fs::symlink_metadata(&db_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            checks.push(DoctorCheck {
                id: "db_integrity".to_owned(),
                status: DoctorStatus::Fail,
                detail: format!("refused symlink at '{}'", db_path.display()),
            });
            false
        }
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            checks.push(DoctorCheck {
                id: "db_integrity".to_owned(),
                status: DoctorStatus::Warn,
                detail: format!(
                    "'{}' does not exist yet (created on first workbook open)",
                    db_path.display()
                ),
            });
            false
        }
        Err(err) => {
            checks.push(DoctorCheck {
                id: "db_integrity".to_owned(),
                status: DoctorStatus::Fail,
                detail: format!("stat '{}': {err}", db_path.display()),
            });
            false
        }
    };

    let mut db_healthy = false;
    if db_exists {
        match open_calc_db_readonly_no_mutate(&db_path)
            .and_then(|conn| run_pragma_integrity_check(&conn))
        {
            Ok(rows) if rows.len() == 1 && rows[0] == "ok" => {
                db_healthy = true;
                checks.push(DoctorCheck {
                    id: "db_integrity".to_owned(),
                    status: DoctorStatus::Pass,
                    detail: "PRAGMA integrity_check returned ok".to_owned(),
                });
            }
            Ok(rows) => {
                checks.push(DoctorCheck {
                    id: "db_integrity".to_owned(),
                    status: DoctorStatus::Fail,
                    detail: format!("PRAGMA integrity_check failed: {}", rows.join("; ")),
                });
            }
            Err(err) => {
                checks.push(DoctorCheck {
                    id: "db_integrity".to_owned(),
                    status: DoctorStatus::Fail,
                    detail: err,
                });
            }
        }
    }

    // Check 6 & 7: Managed mirrors (missing / stale clean / diverged / orphaned) + `tab_revisions` budget.
    let mut missing_mirrors = 0usize;
    let mut stale_clean_mirrors = 0usize;
    let mut diverged_mirrors = 0usize;
    let mut orphaned_mirrors = 0usize;
    let mut revision_rows = 0usize;
    let mut revision_bytes = 0usize;
    let mut max_tab_revisions_observed = 0usize;
    let mut fix_repair_errors: Vec<String> = Vec::new();

    if db_healthy {
        // Under `--fix`, run safe mirror rehydration & revision pruning via exclusive
        // `HardenedWorkbookStore` BEFORE the final read-only audit pass.
        if fix && !writer_locked && dir_failures.is_empty() && file_failures.is_empty() {
            match HardenedWorkbookStore::open(&clean_data_dir) {
                Ok(mut store) => {
                    match store.reconcile_managed_mirrors_inner(false) {
                        Ok(rec) => {
                            if rec.rehydrated > 0 {
                                repaired_actions.push(format!(
                                    "rehydrated {} missing/clean managed .mmd mirror(s) at 0600",
                                    rec.rehydrated
                                ));
                            }
                        }
                        Err(err) => {
                            fix_repair_errors.push(format!("mirror reconciliation failed: {err}"));
                        }
                    }
                    match store.prune_all_revisions() {
                        Ok(pruned) => {
                            if pruned > 0 {
                                repaired_actions.push(format!(
                                    "pruned {pruned} over-budget row(s) from tab_revisions"
                                ));
                            }
                        }
                        Err(err) => {
                            fix_repair_errors.push(format!("tab_revisions prune failed: {err}"));
                        }
                    }
                }
                Err(err) => {
                    fix_repair_errors.push(format!("failed to open calc store for --fix: {err}"));
                }
            }
        }

        match open_calc_db_readonly_no_mutate(&db_path) {
            Ok(conn) => {
                // Reuse initial `scan` when read-only; re-scan only after `--fix` mutations.
                let post_scan = if fix {
                    Some(scan_calc_tree(&clean_data_dir))
                } else {
                    None
                };
                let active_scan = post_scan.as_ref().unwrap_or(&scan);
                let mut expected_mirrors: BTreeSet<PathBuf> = BTreeSet::new();
                let mut mirror_issues = Vec::new();

                match query_all_managed_tabs_ro(&conn) {
                    Ok(tabs) => {
                        for tab in &tabs {
                            let (Ok(wb_id), Ok(slug)) =
                                (WorkbookId::parse(&tab.wb_id), ManagedSlug::parse(&tab.slug))
                            else {
                                mirror_issues.push(format!(
                                    "invalid identifier in tabs row ({}/{})",
                                    tab.wb_id, tab.tab_id
                                ));
                                continue;
                            };
                            let mirror_path = managed_mirror_path(&workbooks_dir, &wb_id, &slug);
                            expected_mirrors.insert(mirror_path.clone());
                            let db_sha = owo_ctl::sha256_hex(tab.source_text.as_bytes());
                            match inspect_managed_mirror(&workbooks_dir, &wb_id, &slug) {
                                Err(StoreError::SymlinkRefused(p)) => {
                                    mirror_issues.push(format!(
                                        "{}/{}: symlink refused at '{}'",
                                        tab.wb_id,
                                        tab.tab_id,
                                        p.display()
                                    ));
                                }
                                Err(err) => {
                                    mirror_issues
                                        .push(format!("{}/{}: {err}", tab.wb_id, tab.tab_id));
                                }
                                Ok(None) => {
                                    missing_mirrors = missing_mirrors.saturating_add(1);
                                    mirror_issues.push(format!(
                                        "{}/{}: missing mirror '{}'",
                                        tab.wb_id,
                                        tab.tab_id,
                                        mirror_path.display()
                                    ));
                                }
                                Ok(Some(disk)) => {
                                    if disk.sha256 == tab.last_written_sha256 {
                                        if disk.sha256 != db_sha {
                                            stale_clean_mirrors =
                                                stale_clean_mirrors.saturating_add(1);
                                            mirror_issues.push(format!(
                                                "{}/{}: clean mirror stale relative to calc.db (safe to rehydrate)",
                                                tab.wb_id, tab.tab_id
                                            ));
                                        } else if tab.sync_state == "disk_diverged" {
                                            diverged_mirrors = diverged_mirrors.saturating_add(1);
                                            mirror_issues.push(format!(
                                                "{}/{}: marked disk_diverged",
                                                tab.wb_id, tab.tab_id
                                            ));
                                        }
                                    } else if disk.sha256 == db_sha {
                                        if tab.sync_state == "disk_diverged" {
                                            stale_clean_mirrors =
                                                stale_clean_mirrors.saturating_add(1);
                                            mirror_issues.push(format!(
                                                "{}/{}: disk matches calc.db but sync_state is still disk_diverged (run --fix or reconcile)",
                                                tab.wb_id, tab.tab_id
                                            ));
                                        }
                                    } else {
                                        diverged_mirrors = diverged_mirrors.saturating_add(1);
                                        mirror_issues.push(format!(
                                            "{}/{}: disk_diverged (external edit preserved; resolve via accept_disk or keep_db)",
                                            tab.wb_id, tab.tab_id
                                        ));
                                    }
                                }
                            }
                        }

                        // Detect orphaned `.mmd` files under `<data_dir>/workbooks/` not backed by a managed tab.
                        let mut orphan_list = Vec::new();
                        for mmd in &active_scan.mmd_files {
                            if mmd.starts_with(&workbooks_dir) && !expected_mirrors.contains(mmd) {
                                orphaned_mirrors = orphaned_mirrors.saturating_add(1);
                                orphan_list.push(mmd.display().to_string());
                            }
                        }

                        if !fix_repair_errors.is_empty() {
                            mirror_issues.extend(fix_repair_errors.iter().cloned());
                        }
                        if writer_locked && fix && !mirror_issues.is_empty() {
                            mirror_issues.push(
                                "live owo-calcd holds calc.db.lock; stop daemon before running --doctor --fix"
                                    .to_owned(),
                            );
                        }

                        if !mirror_issues.is_empty() {
                            checks.push(DoctorCheck {
                                id: "mirrors".to_owned(),
                                status: DoctorStatus::Fail,
                                detail: format!(
                                    "missing={missing_mirrors}, stale_clean={stale_clean_mirrors}, diverged={diverged_mirrors}, orphaned={orphaned_mirrors}: {}",
                                    mirror_issues.join("; ")
                                ),
                            });
                        } else if orphaned_mirrors > 0 {
                            checks.push(DoctorCheck {
                                id: "mirrors".to_owned(),
                                status: DoctorStatus::Warn,
                                detail: format!(
                                    "{} managed mirror(s) verified synced; {orphaned_mirrors} orphaned .mmd file(s) preserved for manual review: {}",
                                    tabs.len(),
                                    orphan_list.join(", ")
                                ),
                            });
                        } else {
                            checks.push(DoctorCheck {
                                id: "mirrors".to_owned(),
                                status: DoctorStatus::Pass,
                                detail: format!("{} managed mirror(s) verified synced", tabs.len()),
                            });
                        }
                    }
                    Err(err) => {
                        checks.push(DoctorCheck {
                            id: "mirrors".to_owned(),
                            status: DoctorStatus::Fail,
                            detail: err,
                        });
                    }
                }

                match query_revision_budget_ro(&conn) {
                    Ok(stats) => {
                        revision_rows = stats.rows;
                        revision_bytes = stats.bytes;
                        max_tab_revisions_observed = stats.max_per_tab;
                        let over_budget = stats.max_per_tab > MAX_TAB_REVISIONS
                            || stats.bytes > MAX_TAB_REVISIONS_BYTES
                            || stats.linked_repo_rows > 0;
                        checks.push(DoctorCheck {
                            id: "tab_revisions_budget".to_owned(),
                            status: if over_budget {
                                DoctorStatus::Fail
                            } else {
                                DoctorStatus::Pass
                            },
                            detail: format!(
                                "rows={}, bytes={}/{}, max_per_tab={}/{}, linked_repo_rows={}",
                                stats.rows,
                                stats.bytes,
                                MAX_TAB_REVISIONS_BYTES,
                                stats.max_per_tab,
                                MAX_TAB_REVISIONS,
                                stats.linked_repo_rows
                            ),
                        });
                    }
                    Err(err) => {
                        checks.push(DoctorCheck {
                            id: "tab_revisions_budget".to_owned(),
                            status: DoctorStatus::Fail,
                            detail: err,
                        });
                    }
                }
            }
            Err(err) => {
                checks.push(DoctorCheck {
                    id: "mirrors".to_owned(),
                    status: DoctorStatus::Fail,
                    detail: err.clone(),
                });
                checks.push(DoctorCheck {
                    id: "tab_revisions_budget".to_owned(),
                    status: DoctorStatus::Fail,
                    detail: err,
                });
            }
        }
    } else {
        checks.push(DoctorCheck {
            id: "mirrors".to_owned(),
            status: DoctorStatus::Warn,
            detail: "skipped mirror check (calc.db unavailable or failed integrity check)"
                .to_owned(),
        });
        checks.push(DoctorCheck {
            id: "tab_revisions_budget".to_owned(),
            status: DoctorStatus::Warn,
            detail: "skipped tab_revisions check (calc.db unavailable or failed integrity check)"
                .to_owned(),
        });
    }

    if writer_locked && fix {
        let needed_db_repair = remaining_tmp > 0
            || missing_mirrors > 0
            || stale_clean_mirrors > 0
            || max_tab_revisions_observed > MAX_TAB_REVISIONS
            || revision_bytes > MAX_TAB_REVISIONS_BYTES;
        checks.push(DoctorCheck {
            id: "writer_lock".to_owned(),
            status: if needed_db_repair {
                DoctorStatus::Fail
            } else {
                DoctorStatus::Warn
            },
            detail: "calc.db.lock is held by a live owo-calcd writer; mutating --fix steps were skipped (stop owo-calcd and re-run --doctor --fix)".to_owned(),
        });
    }

    let ok = checks.iter().all(|c| c.status != DoctorStatus::Fail);
    Ok(DoctorReport {
        ok,
        fix_mode: fix,
        data_dir: clean_data_dir.display().to_string(),
        checks,
        symlink_violations,
        orphan_tmp_files: remaining_tmp,
        missing_mirrors,
        stale_clean_mirrors,
        diverged_mirrors,
        orphaned_mirrors,
        revision_rows,
        revision_bytes,
        max_tab_revisions_observed,
        max_tab_revisions_limit: MAX_TAB_REVISIONS,
        max_tab_revisions_bytes_limit: MAX_TAB_REVISIONS_BYTES,
        repaired_actions,
    })
}

/// Formats a [`DoctorReport`] as concise, human-readable lines.
#[must_use]
pub fn format_doctor_text(report: &DoctorReport) -> String {
    let mut out = String::new();
    let mode = if report.fix_mode {
        "doctor --fix"
    } else {
        "doctor"
    };
    let status = if report.ok { "OK" } else { "FAILED" };
    out.push_str(&format!(
        "owo-calcd {mode}: {status} (data_dir={})\n",
        report.data_dir
    ));
    for check in &report.checks {
        let tag = match check.status {
            DoctorStatus::Pass => "PASS",
            DoctorStatus::Warn => "WARN",
            DoctorStatus::Fail => "FAIL",
        };
        out.push_str(&format!("  [{tag}] {}: {}\n", check.id, check.detail));
    }
    if !report.repaired_actions.is_empty() {
        out.push_str("Repairs applied:\n");
        for action in &report.repaired_actions {
            out.push_str(&format!("  - {action}\n"));
        }
    }
    out
}
