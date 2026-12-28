// SPDX-License-Identifier: Apache-2.0

//! Deep stateful [`CaptureCoordinator`] owning the full zero-TCC screenshot lifecycle:
//! upfront external `--out` validation, jailed `0600` staging inside
//! `${OWO_HOME}/global/captures/`, bounded bridge dispatch & callback reconciliation
//! (including `out_path` and `sha256` verification), strict PNG validation
//! (`O_NOFOLLOW | O_NONBLOCK`, magic, `IHDR` `1..=4096`, `IDAT`, `IEND`, chunk CRC-32,
//! `<= 16 MiB`), atomic `0600` promotion to approved caller destinations, and single-owner
//! captures-directory hygiene inspection for `--doctor`.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::future::Future;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use owo_ctl::CaptureResult;
use serde_json::Map;
use tokio::sync::oneshot;

use crate::error::OsrsError;
use crate::launcher::validate_path_syntax;
use crate::state::now_unix_ms;

/// Standard 8-byte PNG signature (`\x89PNG\r\n\x1a\n`).
pub const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

/// Maximum allowed screenshot PNG dimension (`1..=4096`).
pub const MAX_PNG_DIM: u32 = 4_096;

/// Maximum allowed screenshot PNG file size (`16 MiB`).
pub const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;

/// Default timeout awaiting `bridge_screenshot_ready` from the RuneLite plugin.
pub const DEFAULT_CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(1);
static CAPTURE_REQ_SEQ: AtomicU64 = AtomicU64::new(1);

/// Validated PNG metadata extracted from a capture artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPng {
    pub width: u32,
    pub height: u32,
    pub sha256: String,
}

/// Health classification returned by [`inspect_captures_dir`] for `owo-osrsd --doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapturesDirHealth {
    /// Captures directory is `0700` (or does not exist yet with clean ancestors).
    Ok { detail: String },
    /// Captures directory exists with non-world-writable mode other than `0700`.
    Warn { detail: String },
    /// Captures directory or an ancestor (`owo_home`, `global`) violates security policy.
    Fail { detail: String },
}

/// Bridge callback payload delivered when RuneLite finishes or fails a screenshot request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeScreenshotReady {
    pub request_id: String,
    pub ok: bool,
    pub out_path: Option<String>,
    pub sha256: Option<String>,
    pub error: Option<String>,
}

/// Narrow port used by [`CaptureCoordinator`] to dispatch `osrs.cmd.screenshot` to the active
/// RuneLite bridge (or an in-memory jailed test double).
pub trait CaptureBridgePort {
    /// Emits `osrs.cmd.screenshot` for `request_id` pointing strictly at `staged_path` inside
    /// `${OWO_HOME}/global/captures/`.
    fn send_screenshot_command(
        &self,
        request_id: &str,
        staged_path: &Path,
    ) -> impl Future<Output = Result<(), OsrsError>> + Send;
}

#[derive(Debug)]
enum BridgeScreenshotOutcome {
    Ready { sha256: Option<String> },
    BridgeFailed(String),
    PathMismatch { reported: String },
}

struct PendingCapture {
    staged_path: PathBuf,
    tx: oneshot::Sender<BridgeScreenshotOutcome>,
}

struct PendingCaptureGuard {
    map: Arc<Mutex<HashMap<String, PendingCapture>>>,
    request_id: String,
}

impl Drop for PendingCaptureGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            let _ = guard.remove(&self.request_id);
        }
    }
}

/// RAII cleanup guard for a per-request staged file inside `${OWO_HOME}/global/captures/`.
/// Never touches any caller-supplied external `--out` destination.
struct StagedFileGuard {
    path: Option<PathBuf>,
}

impl StagedFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for StagedFileGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            remove_regular_file_best_effort(p);
        }
    }
}

/// Stateful owner of the entire OSRS screenshot pipeline:
/// upfront external `--out` validation -> jailed staging inside `global/captures/` ->
/// bridge command dispatch -> bounded callback reconciliation -> PNG + SHA-256 validation ->
/// atomic `0600` promotion.
pub struct CaptureCoordinator {
    pending: Arc<Mutex<HashMap<String, PendingCapture>>>,
    timeout: Duration,
}

impl Default for CaptureCoordinator {
    fn default() -> Self {
        Self::new(DEFAULT_CAPTURE_TIMEOUT)
    }
}

