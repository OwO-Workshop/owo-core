//! Unified capture-staging, PNG validation, and atomic `0600` promotion policy (`CHARTER.md` §9).
//!
//! All Rust capture surfaces (`owo-mux`, `owo-osrs`, `owo-hw-broker`) share this single owner:
//! 1. **Stage**: Write raw capture bytes strictly inside `${OWO_HOME}/global/captures/`
//!    (`0700` dir, `O_NOFOLLOW`, `0600` regular file).
//! 2. **Validate**: Verify regular non-symlink file, `0600` mode, `<= 16 MiB`, PNG magic,
//!    unique 13-byte `IHDR`, chunk CRC-32, `IDAT`, zero-length `IEND`, and SHA-256.
//! 3. **Promote**: When an approved external `--out` path is requested (absolute `.png`, no
//!    `.`/`..`, no target or ancestor symlinks outside macOS `/tmp`/`/var`, non-world-writable
//!    parent), atomically promote `0600` via pinned `O_NOFOLLOW` directory FDs (`renameat` with
//!    `EXDEV` temp+rename fallback) and clean up the staging file on completion or error.

use std::ffi::CString;
use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{CtlError, ErrorCode};
use crate::hash::{crc32, sha256_hex};
use crate::model::validate_artifact_path;

/// Standard 8-byte PNG signature (`\x89PNG\r\n\x1a\n`).
pub const CAPTURE_PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

/// Maximum allowed capture PNG file size (`16 MiB`, `CHARTER.md` §9).
pub const CAPTURE_MAX_PNG_BYTES: usize = 16 * 1024 * 1024;

/// Default maximum allowed capture PNG dimension (`1..=16384`, matching `CaptureRequest::validate`).
pub const CAPTURE_MAX_PNG_DIM: u32 = 16_384;

static CAPTURE_STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Typed error returned by capture staging, validation, and promotion operations.
#[derive(Debug)]
pub enum CaptureError {
    /// Invalid path syntax, traversal, non-`.png` extension, or invalid UTF-8.
    InvalidPath(String),
    /// Symlink, non-regular file, wrong owner UID, special mode bits (`0o7000`), or
    /// group/world-writable (`0o022`) directory/file violation.
    PermissionDenied(String),
    /// Malformed, truncated, corrupt CRC-32, oversize, or out-of-bounds PNG payload.
    InvalidPng(String),
    /// Expected capture file or directory does not exist.
    NotFound(String),
    /// Underlying OS I/O failure.
    Io(io::Error),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(msg)
            | Self::PermissionDenied(msg)
            | Self::InvalidPng(msg)
            | Self::NotFound(msg) => f.write_str(msg),
            Self::Io(err) => write!(f, "capture I/O error: {err}"),
        }
    }
}

impl std::error::Error for CaptureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for CaptureError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<CaptureError> for CtlError {
    fn from(err: CaptureError) -> Self {
        match err {
            CaptureError::InvalidPath(msg) | CaptureError::InvalidPng(msg) => {
                Self::InvalidParams(msg)
            }
            CaptureError::PermissionDenied(msg) => Self::stream(ErrorCode::Forbidden, msg),
            CaptureError::NotFound(msg) => Self::InvalidParams(msg),
            CaptureError::Io(io_err) => Self::io("capture", io_err),
        }
    }
}

/// Validated PNG metadata extracted from a staged capture artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPng {
    pub width: u32,
    pub height: u32,
    pub sha256: String,
}

/// Health classification returned by [`inspect_captures_dir`] for `--doctor` checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapturesDirHealth {
    /// Captures directory is `0700` (or does not exist yet with clean ancestors).
    Ok { detail: String },
    /// Captures directory exists with a non-group/world-writable mode other than `0700`
    /// (for example `0750` or `0755`) that will auto-tighten to `0700` on capture.
    Warn { detail: String },
    /// Captures directory or an ancestor (`owo_home`, `global`) violates security policy.
    Fail { detail: String },
}

/// RAII cleanup guard for a staged file strictly inside `${OWO_HOME}/global/captures/`.
/// Never touches any caller-supplied external `--out` destination.
pub struct StagedCaptureGuard {
    path: Option<PathBuf>,
}

impl StagedCaptureGuard {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Disarms automatic cleanup after successful promotion or intentional retention.
    pub fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for StagedCaptureGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            remove_regular_file_best_effort(p);
        }
    }
}

fn now_unix_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(millis).unwrap_or(u64::MAX)
}

/// Strips trailing `/` bytes (preserving `"/"`) so POSIX `lstat`/`O_NOFOLLOW` never dereferences
/// a trailing-slash directory symlink.
#[must_use]
pub fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end]))
}

/// Validates absolute path syntax, rejecting empty paths, NUL/control bytes, `.`, and `..`.
fn validate_capture_path_syntax(path: &Path, label: &str) -> Result<(), CaptureError> {
    let raw = path.as_os_str().as_bytes();
    if raw.is_empty() {
        return Err(CaptureError::InvalidPath(format!(
            "{label} cannot be empty"
        )));
    }
    if raw.iter().any(|&b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(CaptureError::InvalidPath(format!(
            "{label} must not contain NUL or control characters"
        )));
    }
    if !path.is_absolute() {
        return Err(CaptureError::InvalidPath(format!(
            "{label} '{}' must be an absolute path",
            path.display()
        )));
    }
    let Some(utf8) = path.to_str() else {
        return Err(CaptureError::InvalidPath(format!(
            "{label} must be valid UTF-8"
        )));
    };
    if utf8.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(CaptureError::InvalidPath(format!(
            "{label} '{utf8}' must not contain '.' or '..' segments"
        )));
    }
    Ok(())
}

