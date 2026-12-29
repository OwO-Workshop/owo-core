use crate::error::PackError;
use crate::validate::{is_ascii_slug, validate_pack_internal, FORBIDDEN_URL_SCHEMES};
use crate::InstalledPack;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

/// Maximum nesting depth allowed inside a pack directory.
pub const MAX_DIR_DEPTH: usize = 8;
/// Maximum total entries (files + directories) allowed inside a single pack directory.
pub const MAX_PACK_FILES: usize = 256;
/// Maximum total bytes across all files in a single pack directory (32 MiB).
pub const MAX_PACK_TOTAL_BYTES: u64 = 32 * 1024 * 1024;

/// Validates a relative asset path inside a pack (no `..`, no `.`, no leading `/`, no `\`,
/// no NUL/control characters, zero forbidden URL schemes, safe ASCII `[A-Za-z0-9._-]` per
/// component, length `1..=256`).
pub fn validate_safe_rel_path(field: &str, rel: &str) -> Result<(), PackError> {
    if rel.is_empty() || rel.len() > 256 {
        return Err(PackError::PathTraversal {
            path: format!("{field}: '{rel}'"),
        });
    }
    let lower = rel.to_ascii_lowercase();
    for scheme in FORBIDDEN_URL_SCHEMES {
        if lower.contains(scheme) {
            return Err(PackError::RemoteUrlForbidden {
                location: field.to_owned(),
                value: rel.to_owned(),
            });
        }
    }
    if rel.starts_with('/') || rel.ends_with('/') || rel.contains('\\') || rel.contains('\0') {
        return Err(PackError::PathTraversal {
            path: rel.to_owned(),
        });
    }
    for segment in rel.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(PackError::PathTraversal {
                path: rel.to_owned(),
            });
        }
        if !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
        {
            return Err(PackError::PathTraversal {
                path: rel.to_owned(),
            });
        }
    }
    Ok(())
}

/// Opens a directory strictly without following symlinks (`O_RDONLY | O_DIRECTORY | O_NOFOLLOW`).
///
/// Strips trailing `/` bytes before passing to `open(2)` so POSIX/macOS never resolves a
/// trailing-slash symlink directory.
pub fn open_dir_nofollow(path: &Path) -> Result<OwnedFd, PackError> {
    let c_path = path_to_cstring_nofollow(path)?;
    // SAFETY: `c_path` is a valid NUL-terminated C string with trailing slashes stripped;
    // flags request read-only directory open without following symlinks.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return Err(classify_root_open_error(path, err));
    }
    // SAFETY: `fd >= 0` is a newly opened owned descriptor from `libc::open`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Opens a relative subdirectory step-by-step under `root_fd` using `openat(..., O_NOFOLLOW)`
