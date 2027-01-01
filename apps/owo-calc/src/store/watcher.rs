//! Zero-`unsafe` `LinkedRepo` file watcher backed by `owo_ctl::io_poll::DirWatcher`
//! (`kqueue EVFILT_VNODE` on file + parent directory).
//!
//! Handles in-place writes (`NOTE_WRITE`), automatically re-arms on atomic temp-rename saves
//! (`vim`, VS Code, `git checkout`), enforces `TccScopeGate` BEFORE any filesystem syscall (and
//! latches `EPERM`), and re-validates `O_NOFOLLOW`, `repo_root` confinement, `RULE-036` secret
//! paths, and `64 KiB` / `512`-line caps on every reload.

use std::path::{Path, PathBuf};
use std::time::Duration;

use owo_ctl::io_poll::{DirWatcher, VnodeEvent};
use owo_ctl::{CtlError, TccGateDecision, TccScopeGate};

use crate::store::backing::{ValidatedRepoPath, map_tcc_or_io_err};
use crate::store::{StoreError, map_ctl_store_err};

/// Reloaded snapshot of a watched `LinkedRepo` `.mmd` / `.math.md` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedRepoSnapshot {
    /// Bounded, UTF-8 validated file source text (`<= MAX_TAB_BYTES`, `<= MAX_TAB_LINES`).
    pub source_text: String,
    /// Lowercase hex SHA-256 digest of `source_text`.
    pub sha256: String,
    /// Tracked `(st_dev, st_ino)` identity of the file after re-arm, if available.
    pub inode: Option<(u64, u64)>,
    /// `true` when the reload followed an inode replacement (atomic rename or delete+recreate).
    pub replaced: bool,
}

/// Event yielded by [`LinkedRepoWatcher::poll_reload`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkedRepoWatchUpdate {
    /// File was modified in place or atomically replaced and reloaded cleanly.
    Reloaded(LinkedRepoSnapshot),
    /// File was deleted from disk; parent directory remains watched for recreation.
    Deleted,
}

/// Watches one validated `LinkedRepo` `.mmd` / `.math.md` file via `owo_ctl::io_poll::DirWatcher`.
pub struct LinkedRepoWatcher {
    repo_root: PathBuf,
    validated_path: ValidatedRepoPath,
    inner: DirWatcher,
}

impl LinkedRepoWatcher {
    /// Validates `file_path` inside `repo_root`, arms the `kqueue` file+parent watcher BEFORE
    /// reading so zero edits between arm and initial read are missed, and returns the watcher
    /// alongside the initial [`LinkedRepoSnapshot`].
    pub fn new(
        repo_root: &Path,
        file_path: &Path,
        tcc_gate: &mut TccScopeGate,
    ) -> Result<(Self, LinkedRepoSnapshot), StoreError> {
        let validated_path =
            ValidatedRepoPath::validate_existing_in_repo(file_path, repo_root, tcc_gate)?;
        let inner = DirWatcher::watch_file(validated_path.as_path()).map_err(|err| match err {
            CtlError::SymlinkRefused(p) => StoreError::SymlinkRefused(p),
            CtlError::Io { ref source, .. } => {
                map_tcc_or_io_err(validated_path.as_path(), source, tcc_gate)
            }
            other => map_ctl_store_err(other),
        })?;
        let (validated_path, source_text) = ValidatedRepoPath::validate_and_read_in_repo(
            validated_path.as_path(),
            repo_root,
            tcc_gate,
        )?;
        let sha256 = owo_ctl::sha256_hex(source_text.as_bytes());
        let inode = inner.watched_inode();
        let watcher = Self {
            repo_root: repo_root.to_path_buf(),
            validated_path,
            inner,
        };
        let snapshot = LinkedRepoSnapshot {
            source_text,
            sha256,
            inode,
            replaced: false,
        };
        Ok((watcher, snapshot))
    }

    /// Waits up to `timeout` for a vnode event on the watched file or its parent directory,
    /// checking `tcc_gate` BEFORE touching the filesystem, automatically re-arming across atomic
    /// inode replacements, and re-validating all security invariants before returning reloaded bytes.
    pub fn poll_reload(
        &mut self,
        timeout: Duration,
        tcc_gate: &mut TccScopeGate,
    ) -> Result<Option<LinkedRepoWatchUpdate>, StoreError> {
        if let TccGateDecision::Paused { .. } = tcc_gate.gate_path(self.validated_path.as_path()) {
            return Err(StoreError::InvalidPath(
                "linked repo path blocked by TccScopeGate",
            ));
        }
        if let TccGateDecision::Paused { .. } = tcc_gate.gate_path(&self.repo_root) {
            return Err(StoreError::InvalidPath(
                "linked repo root blocked by TccScopeGate",
            ));
        }

        let event = match self.inner.wait_file_event(timeout) {
            Ok(Some(ev)) => ev,
            Ok(None) => return Ok(None),
            Err(CtlError::SymlinkRefused(path)) => return Err(StoreError::SymlinkRefused(path)),
            Err(CtlError::Io { ref source, .. }) => {
                return Err(map_tcc_or_io_err(
                    self.validated_path.as_path(),
                    source,
                    tcc_gate,
                ));
            }
            Err(other) => return Err(map_ctl_store_err(other)),
        };

        match event {
            VnodeEvent::Deleted => Ok(Some(LinkedRepoWatchUpdate::Deleted)),
            VnodeEvent::Modified | VnodeEvent::Replaced => {
                let (validated, source_text) = ValidatedRepoPath::validate_and_read_in_repo(
                    self.validated_path.as_path(),
                    &self.repo_root,
                    tcc_gate,
                )?;
                self.validated_path = validated;
                let sha256 = owo_ctl::sha256_hex(source_text.as_bytes());
                Ok(Some(LinkedRepoWatchUpdate::Reloaded(LinkedRepoSnapshot {
                    source_text,
                    sha256,
                    inode: self.inner.watched_inode(),
                    replaced: event == VnodeEvent::Replaced,
                })))
            }
        }
    }

    /// Returns the currently tracked `(dev, ino)` identity of the watched file, if armed.
    #[must_use]
    pub fn watched_inode(&self) -> Option<(u64, u64)> {
        self.inner.watched_inode()
    }

    /// Returns the validated path being watched.
    #[must_use]
    pub fn path(&self) -> &ValidatedRepoPath {
        &self.validated_path
    }
}
