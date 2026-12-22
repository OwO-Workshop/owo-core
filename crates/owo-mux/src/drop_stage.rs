//! Fail-closed private staging for transient macOS screenshot drags and pasteboard images
//! (`OwO-Workshop/owo-core#445`).
//!
//! When a user drags a floating macOS screenshot thumbnail
//! (`/var/folders/.../TemporaryItems/NSIRD_screencaptureui_*`) or a pasteboard image
//! (`public.png` / `public.tiff` / `NSFilePromiseReceiver`) into `OwO Mux`, any transient
//! read grant belongs only to `OwO Mux.app` — not to `owo-ptyd` child shells or coding
//! agents. This module stages transient screenshots atomically with `0600` permissions
//! inside `<owo_home>/products/mux/drops/` (`0700`) with bounded retention cleanup, while
//! leaving regular workspace / Desktop / Downloads file paths completely untouched.

use std::ffi::{CStr, CString};
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::render_target::RenderError;

/// Default maximum number of managed staged drop files kept in `products/mux/drops/`.
pub const DEFAULT_MAX_DROP_FILES: usize = 64;

/// Default cumulative byte ceiling across all managed staged drops (`128 MiB`).
pub const DEFAULT_MAX_DROP_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

/// Default maximum age for staged drops before pruning (`7 days`).
pub const DEFAULT_MAX_DROP_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Default single-drop size ceiling (`64 MiB`) to prevent OOM or disk exhaustion.
pub const DEFAULT_MAX_DROP_FILE_BYTES: usize = 64 * 1024 * 1024;

const MANAGED_DROP_PREFIX: &str = "screenshot-";
const TEMP_FILE_PREFIX: &str = ".owo-drop-";
const PROMISE_DIR_PREFIX: &str = ".promise-";
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);
const MAX_CLEANUP_DEPTH: usize = 16;