/// Rejects `.`/`..` segments and any symlink along `path`, permitting only macOS top-level
/// `/tmp` and `/var` system links when they appear strictly as non-terminal ancestors.
fn validate_no_symlinks_in_capture_path(path: &Path) -> Result<(), CaptureError> {
    validate_capture_path_syntax(path, "capture path")?;
    let mut current = PathBuf::new();
    let components: Vec<Component<'_>> = path.components().collect();
    for (idx, comp) in components.iter().enumerate() {
        match comp {
            Component::RootDir => current.push("/"),
            Component::Normal(seg) => {
                current.push(seg);
                let is_terminal = idx + 1 == components.len();
                match fs::symlink_metadata(&current) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        let is_macos_root_syslink = cfg!(target_os = "macos")
                            && !is_terminal
                            && idx == 1
                            && matches!(seg.as_bytes(), b"tmp" | b"var");
                        if !is_macos_root_syslink {
                            return Err(CaptureError::PermissionDenied(format!(
                                "path component '{}' must not be a symlink",
                                current.display()
                            )));
                        }
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(CaptureError::Io(err)),
                }
            }
            Component::CurDir | Component::ParentDir => {
                return Err(CaptureError::InvalidPath(format!(
                    "path '{}' must not contain '.' or '..' segments",
                    path.display()
                )));
            }
            Component::Prefix(_) => {
                return Err(CaptureError::InvalidPath(format!(
                    "unsupported path prefix in '{}'",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn validate_capture_prefix(prefix: &str) -> Result<(), CaptureError> {
    if prefix.is_empty() || prefix.len() > 64 {
        return Err(CaptureError::InvalidPath(format!(
            "capture prefix '{prefix}' must be 1..=64 ASCII characters"
        )));
    }
    if !prefix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(CaptureError::InvalidPath(format!(
            "capture prefix '{prefix}' must contain only [A-Za-z0-9_-]"
        )));
    }
    Ok(())
}

/// Opens an existing directory with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
fn open_capture_dir_nofollow(dir: &Path, label: &str) -> Result<OwnedFd, CaptureError> {
    let clean = strip_trailing_slashes(dir);
    let cpath = CString::new(clean.as_os_str().as_bytes()).map_err(|_| {
        CaptureError::InvalidPath(format!("{label} '{}' contains NUL byte", clean.display()))
    })?;
    // SAFETY: `open` with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` opens a
    // non-symlink directory FD without following symlinks and needs no mode argument.
    let raw_fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Err(CaptureError::NotFound(format!(
                "{label} '{}' does not exist",
                clean.display()
            )));
        }
        if err.raw_os_error() == Some(libc::ELOOP) || err.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(CaptureError::PermissionDenied(format!(
                "{label} '{}' is a symlink or not a directory",
                clean.display()
            )));
        }
        return Err(CaptureError::PermissionDenied(format!(
            "{label} '{}' failed O_NOFOLLOW open: {err}",
            clean.display()
        )));
    }
    // SAFETY: `raw_fd` is a fresh open directory descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
}

fn fstat_fd(fd: &OwnedFd) -> Result<libc::stat, CaptureError> {
    // SAFETY: `libc::stat` is a plain C struct safe to zero-initialize before `fstat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a live owned descriptor and `st` is writable.
    if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
        return Err(CaptureError::Io(io::Error::last_os_error()));
    }
    Ok(st)
}

fn validate_existing_capture_dir(dir: &Path) -> Result<Option<u32>, CaptureError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(CaptureError::PermissionDenied(format!(
                    "capture directory '{}' must be a regular non-symlink directory",
                    dir.display()
                )));
            }
            let euid = crate::transport::current_euid();
            if meta.uid() != euid {
                return Err(CaptureError::PermissionDenied(format!(
                    "capture directory '{}' is owned by uid {}, expected {euid}",
                    dir.display(),
                    meta.uid()
                )));
            }
            let mode = meta.permissions().mode() & 0o7777;
            if (mode & 0o7000) != 0 {
                return Err(CaptureError::PermissionDenied(format!(
                    "capture directory '{}' has disallowed special mode bits (mode {:04o})",
                    dir.display(),
                    mode
                )));
            }
            if (mode & 0o022) != 0 {
                return Err(CaptureError::PermissionDenied(format!(
                    "capture directory '{}' is group/world-writable (mode {:04o}); inspect contents and run `chmod 0700 '{}'`",
                    dir.display(),
                    mode,
                    dir.display()
                )));
            }
            Ok(Some(mode))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CaptureError::PermissionDenied(format!(
            "cannot inspect capture directory '{}': {err}",
            dir.display()
        ))),
    }
}

fn map_sqlite_fs_err(err: CtlError) -> CaptureError {
    match err {
        CtlError::Io { source, .. } if source.kind() != io::ErrorKind::PermissionDenied => {
            CaptureError::Io(source)
        }
        other => CaptureError::PermissionDenied(other.to_string()),
    }
}

fn ensure_private_capture_dir(dir: &Path) -> Result<(), CaptureError> {
    let clean = strip_trailing_slashes(dir);
    validate_no_symlinks_in_capture_path(&clean)?;
    crate::sqlite_fs::ensure_dir_0700(&clean).map_err(map_sqlite_fs_err)
}