impl CaptureCoordinator {
    /// Creates a new [`CaptureCoordinator`] with the given per-capture wait timeout.
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            timeout,
        }
    }

    /// Cancels all in-flight captures immediately so callers wake up and clean up their staged files.
    pub fn cancel_all(&self) {
        if let Ok(mut map) = self.pending.lock() {
            map.clear();
        }
    }

    /// Returns the number of currently registered in-flight capture requests.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.lock().map(|map| map.len()).unwrap_or(0)
    }

    /// Runs a full zero-TCC screenshot capture through `bridge`.
    ///
    /// External `requested_out_path` destinations are validated upfront without mutation; the
    /// bridge always writes to a unique `0600` staged file strictly inside
    /// `${OWO_HOME}/global/captures/`, which is validated (PNG + optional bridge `sha256`) and
    /// then atomically promoted to `requested_out_path`.
    pub async fn capture<P: CaptureBridgePort>(
        &self,
        owo_home: PathBuf,
        requested_out_path: Option<String>,
        bridge_connected: bool,
        docked: bool,
        bridge: &P,
    ) -> Result<CaptureResult, OsrsError> {
        let requested_target = match requested_out_path {
            Some(ref raw) => Some(validate_requested_out_path(raw)?),
            None => None,
        };

        if !bridge_connected {
            return Err(OsrsError::Unavailable(
                "RuneLite bridge is not connected; launch OSRS before capturing".to_owned(),
            ));
        }

        let started = Instant::now();
        let target_for_stage = requested_target.clone();
        let staged_path = tokio::task::spawn_blocking(move || {
            allocate_staged_capture_path(&owo_home, target_for_stage.as_deref())
        })
        .await
        .map_err(|err| OsrsError::Internal(format!("capture staging task failed: {err}")))??;

        let mut staged_guard = StagedFileGuard::new(staged_path.clone());

        let seq = CAPTURE_REQ_SEQ.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("osrs-cap-{}-{seq}", now_unix_ms());
        let (tx, rx) = oneshot::channel();

        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| OsrsError::Internal("pending capture lock poisoned".to_owned()))?;
            map.insert(
                request_id.clone(),
                PendingCapture {
                    staged_path: staged_path.clone(),
                    tx,
                },
            );
        }
        let _pending_guard = PendingCaptureGuard {
            map: Arc::clone(&self.pending),
            request_id: request_id.clone(),
        };

        bridge
            .send_screenshot_command(&request_id, &staged_path)
            .await?;

        let outcome = match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => {
                return Err(OsrsError::Unavailable(
                    "capture cancelled before RuneLite bridge responded".to_owned(),
                ));
            }
            Err(_) => {
                return Err(OsrsError::Timeout(format!(
                    "timed out after {}ms waiting for RuneLite bridge screenshot '{request_id}'",
                    self.timeout.as_millis()
                )));
            }
        };

        let reported_sha256 = match outcome {
            BridgeScreenshotOutcome::Ready { sha256 } => sha256,
            BridgeScreenshotOutcome::BridgeFailed(msg) => return Err(OsrsError::Internal(msg)),
            BridgeScreenshotOutcome::PathMismatch { reported } => {
                return Err(OsrsError::InvalidParams(format!(
                    "bridge reported mismatched out_path '{reported}' for request '{request_id}'"
                )));
            }
        };

        let path_for_validate = staged_path.clone();
        let (validated, png_bytes) =
            tokio::task::spawn_blocking(move || read_and_validate_png_file(&path_for_validate))
                .await
                .map_err(|err| OsrsError::Internal(format!("PNG validation task failed: {err}")))??;

        if let Some(ref expected_sha) = reported_sha256
            && !expected_sha.eq_ignore_ascii_case(&validated.sha256)
        {
            return Err(OsrsError::Internal(format!(
                "bridge-reported sha256 '{expected_sha}' does not match validated PNG sha256 '{}'",
                validated.sha256
            )));
        }

        let final_path = requested_target
            .as_deref()
            .unwrap_or(staged_path.as_path());
        let mut result = build_capture_result(final_path, &validated, docked, 0)?;

        if let Some(target) = requested_target {
            let staged_for_promote = staged_path.clone();
            tokio::task::spawn_blocking(move || {
                promote_staged_png(&staged_for_promote, &target, &png_bytes)
            })
            .await
            .map_err(|err| OsrsError::Internal(format!("capture promote task failed: {err}")))??;
        }

        result.render_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        staged_guard.disarm();
        Ok(result)
    }

    /// Reconciles a `bridge_screenshot_ready` callback from the RuneLite plugin.
    ///
    /// Removes the pending entry immediately on match OR path mismatch so callers never stall
    /// until `capture_timeout` on a malformed callback.
    pub fn on_bridge_screenshot_ready(
        &self,
        ready: BridgeScreenshotReady,
    ) -> Result<(), OsrsError> {
        let request_id = ready.request_id.trim();
        if request_id.is_empty() {
            return Err(OsrsError::InvalidParams(
                "field 'request_id' is required".to_owned(),
            ));
        }

        let entry = {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| OsrsError::Internal("pending capture lock poisoned".to_owned()))?;
            map.remove(request_id)
        };

        let Some(entry) = entry else {
            return Err(OsrsError::NotFound(format!(
                "no pending screenshot request '{request_id}'"
            )));
        };

        if let Some(ref rep) = ready.out_path
            && !paths_match_allocated(Path::new(rep), &entry.staged_path)
        {
            let _ = entry.tx.send(BridgeScreenshotOutcome::PathMismatch {
                reported: rep.clone(),
            });
            return Err(OsrsError::InvalidParams(format!(
                "reported out_path '{rep}' does not match allocated capture path"
            )));
        }

        let outcome = if ready.ok {
            BridgeScreenshotOutcome::Ready {
                sha256: ready.sha256,
            }
        } else {
            BridgeScreenshotOutcome::BridgeFailed(
                ready
                    .error
                    .unwrap_or_else(|| "RuneLite bridge screenshot failed".to_owned()),
            )
        };
        let _ = entry.tx.send(outcome);
        Ok(())
    }
}

fn open_dir_nofollow(dir: &Path, label: &str) -> Result<OwnedFd, OsrsError> {
    let cpath = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        OsrsError::InvalidParams(format!("{label} '{}' contains NUL byte", dir.display()))
    })?;
    // SAFETY: `open` with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` safely opens a
    // non-symlink directory FD without following symlinks.
    let raw_fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        return Err(OsrsError::PermissionDenied(format!(
            "{label} '{}' failed O_NOFOLLOW open: {err}",
            dir.display()
        )));
    }
    // SAFETY: `raw_fd` is a fresh open directory descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
}

fn fchmod_dir_0700(dir: &Path) -> Result<(), OsrsError> {
    let fd = open_dir_nofollow(dir, "capture directory")?;
    // SAFETY: `fchmod` operates on the verified open directory FD (zero path TOCTOU).
    if unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
        let err = io::Error::last_os_error();
        return Err(OsrsError::Internal(format!(
            "failed enforcing 0700 on '{}': {err}",
            dir.display()
        )));
    }
    Ok(())
}

/// Validates an existing capture directory segment (returning `Ok(None)` if absent).
/// Shared single owner for both [`ensure_captures_dir`] and [`inspect_captures_dir`].
fn validate_existing_capture_dir(dir: &Path) -> Result<Option<u32>, OsrsError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(OsrsError::PermissionDenied(format!(
                    "capture directory '{}' must be a regular non-symlink directory",
                    dir.display()
                )));
            }
            let mode = meta.permissions().mode() & 0o777;
            if (mode & 0o002) != 0 {
                return Err(OsrsError::PermissionDenied(format!(
                    "capture directory '{}' is world-writable (mode {:04o})",
                    dir.display(),
                    mode
                )));
            }
            Ok(Some(mode))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(OsrsError::PermissionDenied(format!(
            "cannot inspect capture directory '{}': {err}",
            dir.display()
        ))),
    }
}

/// Inspects `${OWO_HOME}`, `${OWO_HOME}/global`, and `${OWO_HOME}/global/captures` using the
/// exact same ancestor-symlink and non-world-writable security policy as [`ensure_captures_dir`].
#[must_use]
pub fn inspect_captures_dir(owo_home: &Path) -> CapturesDirHealth {
    if let Err(err) = validate_path_syntax(owo_home, "owo_home") {
        return CapturesDirHealth::Fail {
            detail: err.to_string(),
        };
    }

    let global_dir = owo_home.join("global");
    let captures_dir = global_dir.join("captures");

    for ancestor in [owo_home, &global_dir] {
        if let Err(err) = validate_existing_capture_dir(ancestor) {
            return CapturesDirHealth::Fail {
                detail: err.to_string(),
            };
        }
    }

    match validate_existing_capture_dir(&captures_dir) {
        Err(err) => CapturesDirHealth::Fail {
            detail: err.to_string(),
        },
        Ok(None) => CapturesDirHealth::Ok {
            detail: format!(
                "{} (will be created 0700 on first capture)",
                captures_dir.display()
            ),
        },
        Ok(Some(0o700)) => CapturesDirHealth::Ok {
            detail: format!("{} (mode 0700)", captures_dir.display()),
        },
        Ok(Some(mode)) => CapturesDirHealth::Warn {
            detail: format!(
                "{} has mode {:04o}; will enforce 0700 on capture",
                captures_dir.display(),
                mode
            ),
        },
    }
}

