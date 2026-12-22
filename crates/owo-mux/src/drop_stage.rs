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

use std::ffi::CString;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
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

/// Returns `true` iff `path` is an absolute, traversal-free macOS transient screenshot path
/// under `.../TemporaryItems/NSIRD_screencaptureui_*`.
///
/// Strictly pure path inspection — performs zero filesystem I/O.
#[must_use]
pub fn is_transient_screenshot_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let mut saw_temporary_items = false;
    let mut matched = false;
    for comp in path.components() {
        match comp {
            Component::RootDir => {}
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => return false,
            Component::Normal(seg) => {
                if let Some(s) = seg.to_str() {
                    if saw_temporary_items && s.starts_with("NSIRD_screencaptureui_") {
                        matched = true;
                    } else if s == "TemporaryItems" {
                        saw_temporary_items = true;
                    }
                }
            }
        }
    }
    matched
}

fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end]))
}

/// Rejects relative paths, `.`/`..` segments, and any symlink component (permitting macOS
/// `/tmp` and `/var` root system links strictly when non-terminal).
fn validate_no_symlinks_in_path(path: &Path) -> Result<(), RenderError> {
    if !path.is_absolute() {
        return Err(RenderError::PathRejected(format!(
            "drop path '{}' must be absolute",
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

/// Ensures `<owo_home>/products/mux/drops/` exists with `0700` permissions and zero symlinks.
pub fn ensure_drops_dir(owo_home: &Path) -> Result<PathBuf, RenderError> {
    let root = strip_trailing_slashes(owo_home);
    let _ = ensure_private_dir(&root)?;
    let products_dir = root.join("products");
    let _ = ensure_private_dir(&products_dir)?;
    let mux_dir = products_dir.join("mux");
    let _ = ensure_private_dir(&mux_dir)?;
    let drops_dir = mux_dir.join("drops");
    let _ = ensure_private_dir(&drops_dir)?;
    Ok(drops_dir)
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

    let dir_fd = ensure_private_dir(drops_dir)?;
    let pid = std::process::id();
    let seq = DROP_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts_ms = now_unix_ms();
    let final_name = format!("{MANAGED_DROP_PREFIX}{ts_ms}-{pid}-{seq:06}.{ext}");
    let final_cstr = CString::new(final_name.as_str())
        .map_err(|_| RenderError::PathRejected("invalid drop file name".into()))?;
    check_dest_absent_or_regular(&dir_fd, &final_cstr)?;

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

        check_dest_absent_or_regular(&dir_fd, &final_cstr)?;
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

    let _ = prune_drops_dir(drops_dir, config, Some(&final_name), SystemTime::now());
    Ok(drops_dir.join(&final_name))
}

fn read_regular_file_bounded(source: &Path, max_bytes: usize) -> Result<Vec<u8>, RenderError> {
    let clean = strip_trailing_slashes(source);
    validate_no_symlinks_in_path(&clean)?;

    let c_path = CString::new(clean.as_os_str().as_bytes())
        .map_err(|_| RenderError::PathRejected("source drop path contains NUL byte".into()))?;
    // SAFETY: Opens source file with `O_NOFOLLOW | O_CLOEXEC` (fail-closed on symlinks).
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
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
    let drops_dir = ensure_drops_dir(owo_home)?;
    let ext = sanitize_extension(source.extension().and_then(|e| e.to_str()), &bytes);
    write_staged_bytes_in_drops(&drops_dir, &bytes, &ext, config)
}

/// Stages raw pasteboard image bytes (`public.png` / `public.tiff`) atomically with `0600`
/// permissions into `<owo_home>/products/mux/drops/` (`0700`) and prunes older drops.
pub fn stage_image_bytes(
    owo_home: &Path,
    bytes: &[u8],
    preferred_ext: &str,
    config: DropRetentionConfig,
) -> Result<PathBuf, RenderError> {
    let drops_dir = ensure_drops_dir(owo_home)?;
    let ext = sanitize_extension(Some(preferred_ext), bytes);
    write_staged_bytes_in_drops(&drops_dir, bytes, &ext, config)
}

/// Creates a private `0700` subdirectory inside `<owo_home>/products/mux/drops/` for
/// `NSFilePromiseReceiver` delivery without colliding with staged drops.
pub fn prepare_promise_dir(owo_home: &Path) -> Result<PathBuf, RenderError> {
    let drops_dir = ensure_drops_dir(owo_home)?;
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

/// Re-stages a file delivered by `NSFilePromiseReceiver` atomically with `0600` permissions
/// into `<owo_home>/products/mux/drops/` (`0700`) and prunes older drops.
pub fn stage_promised_file(
    owo_home: &Path,
    delivered_file: &Path,
    config: DropRetentionConfig,
) -> Result<PathBuf, RenderError> {
    stage_transient_file(owo_home, delivered_file, config)
}

/// Removes a private `.promise-*` staging directory strictly inside `<owo_home>/products/mux/drops/`.
pub fn cleanup_promise_dir(owo_home: &Path, promise_dir: &Path) -> Result<(), RenderError> {
    let drops_dir = ensure_drops_dir(owo_home)?;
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
    let dir_fd = match open_dir_nofollow(&clean) {
        Ok(fd) => fd,
        Err(RenderError::Io(err)) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    // Remove only direct regular/symlink children via dirfd-pinned `unlinkat`, then rmdir.
    if let Ok(entries) = fs::read_dir(&clean) {
        for entry in entries.flatten() {
            if let Ok(c_name) = CString::new(entry.file_name().as_bytes()) {
                // SAFETY: Unlinks direct entry inside pinned `dir_fd` without recursing into symlinks.
                let _ = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) };
            }
        }
    }
    drop(dir_fd);
    match fs::remove_dir(&clean) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(RenderError::Io(err)),
    }
}

/// Prunes managed drop files inside `drops_dir` beyond `config.max_files`,
/// `config.max_total_bytes`, or `config.max_age`, while protecting `keep_name` and never
/// following symlinks. Returns the number of unlinked files.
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
    let dir_st = fstat_fd(&dir_fd)?;
    // SAFETY: `geteuid` is always safe and infallible.
    let euid = unsafe { libc::geteuid() };
    if (dir_st.st_mode & libc::S_IFMT) != libc::S_IFDIR || dir_st.st_uid != euid {
        return Err(RenderError::PathRejected(format!(
            "refusing to prune unowned or non-directory '{}'",
            drops_dir.display()
        )));
    }

    struct ManagedEntry {
        name: String,
        c_name: CString,
        mtime: SystemTime,
        size: u64,
    }

    let mut managed = Vec::new();
    let mut removed = 0usize;
    let entries = fs::read_dir(drops_dir)?;
    for entry in entries.flatten() {
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(c_name) = CString::new(os_name.as_bytes()) else {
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
        if kind != libc::S_IFREG {
            continue;
        }
        let mtime = stat_mtime(&st);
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
) -> Result<Vec<String>, RenderError>
where
    F: FnOnce() -> Option<(Vec<u8>, &'static str)>,
{
    let mut fallback = Some(fallback_image);
    let mut staged = Vec::with_capacity(raw_paths.len().max(1));
    let mut transient_failed = false;

    for raw in raw_paths {
        let path = Path::new(raw);
        if is_transient_screenshot_path(path) {
            match stage_transient_file(owo_home, path, config) {
                Ok(dest) => staged.push(dest.to_string_lossy().into_owned()),
                Err(_) => {
                    transient_failed = true;
                }
            }
        } else if !raw.is_empty() {
            staged.push(raw.clone());
        }
    }

    if (raw_paths.is_empty() || transient_failed) && fallback.is_some() {
        if let Some(provider) = fallback.take() {
            if let Some((bytes, ext)) = provider() {
                let dest = stage_image_bytes(owo_home, &bytes, ext, config)?;
                staged.push(dest.to_string_lossy().into_owned());
            }
        }
    }

    Ok(staged)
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
            "/Users/dev/Desktop/Screenshot 2026-12-22.png"
        )));
        assert!(!is_transient_screenshot_path(Path::new(
            "/var/folders/ab/cd/T/TemporaryItems/other_app_file.png"
        )));
        assert!(!is_transient_screenshot_path(Path::new(
            "TemporaryItems/NSIRD_screencaptureui_rel/a.png"
        )));
        assert!(!is_transient_screenshot_path(Path::new(
            "/var/folders/ab/T/TemporaryItems/NSIRD_screencaptureui_x/../secret.txt"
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