/// Inspects `${OWO_HOME}`, `${OWO_HOME}/global`, and `${OWO_HOME}/global/captures` using the
/// exact same ancestor-symlink and non-group/world-writable (`0o022`) security policy as
/// [`ensure_captures_dir`].
#[must_use]
pub fn inspect_captures_dir(owo_home: &Path) -> CapturesDirHealth {
    let clean_home = strip_trailing_slashes(owo_home);
    if let Err(err) = validate_no_symlinks_in_capture_path(&clean_home) {
        return CapturesDirHealth::Fail {
            detail: err.to_string(),
        };
    }

    let global_dir = clean_home.join("global");
    let captures_dir = global_dir.join("captures");

    for ancestor in [&clean_home, &global_dir] {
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

/// Ensures `${OWO_HOME}/global/captures` exists with `0700` permissions, owner UID match,
/// non-group/world-writable (`0o022`) and special-bit-free (`0o7000`) ancestors, and zero symlinks.
pub fn ensure_captures_dir(owo_home: &Path) -> Result<PathBuf, CaptureError> {
    let root = strip_trailing_slashes(owo_home);
    ensure_private_capture_dir(&root)?;
    let global_dir = root.join("global");
    ensure_private_capture_dir(&global_dir)?;
    let captures_dir = global_dir.join("captures");
    ensure_private_capture_dir(&captures_dir)?;
    Ok(captures_dir)
}

/// Validates a caller-supplied external `--out` path without creating, modifying, or truncating
/// any file.
///
/// Rejects relative paths, `.`/`..`, control/NUL bytes, non-`.png` extensions, target or ancestor
/// symlinks (outside macOS top-level `/tmp`/`/var`), missing or world-writable parent directories,
/// and existing symlink/non-regular target entries.
pub fn validate_capture_out_path(raw: &str) -> Result<PathBuf, CaptureError> {
    validate_artifact_path(raw)
        .map_err(|err| CaptureError::InvalidPath(format!("invalid out_path: {err}")))?;
    let target = PathBuf::from(raw);
    validate_no_symlinks_in_capture_path(&target)?;

    let is_png = target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if !is_png {
        return Err(CaptureError::InvalidPath(format!(
            "out_path '{}' must end with .png",
            target.display()
        )));
    }

    let parent = target.parent().ok_or_else(|| {
        CaptureError::InvalidPath(format!(
            "out_path '{}' must have a parent directory",
            target.display()
        ))
    })?;
    let parent_fd = open_capture_dir_nofollow(parent, "out_path parent")?;
    let parent_st = fstat_fd(&parent_fd)?;
    if (parent_st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(CaptureError::PermissionDenied(format!(
            "out_path parent '{}' must be a non-symlink directory",
            parent.display()
        )));
    }
    if (parent_st.st_mode & libc::S_IWOTH) != 0 {
        return Err(CaptureError::PermissionDenied(format!(
            "out_path parent '{}' is world-writable",
            parent.display()
        )));
    }

    let file_name = target.file_name().ok_or_else(|| {
        CaptureError::InvalidPath(format!("out_path '{}' must include a filename", target.display()))
    })?;
    let name_c = CString::new(file_name.as_bytes()).map_err(|_| {
        CaptureError::InvalidPath(format!("out_path '{}' filename contains NUL byte", target.display()))
    })?;
    verify_target_slot_nofollow(parent_fd.as_raw_fd(), &name_c, &target)?;

    Ok(target)
}

/// Allocates a unique `0600` staged PNG file strictly inside `${OWO_HOME}/global/captures/`.
pub fn allocate_staged_capture_path(
    owo_home: &Path,
    prefix: &str,
    avoid_target: Option<&Path>,
) -> Result<PathBuf, CaptureError> {
    validate_capture_prefix(prefix)?;
    let captures_dir = ensure_captures_dir(owo_home)?;
    let ts_ms = now_unix_ms();
    let pid = std::process::id();

    for _ in 0..16 {
        let seq = CAPTURE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = captures_dir.join(format!("{prefix}-{ts_ms}-{pid}-{seq}.png"));
        if avoid_target.is_some_and(|dest| dest == candidate) {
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
                        CaptureError::Io(err)
                    })?;
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(CaptureError::Io(err)),
        }
    }
    Err(CaptureError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "exhausted retries allocating unique staged capture PNG path",
    )))
}