/// Ensures `${OWO_HOME}/global/captures` exists with `0700` permissions and zero symlinks.
pub fn ensure_captures_dir(owo_home: &Path) -> Result<PathBuf, OsrsError> {
    validate_path_syntax(owo_home, "owo_home")?;
    let global_dir = owo_home.join("global");
    let captures_dir = global_dir.join("captures");

    for dir in [owo_home, &global_dir, &captures_dir] {
        if validate_existing_capture_dir(dir)?.is_none() {
            fs::create_dir_all(dir).map_err(|err| {
                OsrsError::Internal(format!(
                    "failed creating capture directory '{}': {err}",
                    dir.display()
                ))
            })?;
            let _ = validate_existing_capture_dir(dir)?;
            fchmod_dir_0700(dir)?;
        }
    }

    fchmod_dir_0700(&captures_dir)?;
    Ok(captures_dir)
}

/// Validates a caller-supplied `out_path` without creating, modifying, or truncating any file.
pub fn validate_requested_out_path(raw: &str) -> Result<PathBuf, OsrsError> {
    owo_ctl::validate_artifact_path(raw)
        .map_err(|err| OsrsError::InvalidParams(format!("invalid out_path: {err}")))?;
    let target = PathBuf::from(raw);
    validate_path_syntax(&target, "out_path")?;
    let is_png = target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if !is_png {
        return Err(OsrsError::InvalidParams(format!(
            "out_path '{}' must end with .png",
            target.display()
        )));
    }

    let parent = target.parent().ok_or_else(|| {
        OsrsError::InvalidParams(format!(
            "out_path '{}' must have a parent directory",
            target.display()
        ))
    })?;
    let parent_lmeta = fs::symlink_metadata(parent).map_err(|err| {
        OsrsError::InvalidParams(format!(
            "out_path parent '{}' unavailable: {err}",
            parent.display()
        ))
    })?;
    if parent_lmeta.file_type().is_symlink() || !parent_lmeta.is_dir() {
        return Err(OsrsError::PermissionDenied(format!(
            "out_path parent '{}' must be a non-symlink directory",
            parent.display()
        )));
    }
    if (parent_lmeta.permissions().mode() & 0o002) != 0 {
        return Err(OsrsError::PermissionDenied(format!(
            "out_path parent '{}' is world-writable",
            parent.display()
        )));
    }

    if let Ok(existing) = fs::symlink_metadata(&target)
        && (existing.file_type().is_symlink() || !existing.is_file())
    {
        return Err(OsrsError::PermissionDenied(format!(
            "out_path '{}' refuses symlink or non-regular target",
            target.display()
        )));
    }

    Ok(target)
}

/// Allocates a unique `0600` staged PNG strictly inside `${OWO_HOME}/global/captures/`.
fn allocate_staged_capture_path(
    owo_home: &Path,
    requested_target: Option<&Path>,
) -> Result<PathBuf, OsrsError> {
    let captures_dir = ensure_captures_dir(owo_home)?;
    let ts_ms = now_unix_ms();
    let pid = std::process::id();
    let prefix = if requested_target.is_some() {
        "osrs-stage"
    } else {
        "osrs"
    };

    for _ in 0..16 {
        let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = captures_dir.join(format!("{prefix}-{ts_ms}-{pid}-{seq}.png"));
        if requested_target.is_some_and(|dest| dest == candidate) {
            continue;
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&candidate)
        {
            Ok(file) => {
                file.set_permissions(Permissions::from_mode(0o600))
                    .map_err(|err| {
                        let _ = fs::remove_file(&candidate);
                        OsrsError::Internal(format!(
                            "failed enforcing 0600 on '{}': {err}",
                            candidate.display()
                        ))
                    })?;
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(OsrsError::Internal(format!(
                    "failed allocating staged capture file '{}': {err}",
                    candidate.display()
                )));
            }
        }
    }
    Err(OsrsError::Internal(
        "exhausted retries allocating unique staged capture PNG path".to_owned(),
    ))
}

fn verify_target_slot_nofollow(
    target_parent_fd: i32,
    target_name: &CString,
    target_display: &Path,
) -> Result<(), OsrsError> {
    // SAFETY: `st` is zero-initialized and populated by `fstatat` with `AT_SYMLINK_NOFOLLOW`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            target_parent_fd,
            target_name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(OsrsError::PermissionDenied(format!(
                "out_path '{}' refuses symlink or non-regular target",
                target_display.display()
            )));
        }
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOENT) {
        return Ok(());
    }
    Err(OsrsError::PermissionDenied(format!(
        "failed inspecting out_path '{}': {err}",
        target_display.display()
    )))
}

/// Cross-filesystem atomic `0600` temp+rename promotion inside a verified parent directory FD.
fn promote_via_dirfd_temp_rename(
    target_parent_fd: i32,
    target_name: &CString,
    target_display: &Path,
    png_bytes: &[u8],
) -> Result<(), OsrsError> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_str = format!(".owo-osrs-promote-{pid}-{seq}.tmp");
        let tmp_name = CString::new(tmp_str.as_bytes()).map_err(|_| {
            OsrsError::Internal("generated promote temp filename contained NUL byte".to_owned())
        })?;

        // SAFETY: `openat` creates a new exclusive `0600` regular file inside `target_parent_fd`
        // without following symlinks. Mode is passed as `libc::c_uint` for C varargs promotion.
        let raw_fd = unsafe {
            libc::openat(
                target_parent_fd,
                tmp_name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw_fd < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return Err(OsrsError::PermissionDenied(format!(
                "failed creating atomic promotion temp file for '{}': {err}",
                target_display.display()
            )));
        }

        // SAFETY: `raw_fd` is a fresh exclusively owned descriptor from `openat`.
        let mut file = unsafe { File::from_raw_fd(raw_fd) };
        let write_result = (|| -> Result<(), OsrsError> {
            file.set_permissions(Permissions::from_mode(0o600))
                .map_err(|err| {
                    OsrsError::Internal(format!(
                        "failed enforcing 0600 on promotion temp file for '{}': {err}",
                        target_display.display()
                    ))
                })?;
            file.write_all(png_bytes).map_err(|err| {
                OsrsError::Internal(format!(
                    "failed writing promoted PNG bytes for '{}': {err}",
                    target_display.display()
                ))
            })?;
            file.flush().map_err(|err| {
                OsrsError::Internal(format!(
                    "failed flushing promoted PNG bytes for '{}': {err}",
                    target_display.display()
                ))
            })?;
            Ok(())
        })();
        drop(file);

        if let Err(err) = write_result {
            // SAFETY: unlinks the temporary file we just created in `target_parent_fd`.
            unsafe {
                let _ = libc::unlinkat(target_parent_fd, tmp_name.as_ptr(), 0);
            }
            return Err(err);
        }

        if let Err(err) = verify_target_slot_nofollow(target_parent_fd, target_name, target_display)
        {
            // SAFETY: unlinks our temp file before aborting promotion.
            unsafe {
                let _ = libc::unlinkat(target_parent_fd, tmp_name.as_ptr(), 0);
            }
            return Err(err);
        }

        // SAFETY: `renameat` atomically promotes `tmp_name` to `target_name` inside the verified dirfd.
        if unsafe {
            libc::renameat(
                target_parent_fd,
                tmp_name.as_ptr(),
                target_parent_fd,
                target_name.as_ptr(),
            )
        } != 0
        {
            let err = io::Error::last_os_error();
            // SAFETY: clean up our temp file if atomic rename failed.
            unsafe {
                let _ = libc::unlinkat(target_parent_fd, tmp_name.as_ptr(), 0);
            }
            return Err(OsrsError::PermissionDenied(format!(
                "failed atomically promoting screenshot to '{}': {err}",
                target_display.display()
            )));
        }
        return Ok(());
    }

    Err(OsrsError::Internal(
        "exhausted retries allocating atomic promotion temp file".to_owned(),
    ))
}

