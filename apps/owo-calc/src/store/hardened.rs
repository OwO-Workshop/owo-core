//! Canonical `HardenedDb` (`~/.owo/products/calc/calc.db`) storage engine with atomic `0600`
//! `O_NOFOLLOW` write-through `.mmd` mirrors, boot/`owo restore` mirror reconciliation,
//! `LinkedRepo` disk-canonical tabs, bounded `tab_revisions`, and TTL-pruned `idempotency_keys`.

use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use owo_ctl::sqlite_fs::{
    TempPathGuard, check_not_symlink, ensure_dir_0700, fsync_dir, harden_regular_file_0600,
    open_regular_nofollow, unique_tmp_path,
};
use owo_ctl::{CtlError, Sha256, TccScopeGate, UmaskGuard};
use owo_sqlite::{DbOpenOptions, HardenedDb, Migration};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::core::limits::{
    LimitError, MAX_TAB_BYTES, MAX_TAB_REVISIONS, MAX_TAB_REVISIONS_BYTES, MAX_TABS_PER_WORKBOOK,
    validate_tab_source,
};
use crate::sanitize::sanitize_single_line;
use crate::store::backing::{
    ManagedSlug, TabBacking, TabId, ValidatedRepoPath, WorkbookId, managed_mirror_path,
    stage_managed_mirror_0600, verify_managed_parents_no_symlink, write_managed_mirror,
};
use crate::store::{
    DEFAULT_TAB_ID, DEFAULT_TAB_TITLE, DivergenceResolution, ReconcileReport, StoreError,
    TabEditOutcome, TabRecord, WorkbookOpenOutcome, WorkbookRecord, WorkbookStore,
    default_tab_source, map_ctl_store_err, now_unix_ms,
};

/// Canonical `calc.db` schema v1 loaded directly from `schema.sql`.
const SCHEMA_V1_SQL: &str = include_str!("schema.sql");

/// Forward-only schema migrations for `~/.owo/products/calc/calc.db` (`schema_version = 1`).
const CALC_MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "calc_initial_schema",
    sql: SCHEMA_V1_SQL,
}];

/// Maximum persisted idempotency entries retained in `calc.db` (`PROG-107` bound).
const MAX_PERSISTED_IDEMPOTENCY_ROWS: usize = 4_096;

/// Input payload for [`HardenedWorkbookStore::record_idempotency_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdempotencyWrite<'a> {
    pub caller_id: &'a str,
    pub action: &'a str,
    pub idempotency_key: &'a str,
    pub args_digest: &'a str,
    pub outcome_kind: &'a str,
    pub response_json: &'a str,
    pub now_ms: u64,
    pub ttl_ms: u64,
}

/// Persisted `idempotency_keys` record (`PROG-107`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedIdempotencyRecord {
    pub caller_id: String,
    pub action: String,
    pub idempotency_key: String,
    pub args_digest: String,
    pub outcome_kind: String,
    pub response_json: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

/// On-disk metadata + content digest observed for one managed mirror file via `O_NOFOLLOW`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MirrorDiskState {
    pub(crate) sha256: String,
    pub(crate) mode: u32,
    pub(crate) uid: u32,
}

/// Durable SQLite (`HardenedDb`) store with write-through `0600` `O_NOFOLLOW` `.mmd` mirrors.
pub struct HardenedWorkbookStore {
    db: HardenedDb,
    workbooks_dir: PathBuf,
    active_wb_id: Option<String>,
    writes: u64,
}