fn verify_target_slot_nofollow(
    target_parent_fd: i32,
    target_name: &CString,
    target_display: &Path,
) -> Result<(), CaptureError> {
    // SAFETY: `st` is zero-initialized and populated by `fstatat` with `AT_SYMLINK_NOFOLLOW`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            target_parent_fd,
            target_name.as_ptr(),
            &raw mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(CaptureError::PermissionDenied(format!(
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
    Err(CaptureError::PermissionDenied(format!(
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
) -> Result<(), CaptureError> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = CAPTURE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_str = format!(".owo-capture-promote-{pid}-{seq}.tmp");
        let tmp_name = CString::new(tmp_str.as_bytes()).map_err(|_| {
            CaptureError::InvalidPath("generated promote temp filename contained NUL byte".into())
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
            return Err(CaptureError::PermissionDenied(format!(
                "failed creating atomic promotion temp file for '{}': {err}",
                target_display.display()
            )));
        }

        // SAFETY: `raw_fd` is a fresh exclusively owned descriptor from `openat`.
        let mut file = unsafe { File::from_raw_fd(raw_fd) };
        let write_result = (|| -> Result<(), CaptureError> {
            file.set_permissions(Permissions::from_mode(0o600))?;
            file.write_all(png_bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);

        if let Err(err) = write_result {
            // SAFETY: unlinks the temporary file created exclusively above in `target_parent_fd`.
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
            return Err(CaptureError::PermissionDenied(format!(
                "failed atomically promoting screenshot to '{}': {err}",
                target_display.display()
            )));
        }
        // SAFETY: best-effort durability sync on verified parent directory FD.
        unsafe {
            let _ = libc::fsync(target_parent_fd);
        }
        return Ok(());
    }

    Err(CaptureError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "exhausted retries allocating atomic promotion temp file",
    )))
}

/// Atomically writes `bytes` to `dest` with mode `0600` using pinned `O_NOFOLLOW` directory FDs.
///
/// Rejects relative paths, `.`/`..`, ancestor or target symlinks (outside macOS top-level
/// `/tmp`/`/var`), missing parents (never creates or `chmod`s the parent), group/world-writable
/// (`0o022`) or special-bit (`0o7000`) parents, and existing symlink/directory/FIFO/socket targets.
pub fn write_atomic_0600_nofollow(dest: &Path, bytes: &[u8]) -> Result<(), CaptureError> {
    validate_no_symlinks_in_capture_path(dest)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            CaptureError::InvalidPath(format!(
                "capture path '{}' must have a parent directory",
                dest.display()
            ))
        })?;
    let file_name = dest.file_name().ok_or_else(|| {
        CaptureError::InvalidPath(format!(
            "capture path '{}' must include a filename",
            dest.display()
        ))
    })?;
    let name_c = CString::new(file_name.as_bytes()).map_err(|_| {
        CaptureError::InvalidPath(format!(
            "capture path '{}' filename contains NUL byte",
            dest.display()
        ))
    })?;

    let parent_fd = open_capture_dir_nofollow(parent, "capture parent directory")?;
    let parent_st = fstat_fd(&parent_fd)?;
    if (parent_st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(CaptureError::PermissionDenied(format!(
            "capture parent '{}' is not a directory",
            parent.display()
        )));
    }
    let parent_mode = parent_st.st_mode & 0o7777;
    if (parent_mode & 0o7000) != 0 {
        return Err(CaptureError::PermissionDenied(format!(
            "capture parent '{}' has disallowed special mode bits (mode {parent_mode:04o}); inspect contents and run `chmod 0700 '{}'`",
            parent.display(),
            parent.display()
        )));
    }
    if (parent_mode & 0o022) != 0 {
        return Err(CaptureError::PermissionDenied(format!(
            "capture parent '{}' is group/world-writable (mode {parent_mode:04o}); inspect contents and run `chmod 0700 '{}'`",
            parent.display(),
            parent.display()
        )));
    }

    verify_target_slot_nofollow(parent_fd.as_raw_fd(), &name_c, dest)?;
    promote_via_dirfd_temp_rename(parent_fd.as_raw_fd(), &name_c, dest, bytes)
}

/// Atomically promotes a validated `0600` staged PNG from `${OWO_HOME}/global/captures/` to an
/// approved caller `target` path using verified `O_NOFOLLOW` directory FDs.
pub fn promote_staged_png(
    staged_path: &Path,
    target: &Path,
    png_bytes: &[u8],
) -> Result<(), CaptureError> {
    validate_no_symlinks_in_capture_path(target)?;
    let staged_parent = staged_path.parent().ok_or_else(|| {
        CaptureError::InvalidPath(format!(
            "staged capture path '{}' missing parent directory",
            staged_path.display()
        ))
    })?;
    let staged_file_name = staged_path.file_name().ok_or_else(|| {
        CaptureError::InvalidPath(format!(
            "staged capture path '{}' missing filename",
            staged_path.display()
        ))
    })?;
    let target_parent = target.parent().ok_or_else(|| {
        CaptureError::InvalidPath(format!(
            "out_path '{}' must have a parent directory",
            target.display()
        ))
    })?;
    let target_file_name = target.file_name().ok_or_else(|| {
        CaptureError::InvalidPath(format!(
            "out_path '{}' must have a filename",
            target.display()
        ))
    })?;

    let staged_name_c = CString::new(staged_file_name.as_bytes())
        .map_err(|_| CaptureError::InvalidPath("staged filename contains NUL byte".into()))?;
    let target_name_c = CString::new(target_file_name.as_bytes())
        .map_err(|_| CaptureError::InvalidPath("out_path filename contains NUL byte".into()))?;

    let staged_parent_fd = open_capture_dir_nofollow(staged_parent, "captures directory")?;
    let target_parent_fd = open_capture_dir_nofollow(target_parent, "out_path parent")?;

    // SAFETY: `libc::stat` is a plain C struct safe to zero-initialize before `fstatat`.
    let mut staged_st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `staged_parent_fd` is an open directory FD and `staged_name_c` is NUL-terminated.
    if unsafe {
        libc::fstatat(
            staged_parent_fd.as_raw_fd(),
            staged_name_c.as_ptr(),
            &raw mut staged_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(CaptureError::NotFound(format!(
            "staged capture '{}' missing before promotion: {}",
            staged_path.display(),
            io::Error::last_os_error()
        )));
    }
    if (staged_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(CaptureError::PermissionDenied(format!(
            "staged capture '{}' is not a regular file",
            staged_path.display()
        )));
    }
    let euid = crate::transport::current_euid();
    if staged_st.st_uid != euid {
        return Err(CaptureError::PermissionDenied(format!(
            "staged capture '{}' is owned by uid {}, expected {euid}",
            staged_path.display(),
            staged_st.st_uid
        )));
    }

    // Re-verify parent directory is not world-writable at promotion time (closes TOCTOU).
    let parent_st = fstat_fd(&target_parent_fd)?;
    if (parent_st.st_mode & libc::S_IWOTH) != 0 {
        return Err(CaptureError::PermissionDenied(format!(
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
        // SAFETY: best-effort durability sync on verified target parent directory FD.
        unsafe {
            let _ = libc::fsync(target_parent_fd.as_raw_fd());
        }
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
        // SAFETY: unlinks the verified staged regular file inside pinned `staged_parent_fd`.
        unsafe {
            let _ = libc::unlinkat(staged_parent_fd.as_raw_fd(), staged_name_c.as_ptr(), 0);
        }
        return Ok(());
    }

    Err(CaptureError::PermissionDenied(format!(
        "failed promoting staged screenshot to '{}': {err}",
        target.display()
    )))
}

/// Removes a regular non-symlink file best-effort (used for staging cleanup on error/EXDEV).
fn remove_regular_file_best_effort(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let _ = fs::remove_file(path);
    }
}

/// Validates PNG bytes strictly with default [`CAPTURE_MAX_PNG_DIM`].
pub fn validate_png_bytes(bytes: &[u8]) -> Result<ValidatedPng, CaptureError> {
    validate_png_bytes_with_max_dim(bytes, CAPTURE_MAX_PNG_DIM)
}

/// Validates PNG bytes strictly:
/// - `<= 16 MiB`
/// - PNG magic `\x89PNG\r\n\x1a\n`
/// - First chunk is unique 13-byte `IHDR` with `width` and `height` in `1..=max_dim`
/// - Every chunk CRC-32 matches [`crate::hash::crc32`]
/// - At least one `IDAT` chunk present, ending with zero-length `IEND` and zero trailing bytes
/// - Computes lowercase hex SHA-256 digest
pub fn validate_png_bytes_with_max_dim(
    bytes: &[u8],
    max_dim: u32,
) -> Result<ValidatedPng, CaptureError> {
    if bytes.len() > CAPTURE_MAX_PNG_BYTES {
        return Err(CaptureError::InvalidPng(format!(
            "PNG size {} exceeds {} byte cap",
            bytes.len(),
            CAPTURE_MAX_PNG_BYTES
        )));
    }
    if bytes.len() < CAPTURE_PNG_MAGIC.len() + 25 {
        return Err(CaptureError::InvalidPng(
            "PNG payload is truncated or too small".to_owned(),
        ));
    }
    if bytes[..CAPTURE_PNG_MAGIC.len()] != CAPTURE_PNG_MAGIC {
        return Err(CaptureError::InvalidPng(
            "invalid PNG magic header".to_owned(),
        ));
    }

    let mut offset = CAPTURE_PNG_MAGIC.len();
    let mut ihdr_dims: Option<(u32, u32)> = None;
    let mut saw_idat = false;
    let mut saw_iend = false;

    while offset < bytes.len() {
        let Some(header_end) = offset.checked_add(8) else {
            return Err(CaptureError::InvalidPng(
                "PNG chunk offset overflow".to_owned(),
            ));
        };
        if header_end > bytes.len() {
            return Err(CaptureError::InvalidPng(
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
            .map_err(|_| CaptureError::InvalidPng("PNG chunk length overflow".to_owned()))?;
        let chunk_type = &bytes[offset + 4..offset + 8];

        let Some(data_end) = header_end.checked_add(chunk_len) else {
            return Err(CaptureError::InvalidPng(
                "PNG chunk data overflow".to_owned(),
            ));
        };
        let Some(crc_end) = data_end.checked_add(4) else {
            return Err(CaptureError::InvalidPng(
                "PNG chunk CRC overflow".to_owned(),
            ));
        };
        if crc_end > bytes.len() {
            return Err(CaptureError::InvalidPng(
                "truncated PNG chunk data or CRC".to_owned(),
            ));
        }

        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        let computed_crc = crc32(&bytes[offset + 4..data_end]);
        if computed_crc != expected_crc {
            return Err(CaptureError::InvalidPng(
                "PNG chunk CRC-32 mismatch".to_owned(),
            ));
        }

        let data = &bytes[header_end..data_end];
        if ihdr_dims.is_none() {
            if chunk_type != b"IHDR" || chunk_len != 13 {
                return Err(CaptureError::InvalidPng(
                    "first PNG chunk must be a 13-byte IHDR".to_owned(),
                ));
            }
            let width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            let height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
            if !(1..=max_dim).contains(&width) || !(1..=max_dim).contains(&height) {
                return Err(CaptureError::InvalidPng(format!(
                    "PNG IHDR dimensions {width}x{height} outside 1..={max_dim}"
                )));
            }
            ihdr_dims = Some((width, height));
        } else if chunk_type == b"IHDR" {
            return Err(CaptureError::InvalidPng(
                "duplicate PNG IHDR chunk".to_owned(),
            ));
        } else if chunk_type == b"IDAT" {
            saw_idat = true;
        } else if chunk_type == b"IEND" {
            if chunk_len != 0 {
                return Err(CaptureError::InvalidPng(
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
        return Err(CaptureError::InvalidPng(
            "PNG missing IHDR chunk".to_owned(),
        ));
    };
    if !saw_idat {
        return Err(CaptureError::InvalidPng(
            "PNG missing IDAT image data chunk".to_owned(),
        ));
    }
    if !saw_iend {
        return Err(CaptureError::InvalidPng(
            "PNG missing IEND terminator chunk".to_owned(),
        ));
    }
    if offset != bytes.len() {
        return Err(CaptureError::InvalidPng(
            "unexpected trailing bytes after PNG IEND chunk".to_owned(),
        ));
    }

    Ok(ValidatedPng {
        width,
        height,
        sha256: sha256_hex(bytes),
    })
}

/// Opens a staged PNG via `O_NOFOLLOW | O_NONBLOCK`, enforces regular file + `<= 16 MiB` + `0600`
/// on the opened FD, and validates the PNG structure and SHA-256.
pub fn read_and_validate_png_file_with_max_dim(
    path: &Path,
    max_dim: u32,
) -> Result<(ValidatedPng, Vec<u8>), CaptureError> {
    validate_no_symlinks_in_capture_path(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                CaptureError::NotFound(format!("capture PNG '{}' not found: {err}", path.display()))
            } else {
                CaptureError::PermissionDenied(format!(
                    "failed opening capture PNG '{}': {err}",
                    path.display()
                ))
            }
        })?;

    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(CaptureError::PermissionDenied(format!(
            "capture PNG '{}' is not a regular file",
            path.display()
        )));
    }
    let euid = crate::transport::current_euid();
    if meta.uid() != euid {
        return Err(CaptureError::PermissionDenied(format!(
            "capture PNG '{}' is owned by uid {}, expected {euid}",
            path.display(),
            meta.uid()
        )));
    }
    let file_mode = meta.permissions().mode() & 0o7777;
    if (file_mode & 0o7000) != 0 {
        return Err(CaptureError::PermissionDenied(format!(
            "capture PNG '{}' has disallowed special mode bits (mode {:04o})",
            path.display(),
            file_mode
        )));
    }
    if (file_mode & 0o022) != 0 {
        return Err(CaptureError::PermissionDenied(format!(
            "capture PNG '{}' is group/world-writable (mode {:04o}); inspect contents and run `chmod 0600 '{}'`",
            path.display(),
            file_mode,
            path.display()
        )));
    }
    if meta.len() > u64::try_from(CAPTURE_MAX_PNG_BYTES).unwrap_or(u64::MAX) {
        return Err(CaptureError::InvalidPng(format!(
            "capture PNG '{}' size {} exceeds {} byte cap",
            path.display(),
            meta.len(),
            CAPTURE_MAX_PNG_BYTES
        )));
    }

    let mut bytes = Vec::new();
    let cap = u64::try_from(CAPTURE_MAX_PNG_BYTES + 1).unwrap_or(u64::MAX);
    (&file).take(cap).read_to_end(&mut bytes)?;

    let validated = validate_png_bytes_with_max_dim(&bytes, max_dim)?;

    // Tighten to 0600 on the opened inode ONLY after UID and PNG validation succeed
    // (never chmod arbitrary non-PNG or foreign-owned files on error).
    if file_mode != 0o600 {
        file.set_permissions(Permissions::from_mode(0o600))?;
    }
    Ok((validated, bytes))
}

/// Full 3-step capture policy (Stage -> Validate -> Promote) for in-process Rust producers:
/// 1. Upfront external `--out` and PNG payload validation (zero files touched on invalid inputs).
/// 2. Atomic `0600` staging inside `${OWO_HOME}/global/captures/`.
/// 3. On-disk `O_NOFOLLOW` `0600` owner-UID and byte-equality verification.
/// 4. Atomic `0600` promotion to `requested_out_path` when supplied (cleaning up staging on success/error).
pub fn stage_validate_and_promote_png(
    owo_home: &Path,
    prefix: &str,
    png_bytes: &[u8],
    requested_out_path: Option<&str>,
    max_dim: u32,
) -> Result<(PathBuf, ValidatedPng), CaptureError> {
    validate_capture_prefix(prefix)?;
    let target = match requested_out_path {
        Some(raw) => Some(validate_capture_out_path(raw)?),
        None => None,
    };

    // Validate PNG bytes once before touching disk so malformed renders never write a file.
    let validated = validate_png_bytes_with_max_dim(png_bytes, max_dim)?;

    let captures_dir = ensure_captures_dir(owo_home)?;
    let stage_prefix = if target.is_some() {
        format!("{prefix}-stage")
    } else {
        prefix.to_owned()
    };
    let ts_ms = now_unix_ms();
    let pid = std::process::id();
    let mut staged_path = None;
    for _ in 0..16 {
        let seq = CAPTURE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = captures_dir.join(format!("{stage_prefix}-{ts_ms}-{pid}-{seq}.png"));
        if target.as_deref() == Some(candidate.as_path()) {
            continue;
        }
        if fs::symlink_metadata(&candidate).is_err() {
            staged_path = Some(candidate);
            break;
        }
    }
    let staged_path = staged_path.ok_or_else(|| {
        CaptureError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted retries allocating unique staged capture PNG path",
        ))
    })?;
    let mut staged_guard = StagedCaptureGuard::new(staged_path.clone());

    let staged_name = staged_path.file_name().ok_or_else(|| {
        CaptureError::InvalidPath(format!(
            "staged capture path '{}' missing filename",
            staged_path.display()
        ))
    })?;
    let staged_name_c = CString::new(staged_name.as_bytes())
        .map_err(|_| CaptureError::InvalidPath("staged filename contains NUL byte".into()))?;
    let staged_dir_fd = open_capture_dir_nofollow(&captures_dir, "captures directory")?;
    promote_via_dirfd_temp_rename(
        staged_dir_fd.as_raw_fd(),
        &staged_name_c,
        &staged_path,
        png_bytes,
    )?;

    // Verify staged inode is regular, owned by euid, mode 0600, and matches validated bytes
    // (single SHA-256 across the entire pipeline).
    let staged_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&staged_path)
        .map_err(|err| {
            CaptureError::PermissionDenied(format!(
                "failed re-opening staged capture '{}': {err}",
                staged_path.display()
            ))
        })?;
    let meta = staged_file.metadata()?;
    let euid = crate::transport::current_euid();
    if !meta.is_file() || meta.uid() != euid || (meta.permissions().mode() & 0o7777) != 0o600 {
        return Err(CaptureError::PermissionDenied(format!(
            "staged capture '{}' failed inode/mode verification",
            staged_path.display()
        )));
    }
    let mut on_disk = Vec::with_capacity(png_bytes.len());
    let cap = u64::try_from(CAPTURE_MAX_PNG_BYTES + 1).unwrap_or(u64::MAX);
    (&staged_file).take(cap).read_to_end(&mut on_disk)?;
    if on_disk != png_bytes {
        return Err(CaptureError::InvalidPng(format!(
            "staged capture '{}' diverged on disk during verification",
            staged_path.display()
        )));
    }

    if let Some(dest) = target {
        promote_staged_png(&staged_path, &dest, &on_disk)?;
        staged_guard.disarm();
        return Ok((dest, validated));
    }

    staged_guard.disarm();
    Ok((staged_path, validated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn synthetic_png(width: u32, height: u32) -> Vec<u8> {
        fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
            let len = u32::try_from(data.len()).unwrap_or(0);
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(chunk_type);
            out.extend_from_slice(data);
            let mut crc_input = Vec::with_capacity(4 + data.len());
            crc_input.extend_from_slice(chunk_type);
            crc_input.extend_from_slice(data);
            let crc_val = crc32(&crc_input);
            out.extend_from_slice(&crc_val.to_be_bytes());
        }

        let mut out = Vec::new();
        out.extend_from_slice(&CAPTURE_PNG_MAGIC);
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

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(label: &str) -> Result<Self, Box<dyn std::error::Error>> {
            let seq = CAPTURE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "owo-ctl-cap-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir)?;
            fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
            Ok(Self(dir))
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn stage_validate_and_promote_supports_default_and_external_out_with_zero_leftovers()
    -> TestResult {
        let root = TempRoot::new("promote")?;
        let owo_home = root.0.join("owo");
        let approved = root.0.join("approved");
        fs::create_dir_all(&approved)?;
        fs::set_permissions(&approved, Permissions::from_mode(0o700))?;

        let png = synthetic_png(320, 200);
        let expected_sha = sha256_hex(&png);

        // 1. Default capture stays inside <owo_home>/global/captures/ with mode 0600.
        let (default_path, v1) =
            stage_validate_and_promote_png(&owo_home, "mux", &png, None, CAPTURE_MAX_PNG_DIM)?;
        let captures_dir = owo_home.join("global/captures");
        assert_eq!(default_path.parent(), Some(captures_dir.as_path()));
        assert_eq!(v1.width, 320);
        assert_eq!(v1.height, 200);
        assert_eq!(v1.sha256, expected_sha);
        assert_eq!(
            fs::symlink_metadata(&default_path)?.permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::symlink_metadata(&captures_dir)?.permissions().mode() & 0o777,
            0o700
        );
        let count_before = fs::read_dir(&captures_dir)?.count();

        // 2. External approved --out stages in captures/, validates, promotes 0600, cleans up stage.
        let ext_target = approved.join("shot.png");
        let (promoted_path, v2) = stage_validate_and_promote_png(
            &owo_home,
            "mux",
            &png,
            Some(&ext_target.to_string_lossy()),
            CAPTURE_MAX_PNG_DIM,
        )?;
        assert_eq!(promoted_path, ext_target);
        assert_eq!(v2.sha256, expected_sha);
        assert_eq!(fs::read(&ext_target)?, png);
        assert_eq!(
            fs::symlink_metadata(&ext_target)?.permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_dir(&captures_dir)?.count(),
            count_before,
            "external promotion must leave zero staging files in global/captures/"
        );

        Ok(())
    }

    #[test]
    fn unsafe_out_paths_and_corrupt_png_fail_closed_without_creating_or_modifying_target()
    -> TestResult {
        let root = TempRoot::new("reject")?;
        let owo_home = root.0.join("owo");
        let approved = root.0.join("approved");
        fs::create_dir_all(&approved)?;
        fs::set_permissions(&approved, Permissions::from_mode(0o700))?;

        let existing = approved.join("keep.png");
        let original = synthetic_png(16, 16);
        fs::write(&existing, &original)?;

        // Symlink target
        let sym_target = approved.join("sym.png");
        symlink(&existing, &sym_target)?;
        assert!(
            stage_validate_and_promote_png(
                &owo_home,
                "mux",
                &synthetic_png(64, 64),
                Some(&sym_target.to_string_lossy()),
                CAPTURE_MAX_PNG_DIM
            )
            .is_err()
        );
        assert_eq!(fs::read(&existing)?, original);

        // Intermediate ancestor symlink: <root>/link_anc/sub/shot.png
        let real_sub = root.0.join("real_anc/sub");
        fs::create_dir_all(&real_sub)?;
        let link_anc = root.0.join("link_anc");
        symlink(root.0.join("real_anc"), &link_anc)?;
        let anc_escape = link_anc.join("sub/shot.png");
        assert!(
            stage_validate_and_promote_png(
                &owo_home,
                "mux",
                &synthetic_png(64, 64),
                Some(&anc_escape.to_string_lossy()),
                CAPTURE_MAX_PNG_DIM
            )
            .is_err()
        );
        assert!(!real_sub.join("shot.png").exists());

        // Traversal, dot segment, relative, non-.png, world-writable parent
        let world_dir = root.0.join("world");
        fs::create_dir_all(&world_dir)?;
        fs::set_permissions(&world_dir, Permissions::from_mode(0o777))?;
        for bad in [
            format!("{}/../escape.png", approved.display()),
            format!("{}/./dot.png", approved.display()),
            "relative/shot.png".to_owned(),
            approved.join("shot.jpg").to_string_lossy().into_owned(),
            world_dir.join("shot.png").to_string_lossy().into_owned(),
        ] {
            assert!(
                stage_validate_and_promote_png(
                    &owo_home,
                    "mux",
                    &synthetic_png(64, 64),
                    Some(&bad),
                    CAPTURE_MAX_PNG_DIM
                )
                .is_err(),
                "must fail closed for '{bad}'"
            );
        }
        assert!(!world_dir.join("shot.png").exists());
        assert!(
            !owo_home.join("global/captures").exists(),
            "rejected --out paths must fail BEFORE creating captures dir or staging files"
        );

        // Corrupt PNG must fail without modifying existing target or leaving staging files
        assert!(
            stage_validate_and_promote_png(
                &owo_home,
                "mux",
                b"not-a-png",
                Some(&existing.to_string_lossy()),
                CAPTURE_MAX_PNG_DIM
            )
            .is_err()
        );
        assert_eq!(fs::read(&existing)?, original);

        // Invalid prefix must fail closed before creating directories.
        for bad_prefix in ["", "../escape", "a/b", "bad.prefix"] {
            assert!(
                stage_validate_and_promote_png(
                    &owo_home,
                    bad_prefix,
                    &synthetic_png(16, 16),
                    None,
                    CAPTURE_MAX_PNG_DIM
                )
                .is_err(),
                "invalid prefix '{bad_prefix}' must fail closed"
            );
        }

        // Non-PNG 0644 file must NOT have its permissions mutated when read_and_validate fails.
        let plain_txt = approved.join("note.png");
        fs::write(&plain_txt, b"not a png payload")?;
        fs::set_permissions(&plain_txt, Permissions::from_mode(0o644))?;
        assert!(read_and_validate_png_file_with_max_dim(&plain_txt, CAPTURE_MAX_PNG_DIM).is_err());
        assert_eq!(
            fs::symlink_metadata(&plain_txt)?.permissions().mode() & 0o7777,
            0o644,
            "failed PNG validation must never chmod non-PNG files"
        );

        // Missing parent directory maps to CaptureError::NotFound (not PermissionDenied).
        let missing_parent = root.0.join("does-not-exist/shot.png");
        let missing_err = validate_capture_out_path(&missing_parent.to_string_lossy());
        assert!(
            matches!(missing_err, Err(CaptureError::NotFound(_))),
            "expected NotFound for missing parent dir, got {missing_err:?}"
        );

        // EXDEV dirfd temp+rename helper overwrites regular target 0600 and refuses symlink target.
        let parent_fd = open_capture_dir_nofollow(&approved, "approved")?;
        let new_bytes = synthetic_png(40, 30);
        let existing_name = CString::new("keep.png")?;
        promote_via_dirfd_temp_rename(
            parent_fd.as_raw_fd(),
            &existing_name,
            &existing,
            &new_bytes,
        )?;
        assert_eq!(fs::read(&existing)?, new_bytes);
        assert_eq!(
            fs::symlink_metadata(&existing)?.permissions().mode() & 0o7777,
            0o600
        );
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

        Ok(())
    }

    #[test]
    fn ensure_captures_dir_and_inspect_fail_closed_on_group_writable_0775_dir() -> TestResult {
        let root = TempRoot::new("group-writable")?;
        let owo_home = root.0.join("owo");
        let cap_dir = ensure_captures_dir(&owo_home)?;

        // Safe non-writable 0750 -> Warn and auto-tightens to 0700.
        fs::set_permissions(&cap_dir, Permissions::from_mode(0o750))?;
        assert!(matches!(
            inspect_captures_dir(&owo_home),
            CapturesDirHealth::Warn { .. }
        ));
        let _ = ensure_captures_dir(&owo_home)?;
        assert_eq!(
            fs::symlink_metadata(&cap_dir)?.permissions().mode() & 0o777,
            0o700
        );

        // Group-writable 0775 (mode & 0o022 != 0) must fail closed without chmod.
        fs::set_permissions(&cap_dir, Permissions::from_mode(0o775))?;
        assert!(matches!(
            inspect_captures_dir(&owo_home),
            CapturesDirHealth::Fail { ref detail }
                if detail.contains("group/world-writable") && detail.contains("chmod 0700")
        ));
        assert!(matches!(
            ensure_captures_dir(&owo_home),
            Err(CaptureError::PermissionDenied(ref msg))
                if msg.contains("group/world-writable") && msg.contains("chmod 0700")
        ));
        assert_eq!(
            fs::symlink_metadata(&cap_dir)?.permissions().mode() & 0o7777,
            0o775,
            "fail-closed must not chmod group-writable captures dir"
        );
        fs::set_permissions(&cap_dir, Permissions::from_mode(0o700))?;

        // Valid staged PNG tampered to 0664/0666 fails closed without chmod; 0644 tightens to 0600.
        let png = synthetic_png(32, 24);
        for bad_mode in [0o664_u32, 0o666_u32] {
            let p = cap_dir.join(format!("tampered-{bad_mode:o}.png"));
            fs::write(&p, &png)?;
            fs::set_permissions(&p, Permissions::from_mode(bad_mode))?;
            assert!(matches!(
                read_and_validate_png_file_with_max_dim(&p, CAPTURE_MAX_PNG_DIM),
                Err(CaptureError::PermissionDenied(ref msg))
                    if msg.contains("group/world-writable") && msg.contains("chmod 0600")
            ));
            assert_eq!(
                fs::symlink_metadata(&p)?.permissions().mode() & 0o7777,
                bad_mode,
                "fail-closed must not chmod tampered staged PNG"
            );
        }
        let safe_png = cap_dir.join("safe-0644.png");
        fs::write(&safe_png, &png)?;
        fs::set_permissions(&safe_png, Permissions::from_mode(0o644))?;
        let (validated, bytes) =
            read_and_validate_png_file_with_max_dim(&safe_png, CAPTURE_MAX_PNG_DIM)?;
        assert_eq!((validated.width, validated.height), (32, 24));
        assert_eq!(bytes, png);
        assert_eq!(
            fs::symlink_metadata(&safe_png)?.permissions().mode() & 0o7777,
            0o600
        );

        Ok(())
    }
}