/// Atomically promotes a validated `0600` staged PNG from `${OWO_HOME}/global/captures/` to an
/// approved caller `target` path using verified `O_NOFOLLOW` directory FDs.
fn promote_staged_png(staged_path: &Path, target: &Path, png_bytes: &[u8]) -> Result<(), OsrsError> {
    let staged_parent = staged_path.parent().ok_or_else(|| {
        OsrsError::Internal(format!(
            "staged capture path '{}' missing parent directory",
            staged_path.display()
        ))
    })?;
    let staged_file_name = staged_path.file_name().ok_or_else(|| {
        OsrsError::Internal(format!(
            "staged capture path '{}' missing filename",
            staged_path.display()
        ))
    })?;
    let target_parent = target.parent().ok_or_else(|| {
        OsrsError::InvalidParams(format!(
            "out_path '{}' must have a parent directory",
            target.display()
        ))
    })?;
    let target_file_name = target.file_name().ok_or_else(|| {
        OsrsError::InvalidParams(format!(
            "out_path '{}' must have a filename",
            target.display()
        ))
    })?;

    let staged_name_c = CString::new(staged_file_name.as_bytes())
        .map_err(|_| OsrsError::Internal("staged filename contains NUL byte".to_owned()))?;
    let target_name_c = CString::new(target_file_name.as_bytes())
        .map_err(|_| OsrsError::InvalidParams("out_path filename contains NUL byte".to_owned()))?;

    let staged_parent_fd = open_dir_nofollow(staged_parent, "captures directory")?;
    let target_parent_fd = open_dir_nofollow(target_parent, "out_path parent")?;

    // Re-verify parent directory is not world-writable at promotion time (closes TOCTOU).
    // SAFETY: `st` is zero-initialized and populated by `fstat` on the verified open dirfd.
    let mut parent_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(target_parent_fd.as_raw_fd(), &mut parent_st) } != 0 {
        let err = io::Error::last_os_error();
        return Err(OsrsError::PermissionDenied(format!(
            "failed fstat on out_path parent '{}': {err}",
            target_parent.display()
        )));
    }
    if (parent_st.st_mode & libc::S_IWOTH) != 0 {
        return Err(OsrsError::PermissionDenied(format!(
            "out_path parent '{}' is world-writable",
            target_parent.display()
        )));
    }

    verify_target_slot_nofollow(target_parent_fd.as_raw_fd(), &target_name_c, target)?;

    // SAFETY: both dirfds are verified non-symlink directories and filenames are NUL-terminated.
    let rc = unsafe {
        libc::renameat(
            staged_parent_fd.as_raw_fd(),
            staged_name_c.as_ptr(),
            target_parent_fd.as_raw_fd(),
            target_name_c.as_ptr(),
        )
    };
    if rc == 0 {
        return Ok(());
    }

    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EXDEV) {
        promote_via_dirfd_temp_rename(
            target_parent_fd.as_raw_fd(),
            &target_name_c,
            target,
            png_bytes,
        )?;
        remove_regular_file_best_effort(staged_path);
        return Ok(());
    }

    Err(OsrsError::PermissionDenied(format!(
        "failed promoting staged screenshot to '{}': {err}",
        target.display()
    )))
}

fn paths_match_allocated(reported: &Path, expected: &Path) -> bool {
    if reported == expected {
        return true;
    }
    match (fs::canonicalize(reported), fs::canonicalize(expected)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn remove_regular_file_best_effort(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let _ = fs::remove_file(path);
    }
}

/// Validates PNG bytes strictly:
/// - `<= 16 MiB`
/// - PNG magic `\x89PNG\r\n\x1a\n`
/// - First chunk is unique 13-byte `IHDR` with `width` and `height` in `1..=4096`
/// - Every chunk CRC-32 matches `owo_ctl::crc32`
/// - At least one `IDAT` chunk present, ending with zero-length `IEND` and zero trailing bytes
/// - Computes lowercase hex SHA-256 digest
pub fn validate_png_bytes(bytes: &[u8]) -> Result<ValidatedPng, OsrsError> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(OsrsError::InvalidParams(format!(
            "PNG size {} exceeds {} byte cap",
            bytes.len(),
            MAX_PNG_BYTES
        )));
    }
    if bytes.len() < PNG_MAGIC.len() + 25 {
        return Err(OsrsError::InvalidParams(
            "PNG payload is truncated or too small".to_owned(),
        ));
    }
    if bytes[..PNG_MAGIC.len()] != PNG_MAGIC {
        return Err(OsrsError::InvalidParams(
            "invalid PNG magic header".to_owned(),
        ));
    }

    let mut offset = PNG_MAGIC.len();
    let mut ihdr_dims: Option<(u32, u32)> = None;
    let mut saw_idat = false;
    let mut saw_iend = false;

    while offset < bytes.len() {
        let Some(header_end) = offset.checked_add(8) else {
            return Err(OsrsError::InvalidParams(
                "PNG chunk offset overflow".to_owned(),
            ));
        };
        if header_end > bytes.len() {
            return Err(OsrsError::InvalidParams(
                "truncated PNG chunk header".to_owned(),
            ));
        }

        let len_bytes: [u8; 4] = [
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ];
        let chunk_len = usize::try_from(u32::from_be_bytes(len_bytes))
            .map_err(|_| OsrsError::InvalidParams("PNG chunk length overflow".to_owned()))?;
        let chunk_type = &bytes[offset + 4..offset + 8];

        let Some(data_end) = header_end.checked_add(chunk_len) else {
            return Err(OsrsError::InvalidParams(
                "PNG chunk data overflow".to_owned(),
            ));
        };
        let Some(crc_end) = data_end.checked_add(4) else {
            return Err(OsrsError::InvalidParams(
                "PNG chunk CRC overflow".to_owned(),
            ));
        };
        if crc_end > bytes.len() {
            return Err(OsrsError::InvalidParams(
                "truncated PNG chunk data or CRC".to_owned(),
            ));
        }

        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        let computed_crc = owo_ctl::crc32(&bytes[offset + 4..data_end]);
        if computed_crc != expected_crc {
            return Err(OsrsError::InvalidParams(
                "PNG chunk CRC-32 mismatch".to_owned(),
            ));
        }

        let data = &bytes[header_end..data_end];
        if ihdr_dims.is_none() {
            if chunk_type != b"IHDR" || chunk_len != 13 {
                return Err(OsrsError::InvalidParams(
                    "first PNG chunk must be a 13-byte IHDR".to_owned(),
                ));
            }
            let width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            let height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
            if !(1..=MAX_PNG_DIM).contains(&width) || !(1..=MAX_PNG_DIM).contains(&height) {
                return Err(OsrsError::InvalidParams(format!(
                    "PNG IHDR dimensions {width}x{height} outside 1..={MAX_PNG_DIM}"
                )));
            }
            ihdr_dims = Some((width, height));
        } else if chunk_type == b"IHDR" {
            return Err(OsrsError::InvalidParams(
                "duplicate PNG IHDR chunk".to_owned(),
            ));
        } else if chunk_type == b"IDAT" {
            saw_idat = true;
        } else if chunk_type == b"IEND" {
            if chunk_len != 0 {
                return Err(OsrsError::InvalidParams(
                    "PNG IEND chunk must have zero length".to_owned(),
                ));
            }
            saw_iend = true;
            offset = crc_end;
            break;
        }

        offset = crc_end;
    }

    let Some((width, height)) = ihdr_dims else {
        return Err(OsrsError::InvalidParams(
            "PNG missing IHDR chunk".to_owned(),
        ));
    };
    if !saw_idat {
        return Err(OsrsError::InvalidParams(
            "PNG missing IDAT image data chunk".to_owned(),
        ));
    }
    if !saw_iend {
        return Err(OsrsError::InvalidParams(
            "PNG missing IEND terminator chunk".to_owned(),
        ));
    }
    if offset != bytes.len() {
        return Err(OsrsError::InvalidParams(
            "unexpected trailing bytes after PNG IEND chunk".to_owned(),
        ));
    }

    Ok(ValidatedPng {
        width,
        height,
        sha256: owo_ctl::sha256_hex(bytes),
    })
}

