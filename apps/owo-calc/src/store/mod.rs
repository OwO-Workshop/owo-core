//! Workbook storage seam (`WorkbookStore`, `TabBacking`, `SimWorkbookStore`, `HardenedWorkbookStore`).
//!
//! Enforces:
//! - Type-level delete/chmod firewall: managed mirror writes accept ONLY [`ManagedSlug`],
//!   making accidental mutation of [`TabBacking::LinkedRepo`] files a compile-time error.
//! - Canonical `HardenedDb` (`~/.owo/products/calc/calc.db`) with `0600` `O_NOFOLLOW` write-through
//!   `.mmd` mirrors under `~/.owo/products/calc/workbooks/<wb_id>/<slug>.mmd`.
//! - Bounded `tab_revisions` (`MAX_TAB_REVISIONS = 25` per tab, `MAX_TAB_REVISIONS_BYTES = 4 MiB`
//!   total) pruned in deterministic insertion order inside the committing transaction.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use owo_ctl::sqlite_fs::{ensure_dir_0700, write_atomic_0600};
use owo_sqlite::{DbOpenOptions, HardenedDb, Migration};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use thiserror::Error;

use crate::core::limits::{
    LimitError, MAX_TAB_REVISIONS, MAX_TAB_REVISIONS_BYTES, validate_tab_source,
};
use crate::sanitize::sanitize_single_line;

/// Default tab identifier created on first `calc.workbook_open`.
pub const DEFAULT_TAB_ID: &str = "main";

/// Default tab display title created on first `calc.workbook_open`.
pub const DEFAULT_TAB_TITLE: &str = "Sheet 1";

/// Schema v1 migration for `~/.owo/products/calc/calc.db` (aligned with Wave 2 `#713`).
const CALC_MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "calc_initial_schema",
    sql: "\
CREATE TABLE IF NOT EXISTS workbooks (
    wb_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    workbook_rev INTEGER NOT NULL DEFAULT 0,
    active_tab_id TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS tabs (
    wb_id TEXT NOT NULL,
    tab_id TEXT NOT NULL,
    title TEXT NOT NULL,
    slug TEXT NOT NULL,
    sort_order INTEGER NOT NULL DEFAULT 0,
    backing_kind TEXT NOT NULL,
    linked_path TEXT,
    source_text TEXT NOT NULL,
    tab_rev INTEGER NOT NULL DEFAULT 0,
    eval_rev INTEGER NOT NULL DEFAULT 0,
    last_written_sha256 TEXT NOT NULL,
    sync_state TEXT NOT NULL DEFAULT 'synced',
    tombstoned_at_ms INTEGER,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (wb_id, tab_id),
    FOREIGN KEY (wb_id) REFERENCES workbooks(wb_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS tab_revisions (
    wb_id TEXT NOT NULL,
    tab_id TEXT NOT NULL,
    rev INTEGER NOT NULL,
    source_text TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (wb_id, tab_id, rev),
    FOREIGN KEY (wb_id, tab_id) REFERENCES tabs(wb_id, tab_id) ON DELETE CASCADE
);
",
}];

fn validate_slug_like(raw: &str) -> Result<(), StoreError> {
    if raw.is_empty() || raw.len() > 64 {
        return Err(StoreError::InvalidIdentifier);
    }
    let bytes = raw.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(StoreError::InvalidIdentifier);
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(StoreError::InvalidIdentifier);
    }
    Ok(())
}

/// Validated workbook identifier (`[a-z0-9][a-z0-9_-]{0,63}`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkbookId(String);