/// and reads the target regular file up to `max_bytes`.
pub fn read_rel_file_nofollow(
    root_fd: RawFd,
    rel_path: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, PackError> {
    validate_safe_rel_path("asset_path", rel_path)?;
    let segments: Vec<&str> = rel_path.split('/').collect();
    let Some((leaf, parents)) = segments.split_last() else {
        return Err(PackError::PathTraversal {
            path: rel_path.to_owned(),
        });
    };

    let mut held_dir: Option<OwnedFd> = None;
    let mut current_fd = root_fd;

    for seg in parents {
        let next_fd = openat_dir_nofollow(current_fd, seg, rel_path)?;
        current_fd = next_fd.as_raw_fd();
        held_dir = Some(next_fd);
    }

    let file_fd = openat_reg_nofollow(current_fd, leaf, rel_path)?;
    drop(held_dir);

    read_fd_bounded(file_fd, rel_path, max_bytes)
}

/// Checks whether a direct child file exists inside `root_fd` using `fstatat(..., AT_SYMLINK_NOFOLLOW)`.
/// Fails closed if the entry is a symlink or special file.
pub fn root_entry_is_regular(root_fd: RawFd, name: &str) -> Result<bool, PackError> {
    let Some(stat_buf) = fstatat_nofollow_opt(root_fd, name, name)? else {
        return Ok(false);
    };
    let file_type = stat_buf.st_mode & libc::S_IFMT;
    if file_type == libc::S_IFLNK {
        return Err(PackError::SymlinkForbidden {
            path: name.to_owned(),
        });
    }
    if file_type == libc::S_IFREG {
        return Ok(true);
    }
    Err(PackError::NonRegularFile {
        path: name.to_owned(),
    })
}

/// Walks the entire pack tree under `root_fd` using `fdopendir` + `openat(..., O_NOFOLLOW)`
/// to guarantee zero symlinks, zero special files, and bounded entry count / total byte budget.
pub fn audit_pack_tree_nofollow(root_fd: RawFd, root_label: &Path) -> Result<(), PackError> {
    let mut budget = TreeBudget::default();
    audit_dir_recursive(root_fd, "", 0, &mut budget, root_label)
}

#[derive(Default)]
struct TreeBudget {
    entries: usize,
    total_bytes: u64,
}

impl TreeBudget {
    fn record_entry(&mut self) -> Result<(), PackError> {
        self.entries = self
            .entries
            .checked_add(1)
            .ok_or_else(|| PackError::PackBudgetExceeded {
                reason: "pack entry count overflow".to_owned(),
            })?;
        if self.entries > MAX_PACK_FILES {
            return Err(PackError::PackBudgetExceeded {
                reason: format!("pack entry count exceeds cap {MAX_PACK_FILES}"),
            });
        }
        Ok(())
    }

    fn remaining_bytes(&self) -> usize {
        let rem = MAX_PACK_TOTAL_BYTES.saturating_sub(self.total_bytes);
        usize::try_from(rem).unwrap_or(usize::MAX)
    }

    fn record_bytes(&mut self, bytes: u64) -> Result<(), PackError> {
        self.total_bytes =
            self.total_bytes
                .checked_add(bytes)
                .ok_or_else(|| PackError::PackBudgetExceeded {
                    reason: "pack total size overflow".to_owned(),
                })?;
        if self.total_bytes > MAX_PACK_TOTAL_BYTES {
            return Err(PackError::PackBudgetExceeded {
                reason: format!(
                    "pack total size {} exceeds cap {MAX_PACK_TOTAL_BYTES}",
                    self.total_bytes
                ),
            });
        }
        Ok(())
    }
}

fn audit_dir_recursive(
    dir_fd: RawFd,
    prefix: &str,
    depth: usize,
    budget: &mut TreeBudget,
    root_label: &Path,
) -> Result<(), PackError> {
    if depth > MAX_DIR_DEPTH {
        return Err(PackError::PackBudgetExceeded {
            reason: format!(
                "directory nesting in '{}' exceeds max depth {MAX_DIR_DEPTH}",
                root_label.display()
            ),
        });
    }
    let entries = read_dir_entries_fd(dir_fd, prefix)?;
    for name in entries {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let stat = fstatat_nofollow(dir_fd, &name, &rel)?;
        let ftype = stat.st_mode & libc::S_IFMT;
        if ftype == libc::S_IFLNK {
            return Err(PackError::SymlinkForbidden { path: rel });
        } else if ftype == libc::S_IFDIR {
            budget.record_entry()?;
            let sub_fd = openat_dir_nofollow(dir_fd, &name, &rel)?;
            audit_dir_recursive(sub_fd.as_raw_fd(), &rel, depth + 1, budget, root_label)?;
        } else if ftype == libc::S_IFREG {
            budget.record_entry()?;
            let size = u64::try_from(stat.st_size).unwrap_or(u64::MAX);
            budget.record_bytes(size)?;
        } else {
            return Err(PackError::NonRegularFile { path: rel });
        }
    }
    Ok(())
}

/// Atomically installs a pack from `src_dir` into `dst_root`:
/// 1. Copies `src_dir` via `O_NOFOLLOW` into a `0700` `mkdtemp` staging directory inside `dst_root`
///    (regular files written `0600`, subdirs `0700`, `fsync`ed).
/// 2. Runs fail-closed `validate_pack(&staging_dir, true)` on the staged copy BEFORE touching
///    the destination.
/// 3. Commits atomically via `renameat(2)` on the pinned `O_NOFOLLOW` `dst_root` directory fd
///    (with backup preservation if upgrading an existing installed pack).
/// 4. Cleans up staging automatically on any error, leaving zero partial state.
pub fn install_pack(src_dir: &Path, dst_root: &Path) -> Result<InstalledPack, PackError> {
    let src_fd = open_dir_nofollow(src_dir)?;
    let dst_fd = ensure_dst_root_secure(dst_root)?;

    let staging = StagingDir::create_in(dst_root)?;
    let stage_fd = open_dir_nofollow(staging.path())?;

    let mut budget = TreeBudget::default();
    copy_dir_nofollow(
        src_fd.as_raw_fd(),
        stage_fd.as_raw_fd(),
        "",
        0,
        &mut budget,
    )?;
    fsync_fd(stage_fd.as_raw_fd(), staging.path())?;
    drop(stage_fd);
    drop(src_fd);

    // Verify-before-touch: strict fail-closed validation on the staged copy eliminates TOCTOU.
    // The staging mkdtemp name differs from `buddy.id`, while `dest_slug` commits to `dst_root/<id>`.
    let validated = validate_pack_internal(staging.path(), true, false)?;

    let dest_slug = resolve_install_slug(&validated, src_dir)?;
    let stage_name = staging.file_name_str()?.to_owned();
    let final_dest = dst_root.join(&dest_slug);

    if let Some(stat_buf) = fstatat_nofollow_opt(dst_fd.as_raw_fd(), &dest_slug, &dest_slug)? {
        let ftype = stat_buf.st_mode & libc::S_IFMT;
        if ftype == libc::S_IFLNK {
            return Err(PackError::SymlinkForbidden {
                path: final_dest.display().to_string(),
            });
        }
        if ftype != libc::S_IFDIR {
            return Err(PackError::NonRegularFile {
                path: final_dest.display().to_string(),
            });
        }
        // Safe upgrade: rename existing dir directly over an empty mkdtemp backup slot (no gap),
        // then rename staging into place. If rollback fails, disarm backup so old pack is never deleted.
        let backup = StagingDir::create_in(dst_root)?;
        let backup_name = backup.file_name_str()?.to_owned();
        let backup_display = backup.path().display().to_string();

        posix_renameat(dst_fd.as_raw_fd(), &dest_slug, &backup_name)?;
        if let Err(err) = posix_renameat(dst_fd.as_raw_fd(), &stage_name, &dest_slug) {
            if let Err(rb_err) = posix_renameat(dst_fd.as_raw_fd(), &backup_name, &dest_slug) {
                backup.disarm();
                return Err(PackError::InstallFailed {
                    reason: format!(
                        "{err}; rollback also failed ({rb_err}); previous pack preserved at '{backup_display}'"
                    ),
                });
            }
            backup.disarm();
            return Err(err);
        }
        staging.disarm();
        // `backup` drops here and removes the superseded version.
    } else {
        posix_renameat(dst_fd.as_raw_fd(), &stage_name, &dest_slug)?;
        staging.disarm();
    }

    fsync_fd(dst_fd.as_raw_fd(), dst_root)?;

    Ok(InstalledPack {
        dest_dir: final_dest,
        validated,
    })
}

struct StagingDir {
    path: PathBuf,
    armed: bool,
}

impl StagingDir {
    fn create_in(parent: &Path) -> Result<Self, PackError> {
        let template = parent.join(".owo-pack-stage-XXXXXX");
        let mut buf = template.as_os_str().as_bytes().to_vec();
        if buf.contains(&0) {
            return Err(PackError::PathTraversal {
                path: parent.display().to_string(),
            });
        }
        buf.push(0);
        // SAFETY: `buf` is a mutable, NUL-terminated template ending in `XXXXXX` owned by this scope.
        let ptr = unsafe { libc::mkdtemp(buf.as_mut_ptr().cast::<libc::c_char>()) };
        if ptr.is_null() {
            let err = io::Error::last_os_error();
            return Err(PackError::InstallFailed {
                reason: format!("mkdtemp in '{}' failed: {err}", parent.display()),
            });
        }
        buf.pop();
        let path = PathBuf::from(OsStr::from_bytes(&buf));
        // Arm immediately so any subsequent error removes the newly created staging dir.
        let guard = Self { path, armed: true };
        let fd = open_dir_nofollow(guard.path())?;
        fchmod_fd(fd.as_raw_fd(), 0o700, "staging dir")?;
        Ok(guard)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn file_name_str(&self) -> Result<&str, PackError> {
        self.path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| PackError::InstallFailed {
                reason: "invalid staging directory name".to_owned(),
            })
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn ensure_dst_root_secure(dst_root: &Path) -> Result<OwnedFd, PackError> {
    if lstat_file_type(dst_root)?.is_none() {
        fs::create_dir_all(dst_root).map_err(|e| PackError::InstallFailed {
            reason: format!("failed to create dst_root '{}': {e}", dst_root.display()),
        })?;
        let fd = open_dir_nofollow(dst_root)?;
        fchmod_fd(fd.as_raw_fd(), 0o700, "dst_root")?;
        return Ok(fd);
    }
    open_dir_nofollow(dst_root)
}

fn copy_dir_nofollow(
    src_fd: RawFd,
    dst_fd: RawFd,
    prefix: &str,
    depth: usize,
    budget: &mut TreeBudget,
) -> Result<(), PackError> {
    if depth > MAX_DIR_DEPTH {
        return Err(PackError::PackBudgetExceeded {
            reason: format!("directory nesting exceeds max depth {MAX_DIR_DEPTH}"),
        });
    }
    let entries = read_dir_entries_fd(src_fd, prefix)?;
    for name in entries {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let stat = fstatat_nofollow(src_fd, &name, &rel)?;
        let ftype = stat.st_mode & libc::S_IFMT;
        if ftype == libc::S_IFLNK {
            return Err(PackError::SymlinkForbidden { path: rel });
        } else if ftype == libc::S_IFDIR {
            budget.record_entry()?;
            let sub_src = openat_dir_nofollow(src_fd, &name, &rel)?;
            let c_name = CString::new(name.as_str()).map_err(|_| PackError::PathTraversal {
                path: rel.clone(),
            })?;
            // SAFETY: `dst_fd` is an open directory fd and `c_name` is a single validated name.
            let rc = unsafe { libc::mkdirat(dst_fd, c_name.as_ptr(), 0o700) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                return Err(PackError::InstallFailed {
                    reason: format!("mkdirat '{rel}' failed: {err}"),
                });
            }
            let sub_dst = openat_dir_nofollow(dst_fd, &name, &rel)?;
            fchmod_fd(sub_dst.as_raw_fd(), 0o700, &rel)?;
            copy_dir_nofollow(
                sub_src.as_raw_fd(),
                sub_dst.as_raw_fd(),
                &rel,
                depth + 1,
                budget,
            )?;
            fsync_fd(sub_dst.as_raw_fd(), Path::new(&rel))?;
        } else if ftype == libc::S_IFREG {
            budget.record_entry()?;
            let in_fd = openat_reg_nofollow(src_fd, &name, &rel)?;
            // Enforce remaining pack byte budget directly on the actual bytes read (TOCTOU-safe).
            let remaining = budget.remaining_bytes();
            let data = read_fd_bounded(in_fd, &rel, remaining)?;
            budget.record_bytes(data.len() as u64)?;
            write_reg_file_0600(dst_fd, &name, &rel, &data)?;
        } else {
            return Err(PackError::NonRegularFile { path: rel });
        }
    }
    Ok(())
}

fn write_reg_file_0600(
    dir_fd: RawFd,
    name: &str,
    rel: &str,
    data: &[u8],
) -> Result<(), PackError> {
    let c_name = CString::new(name).map_err(|_| PackError::PathTraversal {
        path: rel.to_owned(),
    })?;
    // SAFETY: `dir_fd` is an open directory fd, `c_name` is NUL-terminated; O_CREAT|O_EXCL|O_NOFOLLOW
    // guarantees we never follow a symlink or overwrite an existing file inside staging.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            c_name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return Err(PackError::InstallFailed {
            reason: format!("failed to create staged file '{rel}': {err}"),
        });
    }
    // SAFETY: `fd >= 0` is a newly created owned file descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    fchmod_fd(owned.as_raw_fd(), 0o600, rel)?;
    let mut file = File::from(owned);
    file.write_all(data).map_err(|e| PackError::InstallFailed {
        reason: format!("write failed for '{rel}': {e}"),
    })?;
    file.sync_all().map_err(|e| PackError::InstallFailed {
        reason: format!("fsync failed for '{rel}': {e}"),
    })?;
    Ok(())
}

