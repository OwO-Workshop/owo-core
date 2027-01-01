//! Workbook storage seam (`WorkbookStore`, `TabBacking`, `SimWorkbookStore`, `HardenedWorkbookStore`).
//!
//! Enforces:
//! - Type-level delete/chmod firewall (`backing.rs`): managed mirror filesystem helpers accept
//!   ONLY [`ManagedSlug`], making accidental mutation of [`TabBacking::LinkedRepo`] files a
//!   compile-time error.
//! - Canonical `HardenedDb` (`~/.owo/products/calc/calc.db`) with `0600` `O_NOFOLLOW` write-through
//!   `.mmd` mirrors and boot/`owo restore` reconciliation (`hardened.rs`).
//! - Bounded `tab_revisions` (`MAX_TAB_REVISIONS = 25` per tab, `MAX_TAB_REVISIONS_BYTES = 4 MiB`
//!   total) pruned in deterministic insertion order inside the committing transaction.
//! - Zero-`unsafe` `kqueue EVFILT_VNODE` watcher for `LinkedRepo` tabs (`watcher.rs`).

pub mod backing;
pub mod hardened;
pub mod watcher;

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use thiserror::Error;

use crate::core::limits::{
    LimitError, MAX_TAB_REVISIONS, MAX_TAB_REVISIONS_BYTES, validate_tab_source,
};
use crate::sanitize::sanitize_single_line;

pub use backing::{
    ManagedSlug, TabBacking, TabId, ValidatedRepoPath, WorkbookId, chmod_managed_mirror_0600,
    is_denied_secret_or_system_path, managed_mirror_path, rename_managed_mirror,
    unlink_managed_mirror, write_managed_mirror,
};
pub use hardened::{HardenedWorkbookStore, IdempotencyWrite, PersistedIdempotencyRecord};
pub use watcher::{LinkedRepoSnapshot, LinkedRepoWatchUpdate, LinkedRepoWatcher};

/// Default tab identifier created on first `calc.workbook_open`.
pub const DEFAULT_TAB_ID: &str = "main";

/// Default tab display title created on first `calc.workbook_open`.
pub const DEFAULT_TAB_TITLE: &str = "Sheet 1";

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

/// Explicit resolution strategy for a managed tab in `sync_state = "disk_diverged"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DivergenceResolution {
    /// Promote the externally edited on-disk `.mmd` mirror into `calc.db` as a new revision.
    AcceptDisk,
    /// Rehydrate the on-disk `.mmd` mirror atomically at `0600` from canonical `calc.db` bytes.
    KeepDb,
}

/// Summary returned by [`WorkbookStore::reconcile_mirrors`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Managed mirrors rehydrated atomically from `calc.db` (missing, stale clean, or mode fix).
    pub rehydrated: usize,
    /// Managed mirrors already matching `calc.db` at `0600`.
    pub already_synced: usize,
    /// Managed mirrors whose on-disk SHA-256 differed from `last_written_sha256` (`disk_diverged`).
    pub diverged: usize,
    /// Managed mirror paths refused because a symlink was found (`O_NOFOLLOW`).
    pub symlinks_refused: usize,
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
    /// Opens an existing workbook or creates it with its default tab.
    fn open_or_create_workbook(
        &mut self,
        wb_id: &WorkbookId,
        title: Option<&str>,
    ) -> Result<WorkbookOpenOutcome, StoreError>;

    /// Reads workbook metadata by identifier.
    fn get_workbook(&self, wb_id: &WorkbookId) -> Result<Option<WorkbookRecord>, StoreError>;

    /// Reads a tab record by `(wb_id, tab_id)`.
    fn get_tab(&self, wb_id: &WorkbookId, tab_id: &TabId) -> Result<Option<TabRecord>, StoreError>;

    /// Commits a CAS-checked edit to a managed tab (`expected_tab_rev` must match).
    fn edit_tab_cas(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        new_text: &str,
        expected_tab_rev: u64,
    ) -> Result<TabEditOutcome, StoreError>;

    /// Reconciles managed `.mmd` mirrors against `calc.db` on boot or after `owo restore`.
    fn reconcile_mirrors(&mut self) -> Result<ReconcileReport, StoreError>;

    /// Explicitly resolves a `disk_diverged` managed tab via [`DivergenceResolution`].
    fn resolve_divergence(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        resolution: DivergenceResolution,
    ) -> Result<TabRecord, StoreError>;

    /// Returns the currently active workbook and active tab summary, if any.
    fn active_workbook_summary(&self) -> Result<Option<(WorkbookRecord, TabRecord)>, StoreError>;

    /// Total committed storage writes observed by this store instance.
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