fn read_and_validate_png_file(path: &Path) -> Result<(ValidatedPng, Vec<u8>), OsrsError> {
    validate_path_syntax(path, "capture png_path")?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                OsrsError::NotFound(format!("capture PNG '{}' not found: {err}", path.display()))
            } else {
                OsrsError::PermissionDenied(format!(
                    "failed opening capture PNG '{}': {err}",
                    path.display()
                ))
            }
        })?;

    let meta = file.metadata().map_err(|err| {
        OsrsError::Internal(format!(
            "failed fstat on capture PNG '{}': {err}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(OsrsError::PermissionDenied(format!(
            "capture PNG '{}' is not a regular file",
            path.display()
        )));
    }
    if meta.len() > u64::try_from(MAX_PNG_BYTES).unwrap_or(u64::MAX) {
        return Err(OsrsError::InvalidParams(format!(
            "capture PNG '{}' size {} exceeds {} byte cap",
            path.display(),
            meta.len(),
            MAX_PNG_BYTES
        )));
    }

    // Re-enforce 0600 on the opened inode in case the bridge replaced the file via temp+rename.
    if (meta.permissions().mode() & 0o777) != 0o600 {
        file.set_permissions(Permissions::from_mode(0o600))
            .map_err(|err| {
                OsrsError::Internal(format!(
                    "failed enforcing 0600 on capture PNG '{}': {err}",
                    path.display()
                ))
            })?;
    }

    let mut bytes = Vec::new();
    let cap = u64::try_from(MAX_PNG_BYTES + 1).unwrap_or(u64::MAX);
    file.take(cap).read_to_end(&mut bytes).map_err(|err| {
        OsrsError::Internal(format!(
            "failed reading capture PNG '{}': {err}",
            path.display()
        ))
    })?;

    let validated = validate_png_bytes(&bytes)?;
    Ok((validated, bytes))
}

/// Reads and validates a screenshot PNG file via `O_NOFOLLOW | O_NONBLOCK`, verifying via
/// `fstat` that it is a regular file `<= 16 MiB` and enforcing `0600` on the opened FD.
pub fn validate_png_file(path: &Path) -> Result<ValidatedPng, OsrsError> {
    read_and_validate_png_file(path).map(|(validated, _)| validated)
}

/// Builds and validates a wire-compliant `owo_ctl::CaptureResult` from a validated PNG file.
pub fn build_capture_result(
    png_path: &Path,
    validated: &ValidatedPng,
    docked: bool,
    render_ms: u64,
) -> Result<CaptureResult, OsrsError> {
    let result = CaptureResult {
        png_path: png_path.to_string_lossy().into_owned(),
        width: validated.width,
        height: validated.height,
        scale: 1.0,
        sha256: validated.sha256.clone(),
        skin: "runelite".to_owned(),
        display_mode: if docked {
            "docked".to_owned()
        } else {
            "windowed".to_owned()
        },
        render_ms,
        layout_rects: None,
        artifact: None,
        extra: Map::new(),
    };
    result
        .validate()
        .map_err(|err| OsrsError::Internal(format!("CaptureResult validation failed: {err}")))?;
    Ok(result)
}

/// Builds a minimal valid PNG payload of dimensions `width x height` for unit and integration tests.
#[doc(hidden)]
#[must_use]
pub fn synthetic_png(width: u32, height: u32) -> Vec<u8> {
    fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
        let len = u32::try_from(data.len()).unwrap_or(0);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(chunk_type);
        crc_input.extend_from_slice(data);
        let crc = owo_ctl::crc32(&crc_input);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    let mut out = Vec::new();
    out.extend_from_slice(&PNG_MAGIC);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(
        &mut out,
        b"IDAT",
        &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
    );
    push_chunk(&mut out, b"IEND", &[]);
    out
}