impl WorkbookId {
    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        validate_slug_like(raw)?;
        Ok(Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated tab identifier (`[a-z0-9][a-z0-9_-]{0,63}`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TabId(String);

impl TabId {
    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        validate_slug_like(raw)?;
        Ok(Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated managed tab mirror filename slug (`<slug>.mmd`).
///
/// Mirror filesystem helpers accept ONLY `&ManagedSlug` (never [`TabBacking`] or
/// [`ValidatedRepoPath`]) so linked user repo files cannot be unlinked or chmod'd.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ManagedSlug(String);

impl ManagedSlug {
    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        validate_slug_like(raw)?;
        Ok(Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated external repo `.mmd` / `.math.md` path (extended by Wave 2 `#713` TCC/secret-path gate).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ValidatedRepoPath(PathBuf);

impl ValidatedRepoPath {
    pub fn parse(path: &Path) -> Result<Self, StoreError> {
        if !path.is_absolute() {
            return Err(StoreError::InvalidPath("linked repo path must be absolute"));
        }
        for comp in path.components() {
            if matches!(comp, Component::ParentDir) {
                return Err(StoreError::InvalidPath(
                    "linked repo path must not contain '..'",
                ));
            }
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err(StoreError::InvalidPath(
                "linked repo path missing valid UTF-8 filename",
            ));
        };
        if !(file_name.ends_with(".mmd") || file_name.ends_with(".math.md")) {
            return Err(StoreError::InvalidPath(
                "linked repo path must end with .mmd or .math.md",
            ));
        }
        Ok(Self(path.to_path_buf()))
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Type-level delete/chmod firewall distinguishing managed mirrors from linked repo files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabBacking {
    Managed(ManagedSlug),
    LinkedRepo(ValidatedRepoPath),
}

/// Persisted workbook metadata record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkbookRecord {
    pub wb_id: String,
    pub title: String,
    pub workbook_rev: u64,
    pub active_tab_id: String,
    pub tab_count: usize,
    pub updated_at_ms: u64,
}

/// Persisted tab record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabRecord {
    pub wb_id: String,
    pub tab_id: String,
    pub title: String,
    pub backing: TabBacking,
    pub source_text: String,
    pub tab_rev: u64,
    pub eval_rev: u64,
    pub last_written_sha256: String,
    pub sync_state: String,
    pub updated_at_ms: u64,
}

/// Outcome of [`WorkbookStore::open_or_create_workbook`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkbookOpenOutcome {
    pub workbook: WorkbookRecord,
    pub active_tab: TabRecord,
    pub created: bool,
}

/// Outcome of [`WorkbookStore::edit_tab_cas`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabEditOutcome {
    pub tab: TabRecord,
    pub workbook_rev: u64,
}

/// Typed storage errors (never echo unbounded caller strings).
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("invalid identifier: expected [a-z0-9][a-z0-9_-]{{0,63}}")]
    InvalidIdentifier,

    #[error("invalid path: {0}")]
    InvalidPath(&'static str),

    #[error(transparent)]
    Limit(#[from] LimitError),

    #[error("workbook '{0}' not found")]
    WorkbookNotFound(String),

    #[error("tab '{wb_id}/{tab_id}' not found")]
    TabNotFound { wb_id: String, tab_id: String },

    #[error("CAS conflict: expected tab_rev {expected}, actual {actual}")]
    Conflict { expected: u64, actual: u64 },

    #[error("tab limit exceeded (max {max})")]
    TabLimitExceeded { max: usize },

    #[error("symlink refused at '{0}'")]
    SymlinkRefused(PathBuf),

    #[error("storage backend error: {0}")]
    Backend(String),
}

/// Storage abstraction implemented by [`SimWorkbookStore`] and [`HardenedWorkbookStore`].
pub trait WorkbookStore {
    fn open_or_create_workbook(
        &mut self,
        wb_id: &WorkbookId,
        title: Option<&str>,
    ) -> Result<WorkbookOpenOutcome, StoreError>;

    fn get_workbook(&self, wb_id: &WorkbookId) -> Result<Option<WorkbookRecord>, StoreError>;

    fn get_tab(&self, wb_id: &WorkbookId, tab_id: &TabId) -> Result<Option<TabRecord>, StoreError>;

    fn edit_tab_cas(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        new_text: &str,
        expected_tab_rev: u64,
    ) -> Result<TabEditOutcome, StoreError>;

    fn active_workbook_summary(&self) -> Result<Option<(WorkbookRecord, TabRecord)>, StoreError>;

    fn write_count(&self) -> u64;
}

/// Default `mathmd/1` source written for a brand-new tab.
#[must_use]
pub fn default_tab_source(title: &str) -> String {
    let clean = sanitize_single_line(title);
    let safe_title = if clean.trim().is_empty() {
        DEFAULT_TAB_TITLE.to_owned()
    } else {
        clean.replace('"', "'")
    };
    format!("---\nowo: mathmd/1\ntitle: \"{safe_title}\"\n---\n")
}

/// Resolves the canonical `~/.owo/products/calc` data directory (honoring `$OWO_HOME`).
pub fn default_calc_data_dir() -> Result<PathBuf, StoreError> {
    if let Some(owo_home) = std::env::var_os("OWO_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(owo_home).join("products").join("calc"));
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or(StoreError::InvalidPath("HOME environment variable is unset"))?;
    Ok(PathBuf::from(home)
        .join(".owo")
        .join("products")
        .join("calc"))
}

/// Computes the canonical mirror path `<workbooks_root>/<wb_id>/<slug>.mmd`.
#[must_use]
pub fn managed_mirror_path(
    workbooks_root: &Path,
    wb_id: &WorkbookId,
    slug: &ManagedSlug,
) -> PathBuf {
    workbooks_root
        .join(wb_id.as_str())
        .join(format!("{}.mmd", slug.as_str()))
}

/// Atomically writes a managed `.mmd` mirror at `0600` (`O_NOFOLLOW`, `0700` parent, `fsync`).
///
/// Accepts ONLY [`ManagedSlug`] so [`TabBacking::LinkedRepo`] paths cannot be passed here.
pub fn write_managed_mirror(
    workbooks_root: &Path,
    wb_id: &WorkbookId,
    slug: &ManagedSlug,
    bytes: &[u8],
) -> Result<PathBuf, StoreError> {
    ensure_dir_0700(workbooks_root).map_err(map_ctl_store_err)?;
    let wb_dir = workbooks_root.join(wb_id.as_str());
    ensure_dir_0700(&wb_dir).map_err(map_ctl_store_err)?;
    let dest = managed_mirror_path(workbooks_root, wb_id, slug);
    write_atomic_0600(&dest, bytes, "mmd").map_err(map_ctl_store_err)?;
    Ok(dest)
}

fn map_ctl_store_err(err: owo_ctl::CtlError) -> StoreError {
    match err {
        owo_ctl::CtlError::SymlinkRefused(path) => StoreError::SymlinkRefused(path),
        other => StoreError::Backend(other.to_string()),
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

// ---------------------------------------------------------------------------
// Deterministic In-Memory SimWorkbookStore
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct SimRevision {
    wb_id: String,
    tab_id: String,
    rev: u64,
    source_text: String,
    byte_len: usize,
    created_at_ms: u64,
}

/// 100% deterministic, zero-I/O in-memory [`WorkbookStore`] for Tier 1/3 simulation and testing.
#[derive(Debug, Clone, Default)]
pub struct SimWorkbookStore {
    workbooks: BTreeMap<String, WorkbookRecord>,
    tabs: BTreeMap<(String, String), TabRecord>,
    revisions: VecDeque<SimRevision>,
    active_wb_id: Option<String>,
    logical_clock_ms: u64,
    writes: u64,
}

impl SimWorkbookStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of historical revisions currently retained across all tabs.
    #[must_use]
    pub fn revision_count(&self) -> usize {
        self.revisions.len()
    }

    /// Total bytes retained across all historical revisions.
    #[must_use]
    pub fn revision_total_bytes(&self) -> usize {
        self.revisions.iter().map(|r| r.byte_len).sum()
    }

    fn tick(&mut self) -> u64 {
        self.logical_clock_ms = self.logical_clock_ms.saturating_add(1);
        self.logical_clock_ms
    }

    fn prune_revisions(&mut self, wb_id: &str, tab_id: &str) {
        let mut tab_count = self
            .revisions
            .iter()
            .filter(|r| r.wb_id == wb_id && r.tab_id == tab_id)
            .count();
        while tab_count > MAX_TAB_REVISIONS {
            if let Some(pos) = self
                .revisions
                .iter()
                .position(|r| r.wb_id == wb_id && r.tab_id == tab_id)
            {
                let _ = self.revisions.remove(pos);
                tab_count -= 1;
            } else {
                break;
            }
        }
        while self.revision_total_bytes() > MAX_TAB_REVISIONS_BYTES {
            if self.revisions.pop_front().is_none() {
                break;
            }
        }
    }
}

impl WorkbookStore for SimWorkbookStore {
    fn open_or_create_workbook(
        &mut self,
        wb_id: &WorkbookId,
        title: Option<&str>,
    ) -> Result<WorkbookOpenOutcome, StoreError> {
        if let Some(wb) = self.workbooks.get(wb_id.as_str()).cloned() {
            let tab = self
                .tabs
                .get(&(wb.wb_id.clone(), wb.active_tab_id.clone()))
                .cloned()
                .ok_or_else(|| StoreError::TabNotFound {
                    wb_id: wb.wb_id.clone(),
                    tab_id: wb.active_tab_id.clone(),
                })?;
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
        let ts = self.tick();
        let tab_id = TabId::parse(DEFAULT_TAB_ID)?;
        let slug = ManagedSlug::parse(DEFAULT_TAB_ID)?;
        let source_text = default_tab_source(DEFAULT_TAB_TITLE);
        let sha256 = owo_ctl::sha256_hex(source_text.as_bytes());

        let wb = WorkbookRecord {
            wb_id: wb_id.as_str().to_owned(),
            title: wb_title,
            workbook_rev: 0,
            active_tab_id: tab_id.as_str().to_owned(),
            tab_count: 1,
            updated_at_ms: ts,
        };
        let tab = TabRecord {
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

        self.workbooks.insert(wb.wb_id.clone(), wb.clone());
        self.tabs
            .insert((tab.wb_id.clone(), tab.tab_id.clone()), tab.clone());
        self.active_wb_id = Some(wb.wb_id.clone());
        self.writes = self.writes.saturating_add(1);

        Ok(WorkbookOpenOutcome {
            workbook: wb,
            active_tab: tab,
            created: true,
        })
    }

    fn get_workbook(&self, wb_id: &WorkbookId) -> Result<Option<WorkbookRecord>, StoreError> {
        Ok(self.workbooks.get(wb_id.as_str()).cloned())
    }

    fn get_tab(&self, wb_id: &WorkbookId, tab_id: &TabId) -> Result<Option<TabRecord>, StoreError> {
        Ok(self
            .tabs
            .get(&(wb_id.as_str().to_owned(), tab_id.as_str().to_owned()))
            .cloned())
    }

    fn edit_tab_cas(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        new_text: &str,
        expected_tab_rev: u64,
    ) -> Result<TabEditOutcome, StoreError> {
        let _ = validate_tab_source(new_text)?;
        let key = (wb_id.as_str().to_owned(), tab_id.as_str().to_owned());
        let existing_rev = self
            .tabs
            .get(&key)
            .ok_or_else(|| StoreError::TabNotFound {
                wb_id: wb_id.as_str().to_owned(),
                tab_id: tab_id.as_str().to_owned(),
            })?
            .tab_rev;
        if existing_rev != expected_tab_rev {
            return Err(StoreError::Conflict {
                expected: expected_tab_rev,
                actual: existing_rev,
            });
        }

        let ts = self.tick();
        let sha256 = owo_ctl::sha256_hex(new_text.as_bytes());
        let next_tab_rev = existing_rev.saturating_add(1);

        let updated_tab = {
            let tab = self
                .tabs
                .get_mut(&key)
                .ok_or_else(|| StoreError::TabNotFound {
                    wb_id: wb_id.as_str().to_owned(),
                    tab_id: tab_id.as_str().to_owned(),
                })?;
            tab.source_text = new_text.to_owned();
            tab.tab_rev = next_tab_rev;
            tab.eval_rev = tab.eval_rev.saturating_add(1);
            tab.last_written_sha256 = sha256;
            tab.updated_at_ms = ts;
            tab.clone()
        };

        let next_wb_rev = {
            let wb = self
                .workbooks
                .get_mut(wb_id.as_str())
                .ok_or_else(|| StoreError::WorkbookNotFound(wb_id.as_str().to_owned()))?;
            wb.workbook_rev = wb.workbook_rev.saturating_add(1);
            wb.active_tab_id = tab_id.as_str().to_owned();
            wb.updated_at_ms = ts;
            wb.workbook_rev
        };

        self.revisions.push_back(SimRevision {
            wb_id: wb_id.as_str().to_owned(),
            tab_id: tab_id.as_str().to_owned(),
            rev: next_tab_rev,
            source_text: new_text.to_owned(),
            byte_len: new_text.len(),
            created_at_ms: ts,
        });
        self.prune_revisions(wb_id.as_str(), tab_id.as_str());
        self.active_wb_id = Some(wb_id.as_str().to_owned());
        self.writes = self.writes.saturating_add(1);

        Ok(TabEditOutcome {
            tab: updated_tab,
            workbook_rev: next_wb_rev,
        })
    }

    fn active_workbook_summary(&self) -> Result<Option<(WorkbookRecord, TabRecord)>, StoreError> {
        let Some(ref wb_id) = self.active_wb_id else {
            return Ok(None);
        };
        let Some(wb) = self.workbooks.get(wb_id).cloned() else {
            return Ok(None);
        };
        let Some(tab) = self
            .tabs
            .get(&(wb.wb_id.clone(), wb.active_tab_id.clone()))
            .cloned()
        else {
            return Ok(None);
        };
        Ok(Some((wb, tab)))
    }

    fn write_count(&self) -> u64 {
        self.writes
    }
}

// ---------------------------------------------------------------------------
// HardenedDb + Write-Through 0600 O_NOFOLLOW .mmd Mirror Store
// ---------------------------------------------------------------------------

/// Durable SQLite (`HardenedDb`) store with write-through `0600` `O_NOFOLLOW` `.mmd` mirrors.
pub struct HardenedWorkbookStore {
    db: HardenedDb,
    workbooks_dir: PathBuf,
    active_wb_id: Option<String>,
    writes: u64,
}

impl HardenedWorkbookStore {
    /// Opens `<root_dir>/calc.db` via [`HardenedDb`] and prepares `<root_dir>/workbooks/` at `0700`.
    pub fn open(root_dir: &Path) -> Result<Self, StoreError> {
        ensure_dir_0700(root_dir).map_err(map_ctl_store_err)?;
        let workbooks_dir = root_dir.join("workbooks");
        ensure_dir_0700(&workbooks_dir).map_err(map_ctl_store_err)?;
        let db_path = root_dir.join("calc.db");
        let mut db = HardenedDb::open(&db_path, DbOpenOptions::primary())
            .map_err(|err| StoreError::Backend(err.to_string()))?;
        let _outcome = db
            .apply_migrations(CALC_MIGRATIONS)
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

fn query_workbook_row(
    conn: &rusqlite::Connection,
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
    // Re-validate persisted IDs at the DB read trust boundary.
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
    conn: &rusqlite::Connection,
    wb_id: &str,
    tab_id: &str,
) -> Result<Option<TabRecord>, StoreError> {
    let row_opt = conn
        .query_row(
            "SELECT wb_id, tab_id, title, slug, backing_kind, linked_path, source_text,
                    tab_rev, eval_rev, last_written_sha256, sync_state, updated_at_ms
             FROM tabs
             WHERE wb_id = ?1 AND tab_id = ?2 AND tombstoned_at_ms IS NULL",
            params![wb_id, tab_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, i64>(11)?,
                ))
            },
        )
        .optional()
        .map_err(|err| StoreError::Backend(err.to_string()))?;

    let Some((
        wb,
        tab,
        title,
        slug,
        backing_kind,
        linked_path,
        source_text,
        tab_rev,
        eval_rev,
        last_written_sha256,
        sync_state,
        updated_at_ms,
    )) = row_opt
    else {
        return Ok(None);
    };
    let valid_wb = WorkbookId::parse(&wb)?;
    let valid_tab = TabId::parse(&tab)?;
    let backing = decode_backing(&backing_kind, &slug, linked_path.as_deref())?;
    Ok(Some(TabRecord {
        wb_id: valid_wb.as_str().to_owned(),
        tab_id: valid_tab.as_str().to_owned(),
        title,
        backing,
        source_text,
        tab_rev: u64::try_from(tab_rev).unwrap_or(0),
        eval_rev: u64::try_from(eval_rev).unwrap_or(0),
        last_written_sha256,
        sync_state,
        updated_at_ms: u64::try_from(updated_at_ms).unwrap_or(0),
    }))
}

fn prune_sql_revisions(
    tx: &rusqlite::Transaction<'_>,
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

    let max_bytes = i64::try_from(MAX_TAB_REVISIONS_BYTES).unwrap_or(4 * 1024 * 1024);
    // Evict strictly by monotonic SQLite `rowid` (exact insertion order matching SimWorkbookStore,
    // immune to sub-millisecond collisions or wall-clock steps).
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

        // Write managed mirror BEFORE committing SQLite so symlink/perm faults roll back cleanly.
        let _mirror =
            write_managed_mirror(&workbooks_dir, wb_id, &slug, source_text.as_bytes())?;

        tx.commit()
            .map_err(|err| StoreError::Backend(err.to_string()))?;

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

        tx.execute(
            "UPDATE tabs
             SET source_text = ?1, tab_rev = ?2, eval_rev = ?3,
                 last_written_sha256 = ?4, sync_state = 'synced', updated_at_ms = ?5
             WHERE wb_id = ?6 AND tab_id = ?7",
            params![
                new_text,
                next_tab_rev_i64,
                next_eval_rev_i64,
                sha256,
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

        let managed_slug = if let TabBacking::Managed(ref slug) = current_tab.backing {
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

            // Write mirror BEFORE committing SQLite so symlink/permission faults roll back cleanly.
            let _mirror =
                write_managed_mirror(&workbooks_dir, wb_id, slug, new_text.as_bytes())?;
            Some(slug.clone())
        } else {
            None
        };

        if let Err(err) = tx.commit() {
            // Best-effort restore prior mirror bytes if SQLite commit fails after mirror rename.
            if let Some(ref slug) = managed_slug {
                let _ = write_managed_mirror(
                    &workbooks_dir,
                    wb_id,
                    slug,
                    current_tab.source_text.as_bytes(),
                );
            }
            return Err(StoreError::Backend(err.to_string()));
        }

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