static DROP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Bounded retention and size policy for `<owo_home>/products/mux/drops/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropRetentionConfig {
    pub max_files: usize,
    pub max_total_bytes: u64,
    pub max_age: Duration,
    pub max_file_bytes: usize,
}

impl Default for DropRetentionConfig {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_DROP_FILES,
            max_total_bytes: DEFAULT_MAX_DROP_TOTAL_BYTES,
            max_age: DEFAULT_MAX_DROP_AGE,
            max_file_bytes: DEFAULT_MAX_DROP_FILE_BYTES,
        }
    }
}

/// Outcome of one-shot local path drop staging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageDropOutcome {
    /// Final shell-ready paths (passthrough regular paths + newly staged drop paths).
    pub paths: Vec<String>,
    /// Number of transient screenshot paths that could not be staged directly or via image fallback.
    pub unresolved_transients: usize,
}

fn has_dot_or_dotdot_segment(path: &Path) -> bool {
    path.as_os_str()
        .as_bytes()
        .split(|&b| b == b'/')
        .any(|seg| seg == b"." || seg == b"..")
}

/// Returns `true` iff `path` is an absolute, traversal-free macOS transient screenshot path
/// with an `NSIRD_screencaptureui_*` segment immediately under `TemporaryItems`.
///
/// Strictly pure path inspection — performs zero filesystem I/O.
#[must_use]
pub fn is_transient_screenshot_path(path: &Path) -> bool {
    if !path.is_absolute() || has_dot_or_dotdot_segment(path) {
        return false;
    }
    let mut prev_was_temporary_items = false;
    for comp in path.components() {
        match comp {
            Component::RootDir => prev_was_temporary_items = false,
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => return false,
            Component::Normal(seg) => {
                if let Some(s) = seg.to_str() {
                    if prev_was_temporary_items && s.starts_with("NSIRD_screencaptureui_") {
                        return true;
                    }
                    prev_was_temporary_items = s == "TemporaryItems";
                } else {
                    prev_was_temporary_items = false;
                }
            }
        }
    }
    false
}

fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end]))
}

/// Rejects relative paths, `.`/`..` segments (including interior `.`), and any symlink
/// component (permitting macOS `/tmp` and `/var` root system links strictly when non-terminal).
fn validate_no_symlinks_in_path(path: &Path) -> Result<(), RenderError> {
    if !path.is_absolute() {
        return Err(RenderError::PathRejected(format!(
            "drop path '{}' must be absolute",
            path.display()
        )));
    }
    if has_dot_or_dotdot_segment(path) {
        return Err(RenderError::PathRejected(format!(
            "drop path '{}' must not contain '.' or '..' segments",
            path.display()
        )));
    }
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
                            return Err(RenderError::PathRejected(format!(
                                "drop path component '{}' must not be a symlink",
                                current.display()
                            )));
                        }
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(RenderError::Io(err)),
                }
            }
            Component::CurDir | Component::ParentDir => {
                return Err(RenderError::PathRejected(format!(
                    "drop path '{}' must not contain '.' or '..' segments",
                    path.display()
                )));
            }
            Component::Prefix(_) => {
                return Err(RenderError::PathRejected(format!(
                    "unsupported drop path prefix in '{}'",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn open_dir_nofollow(path: &Path) -> Result<OwnedFd, RenderError> {
    let clean = strip_trailing_slashes(path);
    let c_path = CString::new(clean.as_os_str().as_bytes())
        .map_err(|_| RenderError::PathRejected("drop directory path contains NUL byte".into()))?;
    // SAFETY: `c_path` is a valid NUL-terminated path; `open` flags require no mode arg.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) || err.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(RenderError::PathRejected(format!(
                "drop directory '{}' is a symlink or not a directory",
                clean.display()
            )));
        }
        return Err(RenderError::Io(err));
    }
    // SAFETY: `fd >= 0` is a newly opened descriptor owned exclusively by `OwnedFd`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstat_fd(fd: &OwnedFd) -> Result<libc::stat, RenderError> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `st` is writable.
    if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
        return Err(RenderError::Io(io::Error::last_os_error()));
    }
    Ok(st)
}

fn ensure_private_dir(path: &Path) -> Result<OwnedFd, RenderError> {
    let clean = strip_trailing_slashes(path);
    validate_no_symlinks_in_path(&clean)?;

    match DirBuilder::new().recursive(true).mode(0o700).create(&clean) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(RenderError::Io(err)),
    }

    let dir_fd = open_dir_nofollow(&clean)?;
    let st = fstat_fd(&dir_fd)?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(RenderError::PathRejected(format!(
            "drop path '{}' is not a directory",
            clean.display()
        )));
    }
    // SAFETY: `geteuid` is always safe and infallible.
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err(RenderError::PathRejected(format!(
            "drop directory '{}' is owned by uid {}, expected {euid}",
            clean.display(),
            st.st_uid
        )));
    }
    if (st.st_mode & 0o777) != 0o700 {
        // SAFETY: `dir_fd` is a pinned directory FD opened with `O_NOFOLLOW`.
        if unsafe { libc::fchmod(dir_fd.as_raw_fd(), 0o700) } != 0 {
            return Err(RenderError::Io(io::Error::last_os_error()));
        }
    }
    Ok(dir_fd)
}

fn ensure_drops_dir_fd(owo_home: &Path) -> Result<(PathBuf, OwnedFd), RenderError> {
    let root = strip_trailing_slashes(owo_home);
    let _ = ensure_private_dir(&root)?;
    let products_dir = root.join("products");
    let _ = ensure_private_dir(&products_dir)?;
    let mux_dir = products_dir.join("mux");
    let _ = ensure_private_dir(&mux_dir)?;
    let drops_dir = mux_dir.join("drops");
    let drops_fd = ensure_private_dir(&drops_dir)?;
    Ok((drops_dir, drops_fd))
}

/// Ensures `<owo_home>/products/mux/drops/` exists with `0700` permissions and zero symlinks.
pub fn ensure_drops_dir(owo_home: &Path) -> Result<PathBuf, RenderError> {
    ensure_drops_dir_fd(owo_home).map(|(dir, _)| dir)
}

fn sanitize_extension(raw: Option<&str>, bytes: &[u8]) -> String {
    if let Some(ext) = raw {
        let lower = ext.trim().to_ascii_lowercase();
        if !lower.is_empty()
            && lower.len() <= 8
            && lower.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return lower;
        }
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png".to_owned()
    } else if bytes.starts_with(b"MM\x00\x2a") || bytes.starts_with(b"II\x2a\x00") {
        "tiff".to_owned()
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg".to_owned()
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "gif".to_owned()
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp".to_owned()
    } else {
        "bin".to_owned()
    }
}

fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

fn check_dest_absent_or_regular(dir_fd: &OwnedFd, dest_name: &CString) -> Result<(), RenderError> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is open and `dest_name` is a valid NUL-terminated basename.
    let rc = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            dest_name.as_ptr(),
            &raw mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        let kind = st.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK || kind == libc::S_IFDIR {
            return Err(RenderError::PathRejected(
                "drop staging destination must not be a symlink or directory".into(),
            ));
        }
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        return Ok(());
    }
    Err(RenderError::Io(err))
}

fn write_staged_bytes_in_drops(
    drops_dir: &Path,
    dir_fd: &OwnedFd,
    bytes: &[u8],
    ext: &str,
    config: DropRetentionConfig,
) -> Result<PathBuf, RenderError> {
    if bytes.is_empty() {
        return Err(RenderError::PathRejected(
            "cannot stage empty drop payload".into(),
        ));
    }
    if bytes.len() > config.max_file_bytes {
        return Err(RenderError::PathRejected(format!(
            "drop payload ({} bytes) exceeds limit ({} bytes)",
            bytes.len(),
            config.max_file_bytes
        )));
    }

    let pid = std::process::id();
    let seq = DROP_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts_ms = now_unix_ms();
    let final_name = format!("{MANAGED_DROP_PREFIX}{ts_ms}-{pid}-{seq:06}.{ext}");
    let final_cstr = CString::new(final_name.as_str())
        .map_err(|_| RenderError::PathRejected("invalid drop file name".into()))?;
    check_dest_absent_or_regular(dir_fd, &final_cstr)?;

    let mut attempt = 0u32;
    let (tmp_cstr, mut file) = loop {
        let tmp_name = format!("{TEMP_FILE_PREFIX}{pid}-{seq}-{attempt}.tmp");
        let tmp_cstr = CString::new(tmp_name.as_str())
            .map_err(|_| RenderError::PathRejected("invalid drop temp file name".into()))?;
        // SAFETY: Creates a fresh exclusive `0600` temp file inside pinned `dir_fd`.
        let fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                tmp_cstr.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            // SAFETY: `fd >= 0` is a newly created descriptor owned solely by `File`.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            break (tmp_cstr, File::from(owned));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists && attempt < 16 {
            attempt += 1;
            continue;
        }
        return Err(RenderError::Io(err));
    };

    let commit_res = (|| -> Result<(), RenderError> {
        file.write_all(bytes)?;
        // SAFETY: `file` holds a valid open FD; clamp permissions to 0600 regardless of umask.
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(RenderError::Io(io::Error::last_os_error()));
        }
        file.sync_all()?;
        drop(file);

        check_dest_absent_or_regular(dir_fd, &final_cstr)?;
        // SAFETY: Atomic rename strictly inside pinned `dir_fd`.
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                tmp_cstr.as_ptr(),
                dir_fd.as_raw_fd(),
                final_cstr.as_ptr(),
            )
        } != 0
        {
            return Err(RenderError::Io(io::Error::last_os_error()));
        }
        Ok(())
    })();

    if let Err(err) = commit_res {
        // SAFETY: Best-effort cleanup of temp file inside pinned `dir_fd`.
        let _ = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), tmp_cstr.as_ptr(), 0) };
        return Err(err);
    }

    if let Err(err) = prune_drops_dir_fd(dir_fd, config, Some(&final_name), SystemTime::now()) {
        eprintln!("owo-mux drop prune warning: {err}");
    }
    Ok(drops_dir.join(&final_name))
}

fn read_regular_file_bounded(source: &Path, max_bytes: usize) -> Result<Vec<u8>, RenderError> {
    let clean = strip_trailing_slashes(source);
    validate_no_symlinks_in_path(&clean)?;

    let c_path = CString::new(clean.as_os_str().as_bytes())
        .map_err(|_| RenderError::PathRejected("source drop path contains NUL byte".into()))?;
    // SAFETY: `O_NONBLOCK` prevents blocking on FIFOs/devices prior to `S_IFREG` validation;
    // `O_NOFOLLOW` fails closed on symlinks.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(RenderError::PathRejected(format!(
                "source drop '{}' must not be a symlink",
                clean.display()
            )));
        }
        return Err(RenderError::Io(err));
    }
    // SAFETY: `fd >= 0` is a newly opened descriptor owned exclusively by `OwnedFd`.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let st = fstat_fd(&owned)?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(RenderError::PathRejected(format!(
            "source drop '{}' must be a regular file",
            clean.display()
        )));
    }
    let declared_size = usize::try_from(st.st_size).unwrap_or(usize::MAX);
    if declared_size == 0 {
        return Err(RenderError::PathRejected(format!(
            "source drop '{}' is empty",
            clean.display()
        )));
    }
    if declared_size > max_bytes {
        return Err(RenderError::PathRejected(format!(
            "source drop '{}' ({declared_size} bytes) exceeds limit ({max_bytes} bytes)",
            clean.display()
        )));
    }

    let file = File::from(owned);
    let cap = (max_bytes as u64).saturating_add(1);
    let mut bytes = Vec::with_capacity(declared_size.min(1024 * 1024));
    file.take(cap).read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Err(RenderError::PathRejected(format!(
            "source drop '{}' is empty",
            clean.display()
        )));
    }
    if bytes.len() > max_bytes {
        return Err(RenderError::PathRejected(format!(
            "source drop '{}' exceeded size limit ({max_bytes} bytes) during read",
            clean.display()
        )));
    }
    Ok(bytes)
}

/// Copies a transient screenshot file atomically with `0600` permissions into
/// `<owo_home>/products/mux/drops/` (`0700`) and prunes older drops.
pub fn stage_transient_file(
    owo_home: &Path,
    source: &Path,
    config: DropRetentionConfig,
) -> Result<PathBuf, RenderError> {
    let bytes = read_regular_file_bounded(source, config.max_file_bytes)?;
    let (drops_dir, dir_fd) = ensure_drops_dir_fd(owo_home)?;
    let ext = sanitize_extension(source.extension().and_then(|e| e.to_str()), &bytes);
    write_staged_bytes_in_drops(&drops_dir, &dir_fd, &bytes, &ext, config)
}

/// Stages raw pasteboard image bytes (`public.png` / `public.tiff`) atomically with `0600`
/// permissions into `<owo_home>/products/mux/drops/` (`0700`) and prunes older drops.
pub fn stage_image_bytes(
    owo_home: &Path,
    bytes: &[u8],
    preferred_ext: &str,
    config: DropRetentionConfig,
) -> Result<PathBuf, RenderError> {
    let (drops_dir, dir_fd) = ensure_drops_dir_fd(owo_home)?;
    let ext = sanitize_extension(Some(preferred_ext), bytes);
    write_staged_bytes_in_drops(&drops_dir, &dir_fd, bytes, &ext, config)
}

/// Creates a private `0700` subdirectory inside `<owo_home>/products/mux/drops/` for
/// `NSFilePromiseReceiver` delivery without colliding with staged drops.
pub fn prepare_promise_dir(owo_home: &Path) -> Result<PathBuf, RenderError> {
    let (drops_dir, _) = ensure_drops_dir_fd(owo_home)?;
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = DROP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("{PROMISE_DIR_PREFIX}{pid}-{seq}");
        let candidate = drops_dir.join(&name);
        match DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => {
                let _ = ensure_private_dir(&candidate)?;
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(RenderError::Io(err)),
        }
    }
    Err(RenderError::PathRejected(
        "exhausted attempts creating private promise staging directory".into(),
    ))
}

/// Verifies `delivered_file` resides directly inside `promise_dir` (matching `(st_dev, st_ino)`),
/// then re-stages it atomically with `0600` permissions into `<owo_home>/products/mux/drops/`.
pub fn stage_promised_file(
    owo_home: &Path,
    promise_dir: &Path,
    delivered_file: &Path,
    config: DropRetentionConfig,
) -> Result<PathBuf, RenderError> {
    let clean_delivered = strip_trailing_slashes(delivered_file);
    validate_no_symlinks_in_path(&clean_delivered)?;
    let parent = clean_delivered.parent().ok_or_else(|| {
        RenderError::PathRejected("promised file must have a parent directory".into())
    })?;
    let expected_fd = open_dir_nofollow(promise_dir)?;
    let actual_fd = open_dir_nofollow(parent)?;
    let expected_st = fstat_fd(&expected_fd)?;
    let actual_st = fstat_fd(&actual_fd)?;
    if expected_st.st_dev != actual_st.st_dev || expected_st.st_ino != actual_st.st_ino {
        return Err(RenderError::PathRejected(format!(
            "promised file '{}' is outside allocated promise directory '{}'",
            clean_delivered.display(),
            promise_dir.display()
        )));
    }
    stage_transient_file(owo_home, &clean_delivered, config)
}

struct DirStream(*mut libc::DIR);

impl DirStream {
    fn from_owned_fd(fd: OwnedFd) -> Result<Self, RenderError> {
        let raw = fd.into_raw_fd();
        // SAFETY: `fdopendir` takes ownership of `raw` on success; on failure we close `raw`.
        let dir = unsafe { libc::fdopendir(raw) };
        if dir.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed so `raw` is still open and owned by us.
            let _ = unsafe { libc::close(raw) };
            return Err(RenderError::Io(err));
        }
        Ok(Self(dir))
    }

    fn as_raw_fd(&self) -> libc::c_int {
        // SAFETY: `self.0` is an open `DIR*` valid until `Drop`.
        unsafe { libc::dirfd(self.0) }
    }

    fn read_entry_names(&mut self) -> Vec<CString> {
        let mut names = Vec::new();
        loop {
            // SAFETY: `self.0` is a valid, exclusively borrowed `DIR*`.
            let entry = unsafe { libc::readdir(self.0) };
            if entry.is_null() {
                break;
            }
            // SAFETY: `d_name` is a NUL-terminated C string inside the returned `dirent`.
            let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            let bytes = c_name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            if let Ok(owned) = CString::new(bytes) {
                names.push(owned);
            }
        }
        names
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: Closes the `DIR*` (and its underlying FD) exactly once.
        let _ = unsafe { libc::closedir(self.0) };
    }
}

/// Removes a directory subtree strictly inside `parent_fd` without ever following symlinks
/// (bounded depth to prevent pathological recursion).
fn remove_dir_tree_nofollow(
    parent_fd: &OwnedFd,
    dir_name: &CString,
    depth: usize,
) -> Result<(), RenderError> {
    if depth > MAX_CLEANUP_DEPTH {
        return Err(RenderError::PathRejected(
            "promise directory exceeded cleanup depth limit".into(),
        ));
    }
    // SAFETY: Opens child directory strictly relative to `parent_fd` with `O_NOFOLLOW`.
    let fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            dir_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(());
        }
        if err.raw_os_error() == Some(libc::ELOOP) || err.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(RenderError::PathRejected(
                "promise cleanup target is a symlink or not a directory".into(),
            ));
        }
        return Err(RenderError::Io(err));
    }
    // SAFETY: `fd >= 0` is newly opened and transferred to `DirStream`.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut stream = DirStream::from_owned_fd(owned)?;
    let child_dir_fd = stream.as_raw_fd();
    let names = stream.read_entry_names();

    for c_name in names {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `child_dir_fd` is pinned and `AT_SYMLINK_NOFOLLOW` never follows symlinks.
        if unsafe {
            libc::fstatat(
                child_dir_fd,
                c_name.as_ptr(),
                &raw mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            continue;
        }
        if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            // SAFETY: Dup FD for recursive `OwnedFd` borrow while `stream` stays alive.
            let dup_fd = unsafe { libc::fcntl(child_dir_fd, libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd >= 0 {
                // SAFETY: `dup_fd` is a newly duplicated FD owned exclusively by `sub_parent`.
                let sub_parent = unsafe { OwnedFd::from_raw_fd(dup_fd) };
                remove_dir_tree_nofollow(&sub_parent, &c_name, depth + 1)?;
            }
        } else {
            // SAFETY: Unlinks non-directory (regular file or symlink) without following it.
            let _ = unsafe { libc::unlinkat(child_dir_fd, c_name.as_ptr(), 0) };
        }
    }
    drop(stream);

    // SAFETY: Removes the now-empty child directory strictly inside `parent_fd`.
    if unsafe {
        libc::unlinkat(
            parent_fd.as_raw_fd(),
            dir_name.as_ptr(),
            libc::AT_REMOVEDIR,
        )
    } != 0
    {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::NotFound {
            return Err(RenderError::Io(err));
        }
    }
    Ok(())
}

/// Removes a private `.promise-*` staging directory strictly inside `<owo_home>/products/mux/drops/`.
pub fn cleanup_promise_dir(owo_home: &Path, promise_dir: &Path) -> Result<(), RenderError> {
    let (drops_dir, drops_fd) = ensure_drops_dir_fd(owo_home)?;
    let clean = strip_trailing_slashes(promise_dir);
    let Some(name) = clean.file_name().and_then(|n| n.to_str()) else {
        return Err(RenderError::PathRejected("invalid promise dir name".into()));
    };
    if !name.starts_with(PROMISE_DIR_PREFIX) || clean.parent() != Some(drops_dir.as_path()) {
        return Err(RenderError::PathRejected(format!(
            "refusing to remove non-promise directory '{}'",
            clean.display()
        )));
    }
    validate_no_symlinks_in_path(&clean)?;
    let dir_cstr = CString::new(name.as_bytes())
        .map_err(|_| RenderError::PathRejected("promise dir name contains NUL byte".into()))?;
    remove_dir_tree_nofollow(&drops_fd, &dir_cstr, 0)
}

fn prune_drops_dir_fd(
    dir_fd: &OwnedFd,
    config: DropRetentionConfig,
    keep_name: Option<&str>,
    now: SystemTime,
) -> Result<usize, RenderError> {
    let dir_st = fstat_fd(dir_fd)?;
    // SAFETY: `geteuid` is always safe and infallible.
    let euid = unsafe { libc::geteuid() };
    if (dir_st.st_mode & libc::S_IFMT) != libc::S_IFDIR || dir_st.st_uid != euid {
        return Err(RenderError::PathRejected(
            "refusing to prune unowned or non-directory drops root".into(),
        ));
    }

    // SAFETY: Duplicate `dir_fd` for `fdopendir` so `dir_fd` remains valid for caller.
    let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(RenderError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `dup_fd >= 0` is owned exclusively by `DirStream`.
    let mut stream = DirStream::from_owned_fd(unsafe { OwnedFd::from_raw_fd(dup_fd) })?;
    let entry_names = stream.read_entry_names();
    drop(stream);

    struct ManagedEntry {
        name: String,
        c_name: CString,
        mtime: SystemTime,
        size: u64,
    }

    let mut managed = Vec::new();
    let mut removed = 0usize;
    for c_name in entry_names {
        let Ok(name) = c_name.to_str().map(str::to_owned) else {
            continue;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir_fd` is pinned and `AT_SYMLINK_NOFOLLOW` never follows symlinks.
        if unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                &raw mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            continue;
        }
        let kind = st.st_mode & libc::S_IFMT;
        let mtime = stat_mtime(&st);

        if kind == libc::S_IFDIR && name.starts_with(PROMISE_DIR_PREFIX) {
            let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
            if age >= STALE_TEMP_AGE && remove_dir_tree_nofollow(dir_fd, &c_name, 0).is_ok() {
                removed += 1;
            }
            continue;
        }
        if kind != libc::S_IFREG {
            continue;
        }
        if name.starts_with(TEMP_FILE_PREFIX) {
            let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
            if age >= STALE_TEMP_AGE {
                // SAFETY: Unlinks stale temp file inside pinned `dir_fd`.
                if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) } == 0 {
                    removed += 1;
                }
            }
            continue;
        }
        if !name.starts_with(MANAGED_DROP_PREFIX) {
            continue;
        }
        let size = u64::try_from(st.st_size).unwrap_or(0);
        managed.push(ManagedEntry {
            name,
            c_name,
            mtime,
            size,
        });
    }

    // Sort newest first; break ties by descending name (embeds monotonic timestamp + seq).
    managed.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| b.name.cmp(&a.name)));

    let mut kept_files = 0usize;
    let mut kept_bytes = 0u64;

    // Reserve budget for `keep_name` first so a freshly staged drop is never evicted by itself.
    if let Some(keep) = keep_name {
        if let Some(entry) = managed.iter().find(|e| e.name == keep) {
            kept_files = 1;
            kept_bytes = entry.size;
        }
    }

    for entry in &managed {
        if keep_name == Some(entry.name.as_str()) {
            continue;
        }
        let age = now.duration_since(entry.mtime).unwrap_or(Duration::ZERO);
        let over_age = age > config.max_age;
        let over_count = kept_files >= config.max_files;
        let over_bytes = kept_bytes.saturating_add(entry.size) > config.max_total_bytes;
        if over_age || over_count || over_bytes {
            // SAFETY: Unlinks managed regular file strictly inside pinned `dir_fd`.
            if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), entry.c_name.as_ptr(), 0) } == 0 {
                removed += 1;
            }
        } else {
            kept_files += 1;
            kept_bytes = kept_bytes.saturating_add(entry.size);
        }
    }

    Ok(removed)
}