pub(crate) fn map_ctl_store_err(err: owo_ctl::CtlError) -> StoreError {
    match err {
        owo_ctl::CtlError::SymlinkRefused(path) => StoreError::SymlinkRefused(path),
        other => StoreError::Backend(other.to_string()),
    }
}

pub(crate) fn now_unix_ms() -> u64 {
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
    sim_mirrors: BTreeMap<(String, String), String>,
    revisions: VecDeque<SimRevision>,
    active_wb_id: Option<String>,
    logical_clock_ms: u64,
    writes: u64,
}

impl SimWorkbookStore {
    /// Creates an empty deterministic simulation workbook store.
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

    /// Simulates an external on-disk mirror edit (or deletion when `None`) for deterministic tests.
    pub fn set_simulated_mirror(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        disk_text: Option<&str>,
    ) {
        let key = (wb_id.as_str().to_owned(), tab_id.as_str().to_owned());
        match disk_text {
            Some(text) => {
                self.sim_mirrors.insert(key, text.to_owned());
            }
            None => {
                self.sim_mirrors.remove(&key);
            }
        }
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
            source_text: source_text.clone(),
            tab_rev: 0,
            eval_rev: 0,
            last_written_sha256: sha256,
            sync_state: "synced".to_owned(),
            updated_at_ms: ts,
        };