impl HardenedWorkbookStore {
    /// Opens `<root_dir>/calc.db` via [`HardenedDb`] and prepares `<root_dir>/workbooks/` at `0700`.
    ///
    /// Does not silently mutate existing `.mmd` mirrors on open; call [`Self::reconcile_mirrors`]
    /// at daemon startup or after `owo restore` to rehydrate missing/hash-matching mirrors and
    /// flag external edits as `disk_diverged`.
    pub fn open(root_dir: &Path) -> Result<Self, StoreError> {
        let clean_root = owo_ctl::strip_trailing_slashes(root_dir);
        ensure_dir_0700(&clean_root).map_err(map_ctl_store_err)?;
        let workbooks_dir = clean_root.join("workbooks");
        ensure_dir_0700(&workbooks_dir).map_err(map_ctl_store_err)?;
        let db_path = clean_root.join("calc.db");
        let mut db = HardenedDb::open(&db_path, DbOpenOptions::primary())
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        let _outcome = db
            .apply_migrations(CALC_MIGRATIONS)
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        // Backfill Wave 2 indexes/tables idempotently when opening a Wave 1 `#710` `user_version=1`
        // database, keeping `PRAGMA user_version = 1` aligned with `owo-component.json`.
        db.connection()
            .execute_batch(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_tabs_managed_slug
                    ON tabs (wb_id, slug)
                    WHERE backing_kind = 'managed' AND tombstoned_at_ms IS NULL;
                 CREATE TABLE IF NOT EXISTS idempotency_keys (
                    caller_id TEXT NOT NULL,
                    action TEXT NOT NULL,
                    idempotency_key TEXT NOT NULL,
                    args_digest TEXT NOT NULL,
                    outcome_kind TEXT NOT NULL,
                    response_json TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    expires_at_ms INTEGER NOT NULL,
                    PRIMARY KEY (caller_id, action, idempotency_key)
                );
                CREATE INDEX IF NOT EXISTS idx_idempotency_keys_expires_at
                    ON idempotency_keys (expires_at_ms);",
            )
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        let active_wb_id: Option<String> = db
            .connection()
            .query_row(
                "SELECT wb_id FROM workbooks ORDER BY updated_at_ms DESC, wb_id ASC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        Ok(Self {
            db,
            workbooks_dir,
            active_wb_id,
            writes: 0,
        })
    }

    /// Path to `<root_dir>/workbooks/`.
    #[must_use]
    pub fn workbooks_dir(&self) -> &Path {
        &self.workbooks_dir
    }

    /// Path to `<root_dir>/calc.db`.
    #[must_use]
    pub fn db_path(&self) -> &Path {
        self.db.path()
    }

    /// Atomically writes a consistent SQLite snapshot to `dest_path` via `VACUUM INTO` staged into
    /// a `0600` temp file under `UmaskGuard::restrict_077()`, fsynced, and renamed over `dest_path`.
    ///
    /// Preserves any previous snapshot on failure and refuses symlinks and directories fail-closed.
    pub fn snapshot_db_to(&self, dest_path: &Path) -> Result<(), StoreError> {
        let clean_dest = owo_ctl::strip_trailing_slashes(dest_path);
        let parent = clean_dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or(StoreError::InvalidPath("snapshot path has no parent directory"))?;
        ensure_dir_0700(parent).map_err(map_ctl_store_err)?;
        if let Some(meta) = check_not_symlink(&clean_dest).map_err(map_ctl_store_err)? {
            if meta.is_dir() {
                return Err(StoreError::InvalidPath(
                    "refusing to write snapshot over a directory",
                ));
            }
        }

        let mut tmp = TempPathGuard::file(unique_tmp_path(&clean_dest, "vacuum"));
        let tmp_str = tmp
            .path()
            .to_str()
            .ok_or(StoreError::InvalidPath("snapshot path must be valid UTF-8"))?;
        {
            let _umask = UmaskGuard::restrict_077().map_err(map_ctl_store_err)?;
            self.db
                .connection()
                .execute("VACUUM INTO ?1", [tmp_str])
                .map_err(|err| StoreError::Backend(err.to_string()))?;
        }
        harden_regular_file_0600(tmp.path()).map_err(map_ctl_store_err)?;
        let staged = open_regular_nofollow(tmp.path()).map_err(map_ctl_store_err)?;
        staged.sync_all().map_err(|err| {
            StoreError::Backend(format!("fsync snapshot '{}': {err}", tmp.path().display()))
        })?;
        drop(staged);

        if let Some(meta) = check_not_symlink(&clean_dest).map_err(map_ctl_store_err)? {
            if meta.is_dir() {
                return Err(StoreError::InvalidPath(
                    "refusing to overwrite directory with snapshot",
                ));
            }
        }
        fs::rename(tmp.path(), &clean_dest).map_err(|err| {
            StoreError::Backend(format!(
                "rename snapshot '{}' -> '{}': {err}",
                tmp.path().display(),
                clean_dest.display()
            ))
        })?;
        tmp.disarm();
        fsync_dir(parent).map_err(map_ctl_store_err)?;
        Ok(())
    }

    /// Creates a new managed tab inside an existing workbook and writes its initial `0600`
    /// `O_NOFOLLOW` `.mmd` mirror atomically. Rejects duplicate managed slugs within a workbook.
    pub fn create_managed_tab(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        title: &str,
        slug: &ManagedSlug,
    ) -> Result<TabRecord, StoreError> {
        let workbooks_dir = self.workbooks_dir.clone();
        let ts = now_unix_ms();
        let ts_i64 = i64::try_from(ts).unwrap_or(i64::MAX);
        let clean_title = sanitize_single_line(title);
        let safe_title = if clean_title.trim().is_empty() {
            tab_id.as_str().to_owned()
        } else {
            clean_title
        };
        let source_text = default_tab_source(&safe_title);
        let sha256 = owo_ctl::sha256_hex(source_text.as_bytes());

        let tx = self
            .db
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        let wb = query_workbook_row(&tx, wb_id.as_str())?
            .ok_or_else(|| StoreError::WorkbookNotFound(wb_id.as_str().to_owned()))?;
        if wb.tab_count >= MAX_TABS_PER_WORKBOOK {
            return Err(StoreError::TabLimitExceeded {
                max: MAX_TABS_PER_WORKBOOK,
            });
        }
        let slug_in_use: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM tabs
                 WHERE wb_id = ?1 AND slug = ?2
                   AND backing_kind = 'managed' AND tombstoned_at_ms IS NULL",
                params![wb_id.as_str(), slug.as_str()],
                |row| row.get(0),
            )
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        if slug_in_use > 0 {
            return Err(StoreError::InvalidIdentifier);
        }

        let sort_order = i64::try_from(wb.tab_count).unwrap_or(0);
        let next_wb_rev = i64::try_from(wb.workbook_rev.saturating_add(1)).unwrap_or(i64::MAX);

        tx.execute(
            "INSERT INTO tabs (
                wb_id, tab_id, title, slug, sort_order, backing_kind, linked_path,
                source_text, tab_rev, eval_rev, last_written_sha256, sync_state,
                tombstoned_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'managed', NULL, ?6, 0, 0, ?7, 'synced', NULL, ?8)",
            params![
                wb_id.as_str(),
                tab_id.as_str(),
                safe_title,
                slug.as_str(),
                sort_order,
                source_text,
                sha256,
                ts_i64,
            ],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        tx.execute(
            "UPDATE workbooks SET workbook_rev = ?1, updated_at_ms = ?2 WHERE wb_id = ?3",
            params![next_wb_rev, ts_i64, wb_id.as_str()],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        // Preflight & stage mirror BEFORE SQLite commit; rename AFTER commit so failed commits
        // never leave an orphaned `.mmd` file and symlink/ENOSPC faults roll back SQLite cleanly.
        let staged = stage_managed_mirror_0600(&workbooks_dir, wb_id, slug, source_text.as_bytes())?;
        tx.commit()
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        let _mirror = staged.commit()?;

        self.writes = self.writes.saturating_add(1);

        Ok(TabRecord {
            wb_id: wb_id.as_str().to_owned(),
            tab_id: tab_id.as_str().to_owned(),
            title: safe_title,
            backing: TabBacking::Managed(slug.clone()),
            source_text,
            tab_rev: 0,
            eval_rev: 0,
            last_written_sha256: sha256,
            sync_state: "synced".to_owned(),
            updated_at_ms: ts,
        })
    }

    /// Attaches an external git-repository `.mmd` / `.math.md` file as a `LinkedRepo` tab.
    ///
    /// Disk remains the sole canonical source: `tabs.source_text` stays empty in SQLite and zero
    /// rows are ever inserted into `tab_revisions`.
    pub fn attach_linked_repo_tab(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        title: Option<&str>,
        repo_root: &Path,
        file_path: &Path,
        tcc_gate: &mut TccScopeGate,
    ) -> Result<TabRecord, StoreError> {
        let (validated, disk_text) =
            ValidatedRepoPath::validate_and_read_in_repo(file_path, repo_root, tcc_gate)?;
        let linked_str = validated
            .as_path()
            .to_str()
            .ok_or(StoreError::InvalidPath(
                "linked repo path must be valid UTF-8",
            ))?
            .to_owned();
        let sha256 = owo_ctl::sha256_hex(disk_text.as_bytes());
        let ts = now_unix_ms();
        let ts_i64 = i64::try_from(ts).unwrap_or(i64::MAX);
        let tab_title = title
            .map(sanitize_single_line)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| tab_id.as_str().to_owned());

        let tx = self
            .db
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        let wb = query_workbook_row(&tx, wb_id.as_str())?
            .ok_or_else(|| StoreError::WorkbookNotFound(wb_id.as_str().to_owned()))?;
        if wb.tab_count >= MAX_TABS_PER_WORKBOOK {
            return Err(StoreError::TabLimitExceeded {
                max: MAX_TABS_PER_WORKBOOK,
            });
        }
        let sort_order = i64::try_from(wb.tab_count).unwrap_or(0);
        let next_wb_rev = i64::try_from(wb.workbook_rev.saturating_add(1)).unwrap_or(i64::MAX);

        tx.execute(
            "INSERT INTO tabs (
                wb_id, tab_id, title, slug, sort_order, backing_kind, linked_path,
                source_text, tab_rev, eval_rev, last_written_sha256, sync_state,
                tombstoned_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'linked_repo', ?6, '', 0, 0, ?7, 'synced', NULL, ?8)",
            params![
                wb_id.as_str(),
                tab_id.as_str(),
                tab_title,
                tab_id.as_str(),
                sort_order,
                linked_str,
                sha256,
                ts_i64,
            ],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        tx.execute(
            "UPDATE workbooks SET workbook_rev = ?1, updated_at_ms = ?2 WHERE wb_id = ?3",
            params![next_wb_rev, ts_i64, wb_id.as_str()],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        tx.commit()
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        self.writes = self.writes.saturating_add(1);

        Ok(TabRecord {
            wb_id: wb_id.as_str().to_owned(),
            tab_id: tab_id.as_str().to_owned(),
            title: tab_title,
            backing: TabBacking::LinkedRepo(validated),
            source_text: disk_text,
            tab_rev: 0,
            eval_rev: 0,
            last_written_sha256: sha256,
            sync_state: "synced".to_owned(),
            updated_at_ms: ts,
        })
    }

    /// Reloads a `LinkedRepo` tab from its canonical disk file via `O_NOFOLLOW`, bumping
    /// `(tab_rev, eval_rev)` and `last_written_sha256` if content changed while keeping
    /// `tabs.source_text` empty and `tab_revisions` at zero rows.
    pub fn reload_linked_tab(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        repo_root: &Path,
        tcc_gate: &mut TccScopeGate,
    ) -> Result<TabRecord, StoreError> {
        let current = query_tab_row(self.db.connection(), wb_id.as_str(), tab_id.as_str())?
            .ok_or_else(|| StoreError::TabNotFound {
                wb_id: wb_id.as_str().to_owned(),
                tab_id: tab_id.as_str().to_owned(),
            })?;
        let TabBacking::LinkedRepo(ref linked) = current.backing else {
            return Err(StoreError::InvalidPath(
                "reload_linked_tab requires a LinkedRepo tab",
            ));
        };

        let (validated, disk_text) =
            ValidatedRepoPath::validate_and_read_in_repo(linked.as_path(), repo_root, tcc_gate)?;
        let sha256 = owo_ctl::sha256_hex(disk_text.as_bytes());
        let ts = now_unix_ms();
        let ts_i64 = i64::try_from(ts).unwrap_or(i64::MAX);

        let changed = sha256 != current.last_written_sha256;
        let next_tab_rev = if changed {
            current.tab_rev.saturating_add(1)
        } else {
            current.tab_rev
        };
        let next_eval_rev = if changed {
            current.eval_rev.saturating_add(1)
        } else {
            current.eval_rev
        };

        if changed {
            let tx = self
                .db
                .connection_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| StoreError::Backend(err.to_string()))?;
            tx.execute(
                "UPDATE tabs
                 SET source_text = '', tab_rev = ?1, eval_rev = ?2,
                     last_written_sha256 = ?3, sync_state = 'synced', updated_at_ms = ?4
                 WHERE wb_id = ?5 AND tab_id = ?6",
                params![
                    i64::try_from(next_tab_rev).unwrap_or(i64::MAX),
                    i64::try_from(next_eval_rev).unwrap_or(i64::MAX),
                    sha256,
                    ts_i64,
                    wb_id.as_str(),
                    tab_id.as_str(),
                ],
            )
            .map_err(|err| StoreError::Backend(err.to_string()))?;
            tx.commit()
                .map_err(|err| StoreError::Backend(err.to_string()))?;
            self.writes = self.writes.saturating_add(1);
        }

        Ok(TabRecord {
            wb_id: current.wb_id,
            tab_id: current.tab_id,
            title: current.title,
            backing: TabBacking::LinkedRepo(validated),
            source_text: disk_text,
            tab_rev: next_tab_rev,
            eval_rev: next_eval_rev,
            last_written_sha256: sha256,
            sync_state: "synced".to_owned(),
            updated_at_ms: ts,
        })
    }

    /// Returns total retained revision count for `(wb_id, tab_id)`.
    pub fn tab_revision_count(&self, wb_id: &WorkbookId, tab_id: &TabId) -> Result<usize, StoreError> {
        let count: i64 = self
            .db
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM tab_revisions WHERE wb_id = ?1 AND tab_id = ?2",
                params![wb_id.as_str(), tab_id.as_str()],
                |row| row.get(0),
            )
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        usize::try_from(count).map_err(|_| StoreError::Backend("negative revision count".to_owned()))
    }

    /// Returns ascending revision numbers currently retained for `(wb_id, tab_id)`.
    pub fn list_tab_revision_numbers(
        &self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
    ) -> Result<Vec<u64>, StoreError> {
        let mut stmt = self
            .db
            .connection()
            .prepare(
                "SELECT rev FROM tab_revisions
                 WHERE wb_id = ?1 AND tab_id = ?2
                 ORDER BY rev ASC",
            )
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        let rows = stmt
            .query_map(params![wb_id.as_str(), tab_id.as_str()], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let rev = row.map_err(|err| StoreError::Backend(err.to_string()))?;
            out.push(u64::try_from(rev).unwrap_or(0));
        }
        Ok(out)
    }

    /// Returns aggregate bytes retained across all rows in `tab_revisions`.
    pub fn total_revision_bytes(&self) -> Result<usize, StoreError> {
        let total: i64 = self
            .db
            .connection()
            .query_row(
                "SELECT COALESCE(SUM(byte_len), 0) FROM tab_revisions",
                [],
                |row| row.get(0),
            )
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        usize::try_from(total).map_err(|_| StoreError::Backend("negative revision bytes".to_owned()))
    }

    /// Enforces `tab_revisions` budgets across all tabs: deletes stray `linked_repo` rows,
    /// trims per-tab counts to `<= 25` across every tab first, then enforces the global `4 MiB`
    /// FIFO byte budget once so overflowing tabs cannot evict another tab's valid history.
    pub fn prune_all_revisions(&mut self) -> Result<usize, StoreError> {
        let tx = self
            .db
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        let before: i64 = tx
            .query_row("SELECT COUNT(*) FROM tab_revisions", [], |r| r.get(0))
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        tx.execute(
            "DELETE FROM tab_revisions
             WHERE (wb_id, tab_id) IN (
                 SELECT wb_id, tab_id FROM tabs WHERE backing_kind = 'linked_repo'
             )",
            [],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        let tab_keys: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare("SELECT DISTINCT wb_id, tab_id FROM tab_revisions ORDER BY wb_id, tab_id")
                .map_err(|err| StoreError::Backend(err.to_string()))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|err| StoreError::Backend(err.to_string()))?;
            let mut keys = Vec::new();
            for row in rows {
                keys.push(row.map_err(|err| StoreError::Backend(err.to_string()))?);
            }
            keys
        };
        for (wb, tab) in &tab_keys {
            prune_tab_revision_count(&tx, wb, tab)?;
        }
        prune_global_revision_bytes(&tx)?;

        let after: i64 = tx
            .query_row("SELECT COUNT(*) FROM tab_revisions", [], |r| r.get(0))
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        tx.commit()
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        Ok(usize::try_from(before.saturating_sub(after)).unwrap_or(0))
    }

    /// Records a TTL-bounded `PROG-107` idempotency result and prunes expired/excess rows inside
    /// the same transaction. Fails closed if an active key already exists with a different
    /// `args_digest`.
    pub fn record_idempotency_key(&mut self, entry: &IdempotencyWrite<'_>) -> Result<(), StoreError> {
        let expires_at_ms = entry.now_ms.saturating_add(entry.ttl_ms);
        let now_i64 = i64::try_from(entry.now_ms).unwrap_or(i64::MAX);
        let exp_i64 = i64::try_from(expires_at_ms).unwrap_or(i64::MAX);
        let max_rows = i64::try_from(MAX_PERSISTED_IDEMPOTENCY_ROWS).unwrap_or(4_096);

        let tx = self
            .db
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        tx.execute(
            "DELETE FROM idempotency_keys WHERE expires_at_ms <= ?1",
            params![now_i64],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        let existing_digest: Option<String> = tx
            .query_row(
                "SELECT args_digest FROM idempotency_keys
                 WHERE caller_id = ?1 AND action = ?2 AND idempotency_key = ?3",
                params![entry.caller_id, entry.action, entry.idempotency_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        if let Some(prev) = existing_digest {
            if prev != entry.args_digest {
                return Err(StoreError::Backend(
                    "idempotency key conflict: mismatched args_digest".to_owned(),
                ));
            }
            tx.commit()
                .map_err(|err| StoreError::Backend(err.to_string()))?;
            return Ok(());
        }

        tx.execute(
            "INSERT INTO idempotency_keys (
                caller_id, action, idempotency_key, args_digest,
                outcome_kind, response_json, created_at_ms, expires_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                entry.caller_id,
                entry.action,
                entry.idempotency_key,
                entry.args_digest,
                entry.outcome_kind,
                entry.response_json,
                now_i64,
                exp_i64,
            ],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        tx.execute(
            "DELETE FROM idempotency_keys
             WHERE rowid NOT IN (
                 SELECT rowid FROM idempotency_keys
                 ORDER BY rowid DESC
                 LIMIT ?1
             )",
            params![max_rows],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        tx.commit()
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        Ok(())
    }

    /// Looks up a non-expired `PROG-107` persisted idempotency record.
    pub fn lookup_idempotency_key(
        &self,
        caller_id: &str,
        action: &str,
        idempotency_key: &str,
        now_ms: u64,
    ) -> Result<Option<PersistedIdempotencyRecord>, StoreError> {
        let now_i64 = i64::try_from(now_ms).unwrap_or(i64::MAX);
        let row_opt = self
            .db
            .connection()
            .query_row(
                "SELECT caller_id, action, idempotency_key, args_digest,
                        outcome_kind, response_json, created_at_ms, expires_at_ms
                 FROM idempotency_keys
                 WHERE caller_id = ?1 AND action = ?2 AND idempotency_key = ?3
                   AND expires_at_ms > ?4",
                params![caller_id, action, idempotency_key, now_i64],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, i64>(7)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        Ok(row_opt.map(
            |(
                caller_id,
                action,
                idempotency_key,
                args_digest,
                outcome_kind,
                response_json,
                created_at_ms,
                expires_at_ms,
            )| PersistedIdempotencyRecord {
                caller_id,
                action,
                idempotency_key,
                args_digest,
                outcome_kind,
                response_json,
                created_at_ms: u64::try_from(created_at_ms).unwrap_or(0),
                expires_at_ms: u64::try_from(expires_at_ms).unwrap_or(0),
            },
        ))
    }

    /// Prunes expired rows from `idempotency_keys` and returns the number of rows deleted.
    pub fn prune_expired_idempotency_keys(&mut self, now_ms: u64) -> Result<usize, StoreError> {
        let now_i64 = i64::try_from(now_ms).unwrap_or(i64::MAX);
        let deleted = self
            .db
            .connection()
            .execute(
                "DELETE FROM idempotency_keys WHERE expires_at_ms <= ?1",
                params![now_i64],
            )
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        Ok(deleted)
    }

    /// Reconciles managed mirrors while optionally skipping symlinked mirror/parent paths (used by
    /// `--doctor --fix` so healthy tabs still heal while symlink violations remain reported).
    ///
    /// Fails closed on foreign UID, special mode bits (`0o7000`), and group/world-writable modes
    /// (`0o022`) instead of silently overwriting tampered files.
    pub(crate) fn reconcile_managed_mirrors_inner(
        &mut self,
        fail_on_symlink: bool,
    ) -> Result<ReconcileReport, StoreError> {
        let workbooks_dir = self.workbooks_dir.clone();
        let expected_uid = owo_ctl::transport::current_euid();
        let managed_tabs = list_managed_tabs(self.db.connection())?;
        let mut report = ReconcileReport::default();

        for tab in managed_tabs {
            let wb_id = WorkbookId::parse(&tab.wb_id)?;
            let TabBacking::Managed(ref slug) = tab.backing else {
                continue;
            };
            let db_sha = owo_ctl::sha256_hex(tab.source_text.as_bytes());

            match inspect_managed_mirror(&workbooks_dir, &wb_id, slug) {
                Err(StoreError::SymlinkRefused(path)) => {
                    report.symlinks_refused = report.symlinks_refused.saturating_add(1);
                    if fail_on_symlink {
                        return Err(StoreError::SymlinkRefused(path));
                    }
                    continue;
                }
                Err(err) => return Err(err),
                Ok(None) => {
                    match write_managed_mirror(&workbooks_dir, &wb_id, slug, tab.source_text.as_bytes())
                    {
                        Ok(_) => {
                            update_tab_sync_state(
                                self.db.connection(),
                                &tab.wb_id,
                                &tab.tab_id,
                                &db_sha,
                                "synced",
                            )?;
                            report.rehydrated = report.rehydrated.saturating_add(1);
                            self.writes = self.writes.saturating_add(1);
                        }
                        Err(StoreError::SymlinkRefused(path)) => {
                            report.symlinks_refused = report.symlinks_refused.saturating_add(1);
                            if fail_on_symlink {
                                return Err(StoreError::SymlinkRefused(path));
                            }
                        }
                        Err(err) => return Err(err),
                    }
                }
                Ok(Some(disk)) => {
                    validate_mirror_security_bits(&workbooks_dir, &wb_id, slug, &disk, expected_uid)?;

                    if disk.sha256 == tab.last_written_sha256 {
                        if disk.sha256 != db_sha || disk.mode != 0o600 {
                            match write_managed_mirror(
                                &workbooks_dir,
                                &wb_id,
                                slug,
                                tab.source_text.as_bytes(),
                            ) {
                                Ok(_) => {
                                    update_tab_sync_state(
                                        self.db.connection(),
                                        &tab.wb_id,
                                        &tab.tab_id,
                                        &db_sha,
                                        "synced",
                                    )?;
                                    report.rehydrated = report.rehydrated.saturating_add(1);
                                    self.writes = self.writes.saturating_add(1);
                                }
                                Err(StoreError::SymlinkRefused(path)) => {
                                    report.symlinks_refused =
                                        report.symlinks_refused.saturating_add(1);
                                    if fail_on_symlink {
                                        return Err(StoreError::SymlinkRefused(path));
                                    }
                                }
                                Err(err) => return Err(err),
                            }
                        } else {
                            if tab.sync_state != "synced" {
                                update_tab_sync_state(
                                    self.db.connection(),
                                    &tab.wb_id,
                                    &tab.tab_id,
                                    &db_sha,
                                    "synced",
                                )?;
                            }
                            report.already_synced = report.already_synced.saturating_add(1);
                        }
                    } else if disk.sha256 == db_sha {
                        if disk.mode != 0o600 {
                            match write_managed_mirror(
                                &workbooks_dir,
                                &wb_id,
                                slug,
                                tab.source_text.as_bytes(),
                            ) {
                                Ok(_) => {
                                    report.rehydrated = report.rehydrated.saturating_add(1);
                                    self.writes = self.writes.saturating_add(1);
                                }
                                Err(StoreError::SymlinkRefused(path)) => {
                                    report.symlinks_refused =
                                        report.symlinks_refused.saturating_add(1);
                                    if fail_on_symlink {
                                        return Err(StoreError::SymlinkRefused(path));
                                    }
                                    continue;
                                }
                                Err(err) => return Err(err),
                            }
                        } else {
                            report.already_synced = report.already_synced.saturating_add(1);
                        }
                        update_tab_sync_state(
                            self.db.connection(),
                            &tab.wb_id,
                            &tab.tab_id,
                            &db_sha,
                            "synced",
                        )?;
                    } else {
                        // External edit / post-backup divergence: NEVER overwrite disk bytes!
                        update_tab_sync_state(
                            self.db.connection(),
                            &tab.wb_id,
                            &tab.tab_id,
                            &tab.last_written_sha256,
                            "disk_diverged",
                        )?;
                        report.diverged = report.diverged.saturating_add(1);
                    }
                }
            }
        }

        Ok(report)
    }
}

fn validate_mirror_security_bits(
    workbooks_dir: &Path,
    wb_id: &WorkbookId,
    slug: &ManagedSlug,
    disk: &MirrorDiskState,
    expected_uid: u32,
) -> Result<(), StoreError> {
    let mirror = managed_mirror_path(workbooks_dir, wb_id, slug);
    if disk.uid != expected_uid {
        return Err(StoreError::Backend(format!(
            "refusing managed mirror '{}' owned by uid {}, expected {expected_uid}",
            mirror.display(),
            disk.uid
        )));
    }
    if (disk.mode & 0o7000) != 0 {
        return Err(StoreError::Backend(format!(
            "refusing managed mirror '{}' with disallowed special mode bits ({:04o})",
            mirror.display(),
            disk.mode
        )));
    }
    if (disk.mode & 0o022) != 0 {
        return Err(StoreError::Backend(format!(
            "refusing group/world-writable managed mirror '{}' (mode {:04o}, possible tampering)",
            mirror.display(),
            disk.mode
        )));
    }
    Ok(())
}

/// Verifies `<workbooks_dir>` and `<workbooks_dir>/<wb_id>` are non-symlink directories, then
/// streams the managed mirror via `O_NOFOLLOW`, returning full `0o7777` mode bits, UID, and
/// SHA-256 digest without allocating unbounded RAM on oversized files.
pub(crate) fn inspect_managed_mirror(
    workbooks_dir: &Path,
    wb_id: &WorkbookId,
    slug: &ManagedSlug,
) -> Result<Option<MirrorDiskState>, StoreError> {
    let wb_dir = verify_managed_parents_no_symlink(workbooks_dir, wb_id)?;
    let path = wb_dir.join(format!("{}.mmd", slug.as_str()));
    let mut file = match open_regular_nofollow(&path) {
        Ok(f) => f,
        Err(CtlError::SymlinkRefused(p)) => return Err(StoreError::SymlinkRefused(p)),
        Err(CtlError::Io { ref source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(other) => return Err(map_ctl_store_err(other)),
    };
    let meta = file
        .metadata()
        .map_err(|err| StoreError::Backend(format!("fstat '{}': {err}", path.display())))?;
    let mode = meta.permissions().mode() & 0o7777;
    let uid = meta.uid();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| StoreError::Backend(format!("read '{}': {err}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(Some(MirrorDiskState {
        sha256: hasher.finalize_hex(),
        mode,
        uid,
    }))
}

/// Opens a managed mirror ONCE via `O_NOFOLLOW`, verifies parent dirs, UID, and mode bits
/// (`0o7000`/`0o022`), reads bounded UTF-8 (`<= MAX_TAB_BYTES`, `<= MAX_TAB_LINES`), tightens safe
/// modes to `0600` on that same descriptor, and confirms the path's `(dev, ino)` did not change.
fn read_and_harden_managed_mirror_single_open(
    workbooks_dir: &Path,
    wb_id: &WorkbookId,
    slug: &ManagedSlug,
) -> Result<String, StoreError> {
    let wb_dir = verify_managed_parents_no_symlink(workbooks_dir, wb_id)?;
    let path = wb_dir.join(format!("{}.mmd", slug.as_str()));
    let file = match open_regular_nofollow(&path) {
        Ok(f) => f,
        Err(CtlError::SymlinkRefused(p)) => return Err(StoreError::SymlinkRefused(p)),
        Err(CtlError::Io { ref source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Err(StoreError::InvalidPath("managed mirror is absent"));
        }
        Err(other) => return Err(map_ctl_store_err(other)),
    };
    let meta = file
        .metadata()
        .map_err(|err| StoreError::Backend(format!("fstat '{}': {err}", path.display())))?;
    let expected_uid = owo_ctl::transport::current_euid();
    let mode = meta.permissions().mode() & 0o7777;
    if meta.uid() != expected_uid {
        return Err(StoreError::Backend(format!(
            "refusing managed mirror '{}' owned by uid {}, expected {expected_uid}",
            path.display(),
            meta.uid()
        )));
    }
    if (mode & 0o7000) != 0 {
        return Err(StoreError::Backend(format!(
            "refusing managed mirror '{}' with disallowed special mode bits ({mode:04o})",
            path.display()
        )));
    }
    if (mode & 0o022) != 0 {
        return Err(StoreError::Backend(format!(
            "refusing group/world-writable managed mirror '{}' (mode {mode:04o}, possible tampering)",
            path.display()
        )));
    }

    let mut buf = Vec::new();
    let cap = (MAX_TAB_BYTES as u64).saturating_add(1);
    (&file)
        .take(cap)
        .read_to_end(&mut buf)
        .map_err(|err| StoreError::Backend(format!("read '{}': {err}", path.display())))?;
    if buf.len() > MAX_TAB_BYTES {
        return Err(StoreError::Limit(LimitError::PayloadTooLarge {
            bytes: buf.len(),
            max_bytes: MAX_TAB_BYTES,
        }));
    }
    let text = String::from_utf8(buf)
        .map_err(|_| StoreError::InvalidPath("managed mirror file is not valid UTF-8"))?;
    let _ = validate_tab_source(&text)?;

    if mode != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                StoreError::Backend(format!("chmod 0600 '{}': {err}", path.display()))
            })?;
        let verified = file
            .metadata()
            .map_err(|err| StoreError::Backend(format!("verify fstat '{}': {err}", path.display())))?;
        if (verified.permissions().mode() & 0o7777) != 0o600 {
            return Err(StoreError::Backend(format!(
                "failed to tighten '{}' to 0600",
                path.display()
            )));
        }
    }

    // Confirm path still resolves to the exact same non-symlink inode we read and hardened.
    let _ = verify_managed_parents_no_symlink(workbooks_dir, wb_id)?;
    let post = check_not_symlink(&path)
        .map_err(map_ctl_store_err)?
        .ok_or(StoreError::InvalidPath("managed mirror vanished during accept_disk"))?;
    if post.dev() != meta.dev() || post.ino() != meta.ino() {
        return Err(StoreError::Backend(
            "managed mirror was replaced concurrently during accept_disk".to_owned(),
        ));
    }

    Ok(text)
}

fn update_tab_sync_state(
    conn: &Connection,
    wb_id: &str,
    tab_id: &str,
    last_written_sha256: &str,
    sync_state: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE tabs SET last_written_sha256 = ?1, sync_state = ?2
         WHERE wb_id = ?3 AND tab_id = ?4",
        params![last_written_sha256, sync_state, wb_id, tab_id],
    )
    .map_err(|err| StoreError::Backend(err.to_string()))?;
    Ok(())
}

fn decode_backing(
    backing_kind: &str,
    slug: &str,
    linked_path: Option<&str>,
) -> Result<TabBacking, StoreError> {
    match backing_kind {
        "managed" => Ok(TabBacking::Managed(ManagedSlug::parse(slug)?)),
        "linked_repo" => {
            let raw = linked_path.ok_or_else(|| {
                StoreError::Backend("linked_repo tab missing linked_path".to_owned())
            })?;
            Ok(TabBacking::LinkedRepo(ValidatedRepoPath::parse(Path::new(
                raw,
            ))?))
        }
        other => Err(StoreError::Backend(format!(
            "unknown backing_kind '{other}'"
        ))),
    }
}

struct RawTabRow {
    wb_id: String,
    tab_id: String,
    title: String,
    slug: String,
    backing_kind: String,
    linked_path: Option<String>,
    source_text: String,
    tab_rev: i64,
    eval_rev: i64,
    last_written_sha256: String,
    sync_state: String,
    updated_at_ms: i64,
}

fn read_raw_tab_row(row: &Row<'_>) -> rusqlite::Result<RawTabRow> {
    Ok(RawTabRow {
        wb_id: row.get(0)?,
        tab_id: row.get(1)?,
        title: row.get(2)?,
        slug: row.get(3)?,
        backing_kind: row.get(4)?,
        linked_path: row.get(5)?,
        source_text: row.get(6)?,
        tab_rev: row.get(7)?,
        eval_rev: row.get(8)?,
        last_written_sha256: row.get(9)?,
        sync_state: row.get(10)?,
        updated_at_ms: row.get(11)?,
    })
}

fn decode_tab_row(raw: RawTabRow) -> Result<TabRecord, StoreError> {
    let valid_wb = WorkbookId::parse(&raw.wb_id)?;
    let valid_tab = TabId::parse(&raw.tab_id)?;
    let backing = decode_backing(&raw.backing_kind, &raw.slug, raw.linked_path.as_deref())?;
    Ok(TabRecord {
        wb_id: valid_wb.as_str().to_owned(),
        tab_id: valid_tab.as_str().to_owned(),
        title: raw.title,
        backing,
        source_text: raw.source_text,
        tab_rev: u64::try_from(raw.tab_rev).unwrap_or(0),
        eval_rev: u64::try_from(raw.eval_rev).unwrap_or(0),
        last_written_sha256: raw.last_written_sha256,
        sync_state: raw.sync_state,
        updated_at_ms: u64::try_from(raw.updated_at_ms).unwrap_or(0),
    })
}

fn list_managed_tabs(conn: &Connection) -> Result<Vec<TabRecord>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT wb_id, tab_id, title, slug, backing_kind, linked_path, source_text,
                    tab_rev, eval_rev, last_written_sha256, sync_state, updated_at_ms
             FROM tabs
             WHERE backing_kind = 'managed' AND tombstoned_at_ms IS NULL
             ORDER BY wb_id ASC, sort_order ASC, tab_id ASC",
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;
    let rows = stmt
        .query_map([], read_raw_tab_row)
        .map_err(|err| StoreError::Backend(err.to_string()))?;

    let mut out = Vec::new();
    for row in rows {
        let raw = row.map_err(|err| StoreError::Backend(err.to_string()))?;
        out.push(decode_tab_row(raw)?);
    }
    Ok(out)
}

fn query_workbook_row(
    conn: &Connection,
    wb_id: &str,
) -> Result<Option<WorkbookRecord>, StoreError> {
    let wb_opt: Option<(String, String, i64, String, i64)> = conn
        .query_row(
            "SELECT wb_id, title, workbook_rev, active_tab_id, updated_at_ms
             FROM workbooks WHERE wb_id = ?1",
            params![wb_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()
        .map_err(|err| StoreError::Backend(err.to_string()))?;
    let Some((id, title, wb_rev, active_tab_id, updated_at_ms)) = wb_opt else {
        return Ok(None);
    };
    let valid_wb = WorkbookId::parse(&id)?;
    let valid_tab = TabId::parse(&active_tab_id)?;
    let tab_count_i64: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tabs WHERE wb_id = ?1 AND tombstoned_at_ms IS NULL",
            params![wb_id],
            |row| row.get(0),
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;
    Ok(Some(WorkbookRecord {
        wb_id: valid_wb.as_str().to_owned(),
        title,
        workbook_rev: u64::try_from(wb_rev).unwrap_or(0),
        active_tab_id: valid_tab.as_str().to_owned(),
        tab_count: usize::try_from(tab_count_i64).unwrap_or(0),
        updated_at_ms: u64::try_from(updated_at_ms).unwrap_or(0),
    }))
}

fn query_tab_row(
    conn: &Connection,
    wb_id: &str,
    tab_id: &str,
) -> Result<Option<TabRecord>, StoreError> {
    let raw_opt = conn
        .query_row(
            "SELECT wb_id, tab_id, title, slug, backing_kind, linked_path, source_text,
                    tab_rev, eval_rev, last_written_sha256, sync_state, updated_at_ms
             FROM tabs
             WHERE wb_id = ?1 AND tab_id = ?2 AND tombstoned_at_ms IS NULL",
            params![wb_id, tab_id],
            read_raw_tab_row,
        )
        .optional()
        .map_err(|err| StoreError::Backend(err.to_string()))?;
    match raw_opt {
        Some(raw) => Ok(Some(decode_tab_row(raw)?)),
        None => Ok(None),
    }
}

fn prune_tab_revision_count(
    tx: &Transaction<'_>,
    wb_id: &str,
    tab_id: &str,
) -> Result<(), StoreError> {
    let max_per_tab = i64::try_from(MAX_TAB_REVISIONS).unwrap_or(25);
    tx.execute(
        "DELETE FROM tab_revisions
         WHERE wb_id = ?1 AND tab_id = ?2
           AND rev NOT IN (
               SELECT rev FROM tab_revisions
               WHERE wb_id = ?1 AND tab_id = ?2
               ORDER BY rev DESC
               LIMIT ?3
           )",
        params![wb_id, tab_id, max_per_tab],
    )
    .map_err(|err| StoreError::Backend(err.to_string()))?;
    Ok(())
}

fn prune_global_revision_bytes(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let max_bytes = i64::try_from(MAX_TAB_REVISIONS_BYTES).unwrap_or(4 * 1024 * 1024);
    // Evict strictly by monotonic SQLite `rowid` (insertion order matching SimWorkbookStore).
    loop {
        let total: i64 = tx
            .query_row(
                "SELECT COALESCE(SUM(byte_len), 0) FROM tab_revisions",
                [],
                |row| row.get(0),
            )
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        if total <= max_bytes {
            break;
        }
        let oldest_rowid: Option<i64> = tx
            .query_row(
                "SELECT rowid FROM tab_revisions ORDER BY rowid ASC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        let Some(rowid) = oldest_rowid else {
            break;
        };
        tx.execute(
            "DELETE FROM tab_revisions WHERE rowid = ?1",
            params![rowid],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;
    }
    Ok(())
}

fn prune_sql_revisions(
    tx: &Transaction<'_>,
    wb_id: &str,
    tab_id: &str,
) -> Result<(), StoreError> {
    prune_tab_revision_count(tx, wb_id, tab_id)?;
    prune_global_revision_bytes(tx)
}

impl WorkbookStore for HardenedWorkbookStore {
    fn open_or_create_workbook(
        &mut self,
        wb_id: &WorkbookId,
        title: Option<&str>,
    ) -> Result<WorkbookOpenOutcome, StoreError> {
        let workbooks_dir = self.workbooks_dir.clone();
        let tx = self
            .db
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        if let Some(wb) = query_workbook_row(&tx, wb_id.as_str())? {
            let tab = query_tab_row(&tx, &wb.wb_id, &wb.active_tab_id)?
                .ok_or_else(|| StoreError::TabNotFound {
                    wb_id: wb.wb_id.clone(),
                    tab_id: wb.active_tab_id.clone(),
                })?;
            drop(tx);
            self.active_wb_id = Some(wb.wb_id.clone());
            return Ok(WorkbookOpenOutcome {
                workbook: wb,
                active_tab: tab,
                created: false,
            });
        }

        let wb_title = title
            .map(sanitize_single_line)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| wb_id.as_str().to_owned());
        let ts = now_unix_ms();
        let ts_i64 = i64::try_from(ts).unwrap_or(i64::MAX);
        let tab_id = TabId::parse(DEFAULT_TAB_ID)?;
        let slug = ManagedSlug::parse(DEFAULT_TAB_ID)?;
        let source_text = default_tab_source(DEFAULT_TAB_TITLE);
        let sha256 = owo_ctl::sha256_hex(source_text.as_bytes());

        tx.execute(
            "INSERT INTO workbooks (wb_id, title, workbook_rev, active_tab_id, updated_at_ms)
             VALUES (?1, ?2, 0, ?3, ?4)",
            params![wb_id.as_str(), wb_title, tab_id.as_str(), ts_i64],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        tx.execute(
            "INSERT INTO tabs (
                wb_id, tab_id, title, slug, sort_order, backing_kind, linked_path,
                source_text, tab_rev, eval_rev, last_written_sha256, sync_state,
                tombstoned_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, 0, 'managed', NULL, ?5, 0, 0, ?6, 'synced', NULL, ?7)",
            params![
                wb_id.as_str(),
                tab_id.as_str(),
                DEFAULT_TAB_TITLE,
                slug.as_str(),
                source_text,
                sha256,
                ts_i64,
            ],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        let staged =
            stage_managed_mirror_0600(&workbooks_dir, wb_id, &slug, source_text.as_bytes())?;
        tx.commit()
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        let _mirror = staged.commit()?;

        self.active_wb_id = Some(wb_id.as_str().to_owned());
        self.writes = self.writes.saturating_add(1);

        let workbook = WorkbookRecord {
            wb_id: wb_id.as_str().to_owned(),
            title: wb_title,
            workbook_rev: 0,
            active_tab_id: tab_id.as_str().to_owned(),
            tab_count: 1,
            updated_at_ms: ts,
        };
        let active_tab = TabRecord {
            wb_id: wb_id.as_str().to_owned(),
            tab_id: tab_id.as_str().to_owned(),
            title: DEFAULT_TAB_TITLE.to_owned(),
            backing: TabBacking::Managed(slug),
            source_text,
            tab_rev: 0,
            eval_rev: 0,
            last_written_sha256: sha256,
            sync_state: "synced".to_owned(),
            updated_at_ms: ts,
        };
        Ok(WorkbookOpenOutcome {
            workbook,
            active_tab,
            created: true,
        })
    }

    fn get_workbook(&self, wb_id: &WorkbookId) -> Result<Option<WorkbookRecord>, StoreError> {
        query_workbook_row(self.db.connection(), wb_id.as_str())
    }

    fn get_tab(&self, wb_id: &WorkbookId, tab_id: &TabId) -> Result<Option<TabRecord>, StoreError> {
        query_tab_row(self.db.connection(), wb_id.as_str(), tab_id.as_str())
    }

    fn edit_tab_cas(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        new_text: &str,
        expected_tab_rev: u64,
    ) -> Result<TabEditOutcome, StoreError> {
        let _ = validate_tab_source(new_text)?;
        let ts = now_unix_ms();
        let ts_i64 = i64::try_from(ts).unwrap_or(i64::MAX);
        let sha256 = owo_ctl::sha256_hex(new_text.as_bytes());
        let byte_len_i64 = i64::try_from(new_text.len()).unwrap_or(i64::MAX);

        let workbooks_dir = self.workbooks_dir.clone();
        let tx = self
            .db
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        let current_tab = query_tab_row(&tx, wb_id.as_str(), tab_id.as_str())?.ok_or_else(
            || StoreError::TabNotFound {
                wb_id: wb_id.as_str().to_owned(),
                tab_id: tab_id.as_str().to_owned(),
            },
        )?;
        let TabBacking::Managed(ref slug) = current_tab.backing else {
            return Err(StoreError::InvalidPath(
                "LinkedRepo tabs are disk-canonical and cannot be edited through calc.db",
            ));
        };
        if current_tab.sync_state == "disk_diverged" {
            return Err(StoreError::Backend(
                "managed mirror is disk_diverged; resolve via accept_disk or keep_db first"
                    .to_owned(),
            ));
        }
        if current_tab.tab_rev != expected_tab_rev {
            return Err(StoreError::Conflict {
                expected: expected_tab_rev,
                actual: current_tab.tab_rev,
            });
        }
        let current_wb = query_workbook_row(&tx, wb_id.as_str())?
            .ok_or_else(|| StoreError::WorkbookNotFound(wb_id.as_str().to_owned()))?;

        let next_tab_rev = current_tab.tab_rev.saturating_add(1);
        let next_eval_rev = current_tab.eval_rev.saturating_add(1);
        let next_wb_rev = current_wb.workbook_rev.saturating_add(1);

        let next_tab_rev_i64 = i64::try_from(next_tab_rev).unwrap_or(i64::MAX);
        let next_eval_rev_i64 = i64::try_from(next_eval_rev).unwrap_or(i64::MAX);
        let next_wb_rev_i64 = i64::try_from(next_wb_rev).unwrap_or(i64::MAX);

        // Keep `last_written_sha256` at the prior on-disk hash until the staged rename succeeds so
        // a crash between DB commit and mirror rename auto-rehydrates cleanly (zero false divergence).
        tx.execute(
            "UPDATE tabs
             SET source_text = ?1, tab_rev = ?2, eval_rev = ?3,
                 sync_state = 'synced', updated_at_ms = ?4
             WHERE wb_id = ?5 AND tab_id = ?6",
            params![
                new_text,
                next_tab_rev_i64,
                next_eval_rev_i64,
                ts_i64,
                wb_id.as_str(),
                tab_id.as_str(),
            ],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        tx.execute(
            "UPDATE workbooks
             SET workbook_rev = ?1, active_tab_id = ?2, updated_at_ms = ?3
             WHERE wb_id = ?4",
            params![next_wb_rev_i64, tab_id.as_str(), ts_i64, wb_id.as_str()],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;

        tx.execute(
            "INSERT INTO tab_revisions (wb_id, tab_id, rev, source_text, byte_len, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                wb_id.as_str(),
                tab_id.as_str(),
                next_tab_rev_i64,
                new_text,
                byte_len_i64,
                ts_i64,
            ],
        )
        .map_err(|err| StoreError::Backend(err.to_string()))?;
        prune_sql_revisions(&tx, wb_id.as_str(), tab_id.as_str())?;

        // Preflight symlink/perms and stage+fsync temp file BEFORE committing SQLite.
        let staged = stage_managed_mirror_0600(&workbooks_dir, wb_id, slug, new_text.as_bytes())?;
        tx.commit()
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        let _mirror = staged.commit()?;

        update_tab_sync_state(
            self.db.connection(),
            wb_id.as_str(),
            tab_id.as_str(),
            &sha256,
            "synced",
        )?;

        self.active_wb_id = Some(wb_id.as_str().to_owned());
        self.writes = self.writes.saturating_add(1);

        let updated_tab = TabRecord {
            wb_id: current_tab.wb_id,
            tab_id: current_tab.tab_id,
            title: current_tab.title,
            backing: current_tab.backing,
            source_text: new_text.to_owned(),
            tab_rev: next_tab_rev,
            eval_rev: next_eval_rev,
            last_written_sha256: sha256,
            sync_state: "synced".to_owned(),
            updated_at_ms: ts,
        };
        Ok(TabEditOutcome {
            tab: updated_tab,
            workbook_rev: next_wb_rev,
        })
    }

    fn reconcile_mirrors(&mut self) -> Result<ReconcileReport, StoreError> {
        self.reconcile_managed_mirrors_inner(true)
    }

    fn resolve_divergence(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        resolution: DivergenceResolution,
    ) -> Result<TabRecord, StoreError> {
        let workbooks_dir = self.workbooks_dir.clone();
        let ts = now_unix_ms();
        let ts_i64 = i64::try_from(ts).unwrap_or(i64::MAX);

        let tx = self
            .db
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StoreError::Backend(err.to_string()))?;

        let current_tab = query_tab_row(&tx, wb_id.as_str(), tab_id.as_str())?.ok_or_else(
            || StoreError::TabNotFound {
                wb_id: wb_id.as_str().to_owned(),
                tab_id: tab_id.as_str().to_owned(),
            },
        )?;
        let TabBacking::Managed(ref slug) = current_tab.backing else {
            return Err(StoreError::InvalidPath(
                "divergence resolution applies only to Managed tabs",
            ));
        };
        let current_wb = query_workbook_row(&tx, wb_id.as_str())?
            .ok_or_else(|| StoreError::WorkbookNotFound(wb_id.as_str().to_owned()))?;

        match resolution {
            DivergenceResolution::KeepDb => {
                let db_sha = owo_ctl::sha256_hex(current_tab.source_text.as_bytes());
                let staged = stage_managed_mirror_0600(
                    &workbooks_dir,
                    wb_id,
                    slug,
                    current_tab.source_text.as_bytes(),
                )?;
                tx.execute(
                    "UPDATE tabs
                     SET last_written_sha256 = ?1, sync_state = 'synced', updated_at_ms = ?2
                     WHERE wb_id = ?3 AND tab_id = ?4",
                    params![db_sha, ts_i64, wb_id.as_str(), tab_id.as_str()],
                )
                .map_err(|err| StoreError::Backend(err.to_string()))?;
                tx.commit()
                    .map_err(|err| StoreError::Backend(err.to_string()))?;
                let _mirror = staged.commit()?;
                self.writes = self.writes.saturating_add(1);
                Ok(TabRecord {
                    last_written_sha256: db_sha,
                    sync_state: "synced".to_owned(),
                    updated_at_ms: ts,
                    ..current_tab
                })
            }
            DivergenceResolution::AcceptDisk => {
                let disk_text =
                    read_and_harden_managed_mirror_single_open(&workbooks_dir, wb_id, slug)?;
                let disk_sha = owo_ctl::sha256_hex(disk_text.as_bytes());
                if current_tab.sync_state == "synced" && disk_text == current_tab.source_text {
                    drop(tx);
                    return Ok(current_tab);
                }

                let byte_len_i64 = i64::try_from(disk_text.len()).unwrap_or(i64::MAX);
                let next_tab_rev = current_tab.tab_rev.saturating_add(1);
                let next_eval_rev = current_tab.eval_rev.saturating_add(1);
                let next_wb_rev = current_wb.workbook_rev.saturating_add(1);

                tx.execute(
                    "UPDATE tabs
                     SET source_text = ?1, tab_rev = ?2, eval_rev = ?3,
                         last_written_sha256 = ?4, sync_state = 'synced', updated_at_ms = ?5
                     WHERE wb_id = ?6 AND tab_id = ?7",
                    params![
                        disk_text,
                        i64::try_from(next_tab_rev).unwrap_or(i64::MAX),
                        i64::try_from(next_eval_rev).unwrap_or(i64::MAX),
                        disk_sha,
                        ts_i64,
                        wb_id.as_str(),
                        tab_id.as_str(),
                    ],
                )
                .map_err(|err| StoreError::Backend(err.to_string()))?;

                tx.execute(
                    "UPDATE workbooks SET workbook_rev = ?1, updated_at_ms = ?2 WHERE wb_id = ?3",
                    params![
                        i64::try_from(next_wb_rev).unwrap_or(i64::MAX),
                        ts_i64,
                        wb_id.as_str()
                    ],
                )
                .map_err(|err| StoreError::Backend(err.to_string()))?;

                tx.execute(
                    "INSERT INTO tab_revisions (wb_id, tab_id, rev, source_text, byte_len, created_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        wb_id.as_str(),
                        tab_id.as_str(),
                        i64::try_from(next_tab_rev).unwrap_or(i64::MAX),
                        disk_text,
                        byte_len_i64,
                        ts_i64,
                    ],
                )
                .map_err(|err| StoreError::Backend(err.to_string()))?;
                prune_sql_revisions(&tx, wb_id.as_str(), tab_id.as_str())?;

                tx.commit()
                    .map_err(|err| StoreError::Backend(err.to_string()))?;
                self.writes = self.writes.saturating_add(1);
                Ok(TabRecord {
                    source_text: disk_text,
                    tab_rev: next_tab_rev,
                    eval_rev: next_eval_rev,
                    last_written_sha256: disk_sha,
                    sync_state: "synced".to_owned(),
                    updated_at_ms: ts,
                    ..current_tab
                })
            }
        }
    }

    fn active_workbook_summary(&self) -> Result<Option<(WorkbookRecord, TabRecord)>, StoreError> {
        let Some(ref wb_id) = self.active_wb_id else {
            return Ok(None);
        };
        let Some(wb) = query_workbook_row(self.db.connection(), wb_id)? else {
            return Ok(None);
        };
        let Some(tab) = query_tab_row(self.db.connection(), &wb.wb_id, &wb.active_tab_id)? else {
            return Ok(None);
        };
        Ok(Some((wb, tab)))
    }

    fn write_count(&self) -> u64 {
        self.writes
    }
}