/// Prunes managed drop files and stale temp/promise artifacts inside `drops_dir` beyond
/// `config.max_files`, `config.max_total_bytes`, or `config.max_age`, while protecting
/// `keep_name` and never following symlinks. Returns the number of removed entries.
pub fn prune_drops_dir(
    drops_dir: &Path,
    config: DropRetentionConfig,
    keep_name: Option<&str>,
    now: SystemTime,
) -> Result<usize, RenderError> {
    let dir_fd = match open_dir_nofollow(drops_dir) {
        Ok(fd) => fd,
        Err(RenderError::Io(err)) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    prune_drops_dir_fd(&dir_fd, config, keep_name, now)
}

fn stat_mtime(st: &libc::stat) -> SystemTime {
    let secs = u64::try_from(st.st_mtime).unwrap_or(0);
    let nanos = u32::try_from(st.st_mtime_nsec).unwrap_or(0);
    UNIX_EPOCH + Duration::new(secs, nanos)
}

/// Resolves a list of dropped local paths in one shot:
/// - Regular (non-`TemporaryItems/NSIRD_screencaptureui_*`) paths pass through untouched with
///   zero filesystem reads or copies.
/// - Transient `TemporaryItems/NSIRD_screencaptureui_*` paths are staged atomically (`0600`)
///   into `<owo_home>/products/mux/drops/` (`0700`).
/// - If any transient path fails to read or `raw_paths` is empty, `fallback_image` is invoked
///   at most once to stage pasteboard `public.png` / `public.tiff` bytes instead.
pub fn stage_dropped_paths<F>(
    owo_home: &Path,
    raw_paths: &[String],
    config: DropRetentionConfig,
    fallback_image: F,
) -> Result<StageDropOutcome, RenderError>
where
    F: FnOnce() -> Option<(Vec<u8>, &'static str)>,
{
    let mut staged = Vec::with_capacity(raw_paths.len().max(1));
    let mut unresolved_transients = 0usize;

    for raw in raw_paths {
        let path = Path::new(raw);
        if is_transient_screenshot_path(path) {
            match stage_transient_file(owo_home, path, config) {
                Ok(dest) => staged.push(dest.to_string_lossy().into_owned()),
                Err(err) => {
                    eprintln!("owo-mux drop stage warning for '{}': {err}", path.display());
                    unresolved_transients += 1;
                }
            }
        } else if !raw.is_empty() {
            staged.push(raw.clone());
        }
    }

    if raw_paths.is_empty() || unresolved_transients > 0 {
        if let Some((bytes, ext)) = fallback_image() {
            let dest = stage_image_bytes(owo_home, &bytes, ext, config)?;
            staged.push(dest.to_string_lossy().into_owned());
            unresolved_transients = unresolved_transients.saturating_sub(1);
        }
    }

    Ok(StageDropOutcome {
        paths: staged,
        unresolved_transients,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_screenshot_detection_is_pure_and_strict() {
        assert!(is_transient_screenshot_path(Path::new(
            "/var/folders/ab/cd1234/T/TemporaryItems/NSIRD_screencaptureui_XYZ/Screenshot 2026-12-22.png"
        )));
        assert!(is_transient_screenshot_path(Path::new(
            "/private/var/folders/ab/cd1234/T/TemporaryItems/NSIRD_screencaptureui_XYZ.png"
        )));
        assert!(!is_transient_screenshot_path(Path::new(
            "/tmp/Desktop/Screenshot 2026-12-22.png"
        )));
        assert!(!is_transient_screenshot_path(Path::new(
            "/var/folders/ab/cd/T/TemporaryItems/other_app_file.png"
        )));
        assert!(!is_transient_screenshot_path(Path::new(
            "/var/folders/ab/cd/T/TemporaryItems/nested/NSIRD_screencaptureui_XYZ/a.png"
        )));
        assert!(!is_transient_screenshot_path(Path::new(
            "TemporaryItems/NSIRD_screencaptureui_rel/a.png"
        )));
        assert!(!is_transient_screenshot_path(Path::new(
            "/var/folders/ab/T/TemporaryItems/NSIRD_screencaptureui_x/../secret.txt"
        )));
        assert!(!is_transient_screenshot_path(Path::new(
            "/var/folders/ab/T/TemporaryItems/./NSIRD_screencaptureui_x/a.png"
        )));
    }

    #[test]
    fn sanitize_extension_sniffs_magic_and_rejects_unsafe_suffixes() {
        assert_eq!(sanitize_extension(Some("PNG"), b""), "png");
        assert_eq!(
            sanitize_extension(Some("../evil"), b"\x89PNG\r\n\x1a\nrest"),
            "png"
        );
        assert_eq!(sanitize_extension(None, b"MM\x00\x2arest"), "tiff");
        assert_eq!(sanitize_extension(None, b"II\x2a\x00rest"), "tiff");
        assert_eq!(sanitize_extension(None, b"unknown"), "bin");
    }
}