        let key = (tab.wb_id.clone(), tab.tab_id.clone());
        self.workbooks.insert(wb.wb_id.clone(), wb.clone());
        self.tabs.insert(key.clone(), tab.clone());
        self.sim_mirrors.insert(key, source_text);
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
        let existing = self
            .tabs
            .get(&key)
            .ok_or_else(|| StoreError::TabNotFound {
                wb_id: wb_id.as_str().to_owned(),
                tab_id: tab_id.as_str().to_owned(),
            })?;
        if !matches!(existing.backing, TabBacking::Managed(_)) {
            return Err(StoreError::InvalidPath(
                "LinkedRepo tabs are disk-canonical and cannot be edited through calc.db",
            ));
        }
        if existing.sync_state == "disk_diverged" {
            return Err(StoreError::Backend(
                "managed mirror is disk_diverged; resolve via accept_disk or keep_db first"
                    .to_owned(),
            ));
        }
        let existing_rev = existing.tab_rev;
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
            tab.sync_state = "synced".to_owned();
            tab.updated_at_ms = ts;
            tab.clone()
        };
        self.sim_mirrors.insert(key, new_text.to_owned());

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

    fn reconcile_mirrors(&mut self) -> Result<ReconcileReport, StoreError> {
        let mut report = ReconcileReport::default();
        for (key, tab) in &mut self.tabs {
            if !matches!(tab.backing, TabBacking::Managed(_)) {
                continue;
            }
            let db_sha = owo_ctl::sha256_hex(tab.source_text.as_bytes());
            match self.sim_mirrors.get(key) {
                None => {
                    self.sim_mirrors.insert(key.clone(), tab.source_text.clone());
                    tab.last_written_sha256 = db_sha;
                    tab.sync_state = "synced".to_owned();
                    report.rehydrated = report.rehydrated.saturating_add(1);
                    self.writes = self.writes.saturating_add(1);
                }
                Some(disk) => {
                    let disk_sha = owo_ctl::sha256_hex(disk.as_bytes());
                    if disk_sha == tab.last_written_sha256 {
                        if disk_sha != db_sha {
                            self.sim_mirrors.insert(key.clone(), tab.source_text.clone());
                            tab.last_written_sha256 = db_sha;
                            report.rehydrated = report.rehydrated.saturating_add(1);
                            self.writes = self.writes.saturating_add(1);
                        } else {
                            report.already_synced = report.already_synced.saturating_add(1);
                        }
                        tab.sync_state = "synced".to_owned();
                    } else if disk_sha == db_sha {
                        tab.last_written_sha256 = db_sha;
                        tab.sync_state = "synced".to_owned();
                        report.already_synced = report.already_synced.saturating_add(1);
                    } else {
                        tab.sync_state = "disk_diverged".to_owned();
                        report.diverged = report.diverged.saturating_add(1);
                    }
                }
            }
        }
        Ok(report)
    }

    fn resolve_divergence(
        &mut self,
        wb_id: &WorkbookId,
        tab_id: &TabId,
        resolution: DivergenceResolution,
    ) -> Result<TabRecord, StoreError> {
        let key = (wb_id.as_str().to_owned(), tab_id.as_str().to_owned());
        let ts = self.tick();
        match resolution {
            DivergenceResolution::KeepDb => {
                let tab = self
                    .tabs
                    .get_mut(&key)
                    .ok_or_else(|| StoreError::TabNotFound {
                        wb_id: wb_id.as_str().to_owned(),
                        tab_id: tab_id.as_str().to_owned(),
                    })?;
                if !matches!(tab.backing, TabBacking::Managed(_)) {
                    return Err(StoreError::InvalidPath(
                        "divergence resolution applies only to Managed tabs",
                    ));
                }
                let db_sha = owo_ctl::sha256_hex(tab.source_text.as_bytes());
                self.sim_mirrors.insert(key, tab.source_text.clone());
                tab.last_written_sha256 = db_sha;
                tab.sync_state = "synced".to_owned();
                tab.updated_at_ms = ts;
                self.writes = self.writes.saturating_add(1);
                Ok(tab.clone())
            }
            DivergenceResolution::AcceptDisk => {
                let disk_text = self
                    .sim_mirrors
                    .get(&key)
                    .cloned()
                    .ok_or(StoreError::InvalidPath("managed mirror is absent"))?;
                let _ = validate_tab_source(&disk_text)?;
                let disk_sha = owo_ctl::sha256_hex(disk_text.as_bytes());
                if let Some(existing) = self.tabs.get(&key) {
                    if !matches!(existing.backing, TabBacking::Managed(_)) {
                        return Err(StoreError::InvalidPath(
                            "divergence resolution applies only to Managed tabs",
                        ));
                    }
                    if existing.sync_state == "synced" && existing.source_text == disk_text {
                        return Ok(existing.clone());
                    }
                }
                let (next_rev, out_tab) = {
                    let tab = self
                        .tabs
                        .get_mut(&key)
                        .ok_or_else(|| StoreError::TabNotFound {
                            wb_id: wb_id.as_str().to_owned(),
                            tab_id: tab_id.as_str().to_owned(),
                        })?;
                    if !matches!(tab.backing, TabBacking::Managed(_)) {
                        return Err(StoreError::InvalidPath(
                            "divergence resolution applies only to Managed tabs",
                        ));
                    }
                    tab.source_text = disk_text.clone();
                    tab.tab_rev = tab.tab_rev.saturating_add(1);
                    tab.eval_rev = tab.eval_rev.saturating_add(1);
                    tab.last_written_sha256 = disk_sha;
                    tab.sync_state = "synced".to_owned();
                    tab.updated_at_ms = ts;
                    (tab.tab_rev, tab.clone())
                };
                if let Some(wb) = self.workbooks.get_mut(wb_id.as_str()) {
                    wb.workbook_rev = wb.workbook_rev.saturating_add(1);
                    wb.updated_at_ms = ts;
                }
                self.revisions.push_back(SimRevision {
                    wb_id: wb_id.as_str().to_owned(),
                    tab_id: tab_id.as_str().to_owned(),
                    rev: next_rev,
                    source_text: disk_text.clone(),
                    byte_len: disk_text.len(),
                    created_at_ms: ts,
                });
                self.prune_revisions(wb_id.as_str(), tab_id.as_str());
                self.writes = self.writes.saturating_add(1);
                Ok(out_tab)
            }
        }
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