/// Mirrors Java `ScreenshotCaptureHandler.validateOutPath` so unit and integration test
/// doubles enforce the exact `<OWO_HOME>/global/captures/` jail contract without drifting.
#[doc(hidden)]
pub fn validate_jailed_capture_path(
    raw_out_path: &str,
    captures_root: &Path,
) -> Result<PathBuf, String> {
    if raw_out_path.trim().is_empty() {
        return Err("out_path is required".to_owned());
    }
    if raw_out_path.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("out_path must not contain control characters".to_owned());
    }
    let raw_path = Path::new(raw_out_path);
    if !raw_path.is_absolute() {
        return Err(format!("out_path must be absolute: {raw_out_path}"));
    }
    if raw_path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "out_path must not contain '..' traversal: {raw_out_path}"
        ));
    }
    let file_name = raw_path
        .file_name()
        .ok_or_else(|| format!("out_path missing filename: {raw_out_path}"))?;
    if !file_name
        .to_string_lossy()
        .to_ascii_lowercase()
        .ends_with(".png")
    {
        return Err(format!("out_path must end with .png: {raw_out_path}"));
    }
    let root_meta = fs::symlink_metadata(captures_root)
        .map_err(|err| format!("captures root unavailable: {err}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(format!(
            "captures root must be a regular non-symlink directory: {}",
            captures_root.display()
        ));
    }
    let real_root = fs::canonicalize(captures_root)
        .map_err(|err| format!("failed canonicalizing captures root: {err}"))?;
    let parent = raw_path
        .parent()
        .ok_or_else(|| format!("out_path missing parent: {raw_out_path}"))?;
    let parent_meta = fs::symlink_metadata(parent)
        .map_err(|err| format!("out_path parent unavailable: {err}"))?;
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Err(format!(
            "out_path parent must be an existing non-symlink directory: {raw_out_path}"
        ));
    }
    let real_parent = fs::canonicalize(parent)
        .map_err(|err| format!("failed canonicalizing out_path parent: {err}"))?;
    if !real_parent.starts_with(&real_root) {
        return Err(format!(
            "out_path escapes captures root '{}': {raw_out_path}",
            real_root.display()
        ));
    }
    let mut cursor = Some(parent);
    while let Some(dir) = cursor {
        if let Ok(meta) = fs::symlink_metadata(dir)
            && meta.file_type().is_symlink()
        {
            return Err(format!(
                "out_path traverses symlink directory: {}",
                dir.display()
            ));
        }
        if dir == captures_root
            || fs::canonicalize(dir).is_ok_and(|canon| canon == real_root)
        {
            break;
        }
        cursor = dir.parent();
    }
    if let Ok(target_meta) = fs::symlink_metadata(raw_path)
        && (target_meta.file_type().is_symlink() || !target_meta.is_file())
    {
        return Err(format!(
            "out_path target must be a regular non-symlink file: {raw_out_path}"
        ));
    }
    Ok(real_parent.join(file_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::os::unix::fs::symlink;

    enum BridgeReplyPlan {
        WriteValid { width: u32, height: u32 },
        WriteCorrupt,
        TamperSha256 { width: u32, height: u32 },
        MismatchReportedPath { width: u32, height: u32, bogus_path: String },
        Stall,
    }

    struct JailedInMemoryBridge {
        captures_root: PathBuf,
        coordinator: Arc<CaptureCoordinator>,
        plans: Mutex<VecDeque<BridgeReplyPlan>>,
        seen_paths: Mutex<Vec<PathBuf>>,
    }

    impl JailedInMemoryBridge {
        fn new(
            captures_root: PathBuf,
            coordinator: Arc<CaptureCoordinator>,
            plans: Vec<BridgeReplyPlan>,
        ) -> Self {
            Self {
                captures_root,
                coordinator,
                plans: Mutex::new(plans.into()),
                seen_paths: Mutex::new(Vec::new()),
            }
        }
    }

    impl CaptureBridgePort for JailedInMemoryBridge {
        async fn send_screenshot_command(
            &self,
            request_id: &str,
            staged_path: &Path,
        ) -> Result<(), OsrsError> {
            if let Ok(mut seen) = self.seen_paths.lock() {
                seen.push(staged_path.to_path_buf());
            }
            let plan = self
                .plans
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .unwrap_or(BridgeReplyPlan::WriteValid {
                    width: 64,
                    height: 48,
                });

            let jail_check =
                validate_jailed_capture_path(&staged_path.to_string_lossy(), &self.captures_root);
            let req_id = request_id.to_owned();
            let staged = staged_path.to_path_buf();
            let coord = Arc::clone(&self.coordinator);

            tokio::spawn(async move {
                let target = match jail_check {
                    Ok(t) => t,
                    Err(msg) => {
                        let _ = coord.on_bridge_screenshot_ready(BridgeScreenshotReady {
                            request_id: req_id,
                            ok: false,
                            out_path: Some(staged.to_string_lossy().into_owned()),
                            sha256: None,
                            error: Some(msg),
                        });
                        return;
                    }
                };

                match plan {
                    BridgeReplyPlan::Stall => {}
                    BridgeReplyPlan::WriteCorrupt => {
                        let _ = fs::write(&target, b"corrupt-png-bytes");
                        let _ = fs::set_permissions(&target, Permissions::from_mode(0o600));
                        let _ = coord.on_bridge_screenshot_ready(BridgeScreenshotReady {
                            request_id: req_id,
                            ok: true,
                            out_path: Some(staged.to_string_lossy().into_owned()),
                            sha256: Some(owo_ctl::sha256_hex(b"corrupt-png-bytes")),
                            error: None,
                        });
                    }
                    BridgeReplyPlan::WriteValid { width, height } => {
                        let bytes = synthetic_png(width, height);
                        let sha = owo_ctl::sha256_hex(&bytes);
                        let _ = fs::write(&target, &bytes);
                        let _ = fs::set_permissions(&target, Permissions::from_mode(0o600));
                        let _ = coord.on_bridge_screenshot_ready(BridgeScreenshotReady {
                            request_id: req_id,
                            ok: true,
                            out_path: Some(staged.to_string_lossy().into_owned()),
                            sha256: Some(sha),
                            error: None,
                        });
                    }
                    BridgeReplyPlan::TamperSha256 { width, height } => {
                        let bytes = synthetic_png(width, height);
                        let _ = fs::write(&target, &bytes);
                        let _ = fs::set_permissions(&target, Permissions::from_mode(0o600));
                        let _ = coord.on_bridge_screenshot_ready(BridgeScreenshotReady {
                            request_id: req_id,
                            ok: true,
                            out_path: Some(staged.to_string_lossy().into_owned()),
                            sha256: Some("0".repeat(64)),
                            error: None,
                        });
                    }
                    BridgeReplyPlan::MismatchReportedPath {
                        width,
                        height,
                        bogus_path,
                    } => {
                        let bytes = synthetic_png(width, height);
                        let sha = owo_ctl::sha256_hex(&bytes);
                        let _ = fs::write(&target, &bytes);
                        let _ = fs::set_permissions(&target, Permissions::from_mode(0o600));
                        let _ = coord.on_bridge_screenshot_ready(BridgeScreenshotReady {
                            request_id: req_id,
                            ok: true,
                            out_path: Some(bogus_path),
                            sha256: Some(sha),
                            error: None,
                        });
                    }
                }
            });
            Ok(())
        }
    }

    fn make_temp_root(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "owo-osrs-cap-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, Permissions::from_mode(0o700))?;
        Ok(root)
    }

    fn count_files(dir: &Path) -> Result<usize, Box<dyn std::error::Error>> {
        if !dir.exists() {
            return Ok(0);
        }
        Ok(fs::read_dir(dir)?.count())
    }

    #[test]
    fn png_validator_checks_magic_crc_ihdr_idat_iend_and_size_cap()
    -> Result<(), Box<dyn std::error::Error>> {
        let valid = synthetic_png(765, 503);
        let parsed = validate_png_bytes(&valid)?;
        assert_eq!(parsed.width, 765);
        assert_eq!(parsed.height, 503);
        assert_eq!(parsed.sha256, owo_ctl::sha256_hex(&valid));

        let mut bad_magic = valid.clone();
        bad_magic[0] = 0x00;
        assert!(validate_png_bytes(&bad_magic).is_err());

        let mut bad_crc = valid.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0xff;
        assert!(validate_png_bytes(&bad_crc).is_err());

        assert!(validate_png_bytes(&synthetic_png(0, 100)).is_err());
        assert!(validate_png_bytes(&synthetic_png(4097, 100)).is_err());
        assert!(validate_png_bytes(&synthetic_png(100, 4097)).is_err());
        assert!(validate_png_bytes(&synthetic_png(4096, 4096)).is_ok());

        let truncated = &valid[..valid.len() - 12];
        assert!(validate_png_bytes(truncated).is_err());

        let mut trailing = valid.clone();
        trailing.push(0x42);
        assert!(validate_png_bytes(&trailing).is_err());

        let mut huge = vec![0u8; MAX_PNG_BYTES + 1];
        huge[..8].copy_from_slice(&PNG_MAGIC);
        assert!(validate_png_bytes(&huge).is_err());

        Ok(())
    }

    #[tokio::test]
    async fn external_out_path_stages_inside_jail_and_atomically_promotes_0600()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = make_temp_root("ext")?;
        let owo_home = root.join("owo");
        let captures_root = owo_home.join("global/captures");
        let external_dir = root.join("approved");
        fs::create_dir_all(&external_dir)?;
        fs::set_permissions(&external_dir, Permissions::from_mode(0o700))?;

        let target = external_dir.join("shot.png");
        let coord = Arc::new(CaptureCoordinator::new(Duration::from_secs(2)));
        let bridge = JailedInMemoryBridge::new(
            captures_root.clone(),
            Arc::clone(&coord),
            vec![BridgeReplyPlan::WriteValid {
                width: 765,
                height: 503,
            }],
        );

        let res = coord
            .capture(
                owo_home.clone(),
                Some(target.to_string_lossy().into_owned()),
                true,
                true,
                &bridge,
            )
            .await?;

        assert_eq!(res.png_path, target.to_string_lossy());
        assert_eq!(res.width, 765);
        assert_eq!(res.height, 503);
        assert_eq!(res.display_mode, "docked");
        assert_eq!(res.sha256, owo_ctl::sha256_hex(&synthetic_png(765, 503)));

        let meta = fs::symlink_metadata(&target)?;
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&target)?, synthetic_png(765, 503));

        // Bridge MUST have received a staged path strictly inside global/captures/.
        let seen = bridge.seen_paths.lock().map_err(|_| "poisoned")?;
        assert_eq!(seen.len(), 1);
        assert!(seen[0].starts_with(&captures_root));
        assert_ne!(seen[0], target);

        // Zero leftover staging files in global/captures/.
        assert_eq!(count_files(&captures_root)?, 0);
        assert_eq!(coord.pending_count(), 0);

        // Prove the jailed bridge itself rejects an unjailed path directly.
        assert!(
            validate_jailed_capture_path(&target.to_string_lossy(), &captures_root).is_err()
        );

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_same_out_timeout_or_corrupt_preserves_sibling_and_preexisting_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = make_temp_root("race")?;
        let owo_home = root.join("owo");
        let captures_root = owo_home.join("global/captures");
        let external_dir = root.join("approved");
        fs::create_dir_all(&external_dir)?;
        fs::set_permissions(&external_dir, Permissions::from_mode(0o700))?;

        // 1. Pre-existing valid PNG at <approved_dir>/target.png is untouched on timeout/corrupt failure.
        let preexisting = external_dir.join("target.png");
        let original_bytes = synthetic_png(32, 32);
        fs::write(&preexisting, &original_bytes)?;

        let coord = Arc::new(CaptureCoordinator::new(Duration::from_millis(120)));
        let bridge_fail = JailedInMemoryBridge::new(
            captures_root.clone(),
            Arc::clone(&coord),
            vec![BridgeReplyPlan::Stall, BridgeReplyPlan::WriteCorrupt],
        );

        assert!(
            coord
                .capture(
                    owo_home.clone(),
                    Some(preexisting.to_string_lossy().into_owned()),
                    true,
                    false,
                    &bridge_fail,
                )
                .await
                .is_err()
        );
        assert_eq!(fs::read(&preexisting)?, original_bytes);
        assert_eq!(count_files(&captures_root)?, 0);

        assert!(
            coord
                .capture(
                    owo_home.clone(),
                    Some(preexisting.to_string_lossy().into_owned()),
                    true,
                    false,
                    &bridge_fail,
                )
                .await
                .is_err()
        );
        assert_eq!(fs::read(&preexisting)?, original_bytes);
        assert_eq!(count_files(&captures_root)?, 0);

        // 2. Concurrent same-`--out` race: call A stalls (times out) while call B completes valid PNG.
        let race_target = external_dir.join("race.png");
        let race_str = race_target.to_string_lossy().into_owned();
        let coord_race = Arc::new(CaptureCoordinator::new(Duration::from_millis(150)));
        let bridge_race = Arc::new(JailedInMemoryBridge::new(
            captures_root.clone(),
            Arc::clone(&coord_race),
            vec![
                BridgeReplyPlan::Stall,
                BridgeReplyPlan::WriteValid {
                    width: 640,
                    height: 480,
                },
            ],
        ));

        let c_a = Arc::clone(&coord_race);
        let b_a = Arc::clone(&bridge_race);
        let h_a = owo_home.clone();
        let t_a = race_str.clone();
        let task_a = tokio::spawn(async move { c_a.capture(h_a, Some(t_a), true, false, b_a.as_ref()).await });

        // Yield briefly so call A claims Stall plan before call B claims WriteValid.
        tokio::time::sleep(Duration::from_millis(15)).await;
        let res_b = coord_race
            .capture(
                owo_home.clone(),
                Some(race_str),
                true,
                false,
                bridge_race.as_ref(),
            )
            .await?;
        let res_a = task_a.await?;

        assert!(res_a.is_err(), "stalled caller A must time out");
        assert_eq!(res_b.width, 640);
        assert_eq!(res_b.height, 480);
        // After call A times out and cleans up, call B's promoted PNG MUST still exist intact & 0600!
        assert_eq!(fs::read(&race_target)?, synthetic_png(640, 480));
        assert_eq!(
            fs::symlink_metadata(&race_target)?.permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(count_files(&captures_root)?, 0);
        assert_eq!(coord_race.pending_count(), 0);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn callback_path_mismatch_and_sha256_tamper_fail_fast_without_stranding()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = make_temp_root("cb")?;
        let owo_home = root.join("owo");
        let captures_root = owo_home.join("global/captures");

        // Long 10s timeout proves both cases fail fast (well under timeout).
        let coord = Arc::new(CaptureCoordinator::new(Duration::from_secs(10)));
        let bridge = JailedInMemoryBridge::new(
            captures_root.clone(),
            Arc::clone(&coord),
            vec![
                BridgeReplyPlan::MismatchReportedPath {
                    width: 100,
                    height: 100,
                    bogus_path: root.join("wrong.png").to_string_lossy().into_owned(),
                },
                BridgeReplyPlan::TamperSha256 {
                    width: 100,
                    height: 100,
                },
            ],
        );

        let t0 = Instant::now();
        let err_mismatch = coord
            .capture(owo_home.clone(), None, true, false, &bridge)
            .await
            .err()
            .ok_or("expected path mismatch error")?;
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "mismatched out_path callback stranded caller for {:?}",
            t0.elapsed()
        );
        assert_eq!(err_mismatch.code(), owo_ctl::ErrorCode::InvalidParams);
        assert_eq!(coord.pending_count(), 0);
        assert_eq!(count_files(&captures_root)?, 0);

        let t1 = Instant::now();
        let err_sha = coord
            .capture(owo_home.clone(), None, true, false, &bridge)
            .await
            .err()
            .ok_or("expected sha256 tamper error")?;
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "sha256 tamper stranded caller for {:?}",
            t1.elapsed()
        );
        assert!(
            err_sha.to_string().contains("sha256"),
            "expected sha256 error detail, got: {err_sha}"
        );
        assert_eq!(coord.pending_count(), 0);
        assert_eq!(count_files(&captures_root)?, 0);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn validate_requested_out_path_and_exdev_promotion_enforce_security_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = make_temp_root("sec")?;
        let approved = root.join("approved");
        fs::create_dir_all(&approved)?;
        fs::set_permissions(&approved, Permissions::from_mode(0o700))?;

        let existing = approved.join("existing.png");
        let original = synthetic_png(16, 16);
        fs::write(&existing, &original)?;

        // Validating existing out_path never truncates or modifies it.
        let validated = validate_requested_out_path(&existing.to_string_lossy())?;
        assert_eq!(validated, existing);
        assert_eq!(fs::read(&existing)?, original);

        // Traversal, non-PNG, symlink target, symlink parent, and world-writable parent all fail.
        let trav = format!("{}/../escape.png", approved.display());
        assert!(validate_requested_out_path(&trav).is_err());
        assert!(validate_requested_out_path(&approved.join("a.jpg").to_string_lossy()).is_err());

        let sym_target = approved.join("sym.png");
        symlink(&existing, &sym_target)?;
        assert!(validate_requested_out_path(&sym_target.to_string_lossy()).is_err());

        let sym_dir = root.join("sym-dir");
        symlink(&approved, &sym_dir)?;
        assert!(validate_requested_out_path(&sym_dir.join("shot.png").to_string_lossy()).is_err());

        let world_dir = root.join("world-dir");
        fs::create_dir_all(&world_dir)?;
        fs::set_permissions(&world_dir, Permissions::from_mode(0o777))?;
        assert!(validate_requested_out_path(&world_dir.join("shot.png").to_string_lossy()).is_err());

        // Exercise EXDEV temp+rename promotion directly via dirfd.
        let parent_fd = open_dir_nofollow(&approved, "approved")?;
        let new_bytes = synthetic_png(40, 30);
        let target_name = CString::new("existing.png")?;
        promote_via_dirfd_temp_rename(parent_fd.as_raw_fd(), &target_name, &existing, &new_bytes)?;
        assert_eq!(fs::read(&existing)?, new_bytes);
        assert_eq!(
            fs::symlink_metadata(&existing)?.permissions().mode() & 0o777,
            0o600
        );

        // EXDEV temp+rename refuses symlink target without clobbering link destination.
        let sym_name = CString::new("sym.png")?;
        assert!(
            promote_via_dirfd_temp_rename(
                parent_fd.as_raw_fd(),
                &sym_name,
                &sym_target,
                &original
            )
            .is_err()
        );
        assert_eq!(fs::read(&existing)?, new_bytes);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn inspect_captures_dir_matches_ensure_captures_dir_security_policy()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = make_temp_root("doctor")?;

        // 1. Fresh non-existent owo_home -> Ok (will be created 0700).
        let fresh = root.join("fresh-owo");
        assert!(matches!(
            inspect_captures_dir(&fresh),
            CapturesDirHealth::Ok { .. }
        ));

        // 2. Created by ensure_captures_dir -> Ok (mode 0700).
        let cap_dir = ensure_captures_dir(&fresh)?;
        assert!(matches!(
            inspect_captures_dir(&fresh),
            CapturesDirHealth::Ok { .. }
        ));

        // 3. Non-world-writable 0750 -> Warn.
        fs::set_permissions(&cap_dir, Permissions::from_mode(0o750))?;
        assert!(matches!(
            inspect_captures_dir(&fresh),
            CapturesDirHealth::Warn { .. }
        ));

        // 4. World-writable 0777 captures dir -> Fail (matches ensure_captures_dir Err).
        fs::set_permissions(&cap_dir, Permissions::from_mode(0o777))?;
        assert!(matches!(
            inspect_captures_dir(&fresh),
            CapturesDirHealth::Fail { .. }
        ));
        assert!(ensure_captures_dir(&fresh).is_err());

        // 5. Symlink global ancestor -> Fail (matches ensure_captures_dir Err).
        let sym_home = root.join("sym-home");
        fs::create_dir_all(&sym_home)?;
        fs::set_permissions(&sym_home, Permissions::from_mode(0o700))?;
        let real_global = root.join("real-global");
        fs::create_dir_all(real_global.join("captures"))?;
        symlink(&real_global, sym_home.join("global"))?;
        assert!(matches!(
            inspect_captures_dir(&sym_home),
            CapturesDirHealth::Fail { .. }
        ));
        assert!(ensure_captures_dir(&sym_home).is_err());

        // 6. Symlink owo_home ancestor -> Fail (matches ensure_captures_dir Err).
        let sym_owo = root.join("sym-owo");
        symlink(&real_global, &sym_owo)?;
        assert!(matches!(
            inspect_captures_dir(&sym_owo),
            CapturesDirHealth::Fail { .. }
        ));
        assert!(ensure_captures_dir(&sym_owo).is_err());

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