fn resolve_install_slug(
    validated: &crate::ValidatedPack,
    src_dir: &Path,
) -> Result<String, PackError> {
    let slug = if let Some(id) = validated.manifest.pack_id() {
        id
    } else {
        src_dir
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| PackError::InstallFailed {
                reason: "standalone sprite pack requires valid source directory slug".to_owned(),
            })?
    };
    if !is_ascii_slug(slug, 1, 32, true, b"_-") {
        return Err(PackError::PathTraversal {
            path: slug.to_owned(),
        });
    }
    Ok(slug.to_owned())
}

fn openat_dir_nofollow(dir_fd: RawFd, name: &str, display_path: &str) -> Result<OwnedFd, PackError> {
    let c_name = CString::new(name).map_err(|_| PackError::PathTraversal {
        path: display_path.to_owned(),
    })?;
    // SAFETY: `dir_fd` is an open directory fd and `c_name` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return Err(classify_openat_error(dir_fd, name, display_path, err));
    }
    // SAFETY: `fd >= 0` is a newly opened owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat_reg_nofollow(dir_fd: RawFd, name: &str, display_path: &str) -> Result<OwnedFd, PackError> {
    let c_name = CString::new(name).map_err(|_| PackError::PathTraversal {
        path: display_path.to_owned(),
    })?;
    // SAFETY: `dir_fd` is an open directory fd and `c_name` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return Err(classify_openat_error(dir_fd, name, display_path, err));
    }
    // SAFETY: `fd >= 0` is a newly opened owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `owned` is an open descriptor and `stat_buf` is valid writable memory.
    let rc = unsafe { libc::fstat(owned.as_raw_fd(), &mut stat_buf) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        return Err(PackError::Io {
            path: display_path.to_owned(),
            message: err.to_string(),
        });
    }
    let ftype = stat_buf.st_mode & libc::S_IFMT;
    if ftype == libc::S_IFLNK {
        return Err(PackError::SymlinkForbidden {
            path: display_path.to_owned(),
        });
    }
    if ftype != libc::S_IFREG {
        return Err(PackError::NonRegularFile {
            path: display_path.to_owned(),
        });
    }
    Ok(owned)
}

fn read_fd_bounded(fd: OwnedFd, display_path: &str, max_bytes: usize) -> Result<Vec<u8>, PackError> {
    let file = File::from(fd);
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| PackError::Io {
            path: display_path.to_owned(),
            message: e.to_string(),
        })?;
    if buf.len() > max_bytes {
        return Err(PackError::PackBudgetExceeded {
            reason: format!("file '{display_path}' exceeds maximum allowed size {max_bytes} bytes"),
        });
    }
    Ok(buf)
}

pub(crate) fn read_dir_entries_fd(dir_fd: RawFd, prefix: &str) -> Result<Vec<String>, PackError> {
    // SAFETY: `dir_fd` is an open directory descriptor; `F_DUPFD_CLOEXEC` duplicates it safely.
    let dup_fd = unsafe { libc::fcntl(dir_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        let err = io::Error::last_os_error();
        return Err(PackError::Io {
            path: prefix.to_owned(),
            message: err.to_string(),
        });
    }
    // SAFETY: `dup_fd` is a valid owned directory descriptor; `fdopendir` assumes ownership on success.
    let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
    if dir_ptr.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed so we still own `dup_fd` and must close it.
        unsafe { libc::close(dup_fd) };
        return Err(PackError::Io {
            path: prefix.to_owned(),
            message: err.to_string(),
        });
    }

    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was returned by `fdopendir` and is closed exactly once here.
            unsafe { libc::closedir(self.0) };
        }
    }
    let _guard = DirGuard(dir_ptr);

    // Rewind so repeated reads on the same open directory description never start at EOF.
    // SAFETY: `dir_ptr` is a valid open `DIR*` stream.
    unsafe { libc::rewinddir(dir_ptr) };

    let mut names = Vec::new();
    loop {
        set_errno(0);
        // SAFETY: `dir_ptr` is a valid open `DIR*` stream.
        let entry = unsafe { libc::readdir(dir_ptr) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(PackError::Io {
                    path: prefix.to_owned(),
                    message: err.to_string(),
                });
            }
            break;
        }
        // SAFETY: `entry` is non-null and `d_name` is a NUL-terminated C string.
        let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = c_name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name = std::str::from_utf8(bytes)
            .map_err(|_| PackError::PathTraversal {
                path: format!("{prefix}/<non-utf8>"),
            })?
            .to_owned();
        names.push(name);
    }
    names.sort();
    Ok(names)
}

fn fstatat_nofollow_opt(
    dir_fd: RawFd,
    name: &str,
    display_path: &str,
) -> Result<Option<libc::stat>, PackError> {
    let c_name = CString::new(name).map_err(|_| PackError::PathTraversal {
        path: display_path.to_owned(),
    })?;
    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is an open directory fd, `c_name` is NUL-terminated, and `stat_buf` is valid.
    let rc = unsafe {
        libc::fstatat(
            dir_fd,
            c_name.as_ptr(),
            &mut stat_buf,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(PackError::Io {
            path: display_path.to_owned(),
            message: err.to_string(),
        });
    }
    Ok(Some(stat_buf))
}

pub(crate) fn fstatat_nofollow(dir_fd: RawFd, name: &str, display_path: &str) -> Result<libc::stat, PackError> {
    fstatat_nofollow_opt(dir_fd, name, display_path)?.ok_or_else(|| PackError::Io {
        path: display_path.to_owned(),
        message: "entry not found".to_owned(),
    })
}

fn lstat_file_type(path: &Path) -> Result<Option<libc::mode_t>, PackError> {
    let c_path = path_to_cstring_nofollow(path)?;
    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is NUL-terminated with trailing slashes stripped; `stat_buf` is valid.
    let rc = unsafe { libc::lstat(c_path.as_ptr(), &mut stat_buf) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(PackError::Io {
            path: path.display().to_string(),
            message: err.to_string(),
        });
    }
    Ok(Some(stat_buf.st_mode & libc::S_IFMT))
}

fn posix_renameat(dir_fd: RawFd, from: &str, to: &str) -> Result<(), PackError> {
    let c_from = CString::new(from).map_err(|_| PackError::PathTraversal {
        path: from.to_owned(),
    })?;
    let c_to = CString::new(to).map_err(|_| PackError::PathTraversal {
        path: to.to_owned(),
    })?;
    // SAFETY: `dir_fd` is an open directory fd and both names are valid NUL-terminated C strings.
    let rc = unsafe { libc::renameat(dir_fd, c_from.as_ptr(), dir_fd, c_to.as_ptr()) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        return Err(PackError::InstallFailed {
            reason: format!("renameat('{from}' -> '{to}') failed: {err}"),
        });
    }
    Ok(())
}

fn fchmod_fd(fd: RawFd, mode: libc::mode_t, label: &str) -> Result<(), PackError> {
    // SAFETY: `fd` is a valid open descriptor owned by the caller.
    let rc = unsafe { libc::fchmod(fd, mode) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        return Err(PackError::InstallFailed {
            reason: format!("fchmod {mode:04o} on '{label}' failed: {err}"),
        });
    }
    Ok(())
}

fn fsync_fd(fd: RawFd, path: &Path) -> Result<(), PackError> {
    // SAFETY: `fd` is a valid open descriptor.
    let rc = unsafe { libc::fsync(fd) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        return Err(PackError::InstallFailed {
            reason: format!("fsync('{}') failed: {err}", path.display()),
        });
    }
    Ok(())
}

/// Converts a path to `CString`, stripping trailing `/` bytes (preserving bare `"/"`)
/// so POSIX `open(..., O_NOFOLLOW)` and `lstat` never follow trailing-slash symlinks.
fn path_to_cstring_nofollow(path: &Path) -> Result<CString, PackError> {
    let mut bytes = path.as_os_str().as_bytes();
    while bytes.len() > 1 && bytes.ends_with(b"/") {
        bytes = &bytes[..bytes.len() - 1];
    }
    CString::new(bytes).map_err(|_| PackError::PathTraversal {
        path: path.display().to_string(),
    })
}

fn classify_root_open_error(path: &Path, err: io::Error) -> PackError {
    let raw = err.raw_os_error();
    if raw == Some(libc::ELOOP) {
        return PackError::SymlinkForbidden {
            path: path.display().to_string(),
        };
    }
    if raw == Some(libc::ENOTDIR) {
        if let Ok(Some(ftype)) = lstat_file_type(path) {
            if ftype == libc::S_IFLNK {
                return PackError::SymlinkForbidden {
                    path: path.display().to_string(),
                };
            }
        }
    }
    PackError::Io {
        path: path.display().to_string(),
        message: err.to_string(),
    }
}

fn classify_openat_error(dir_fd: RawFd, name: &str, display_path: &str, err: io::Error) -> PackError {
    let raw = err.raw_os_error();
    if raw == Some(libc::ELOOP) {
        return PackError::SymlinkForbidden {
            path: display_path.to_owned(),
        };
    }
    if raw == Some(libc::ENOTDIR) {
        if let Ok(Some(stat)) = fstatat_nofollow_opt(dir_fd, name, display_path) {
            if (stat.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                return PackError::SymlinkForbidden {
                    path: display_path.to_owned(),
                };
            }
        }
    }
    PackError::Io {
        path: display_path.to_owned(),
        message: err.to_string(),
    }
}

#[cfg(target_os = "macos")]
fn set_errno(val: libc::c_int) {
    // SAFETY: `__error()` returns a valid thread-local pointer to `errno` on macOS.
    unsafe {
        *libc::__error() = val;
    }
}

#[cfg(target_os = "linux")]
fn set_errno(val: libc::c_int) {
    // SAFETY: `__errno_location()` returns a valid thread-local pointer to `errno` on Linux.
    unsafe {
        *libc::__errno_location() = val;
    }
}
