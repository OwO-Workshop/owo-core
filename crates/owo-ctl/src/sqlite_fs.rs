//! Zero-`rusqlite` SQLite header and hardened FS helpers shared by `owo-cli` and `owo-sqlite`.
//! Reads use `O_NOFOLLOW` and never open a SQLite connection.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::CtlError;

/// Platform `O_NOFOLLOW` flag for symlink-safe opens.
pub const O_NOFOLLOW: i32 = libc::O_NOFOLLOW;

/// SQLite 3 file header magic bytes (`[0..16]`).
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Byte offset of `PRAGMA user_version` (big-endian `u32`) in the SQLite file header.
pub const SQLITE_USER_VERSION_OFFSET: usize = 60;

/// Minimum SQLite header bytes needed to read `user_version` (`[60..64]`).
pub const SQLITE_HEADER_MIN_LEN: usize = 64;

/// Canonical version ledger filename written beside managed SQLite databases.
pub const DB_VERSIONS_FILENAME: &str = "db-versions.json";

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Opens `path` with `O_NOFOLLOW | O_NONBLOCK`, refusing symlinks and non-regular files.
pub fn open_regular_nofollow(path: &Path) -> Result<File, CtlError> {
    match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => {
            let meta = file
                .metadata()
                .map_err(|err| CtlError::io(format!("fstat '{}'", path.display()), err))?;
            if !meta.is_file() {
                return Err(CtlError::InvalidPath {
                    path: path.display().to_string(),
                    reason: "not a regular file".into(),
                });
            }
            Ok(file)
        }
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            Err(CtlError::SymlinkRefused(path.to_path_buf()))
        }
        Err(err) => Err(CtlError::io(format!("open '{}'", path.display()), err)),
    }
}

/// Reads `PRAGMA user_version` from SQLite header bytes `[60..64]` without `rusqlite`.
pub fn read_sqlite_header_user_version(path: &Path) -> Result<u32, CtlError> {
    let mut file = open_regular_nofollow(path)?;
    let mut header = [0u8; SQLITE_HEADER_MIN_LEN];
    file.read_exact(&mut header)
        .map_err(|err| CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: format!("truncated SQLite header: {err}"),
        })?;
    if &header[..SQLITE_MAGIC.len()] != SQLITE_MAGIC {
        return Err(CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: "SQLite format 3 magic mismatch".into(),
        });
    }
    Ok(u32::from_be_bytes([
        header[SQLITE_USER_VERSION_OFFSET],
        header[SQLITE_USER_VERSION_OFFSET + 1],
        header[SQLITE_USER_VERSION_OFFSET + 2],
        header[SQLITE_USER_VERSION_OFFSET + 3],
    ]))
}

/// Copies a restored database onto `<db>.lkg` atomically at `0600` without opening SQLite.
///
/// Refuses symlinks on both source and destination, fails closed on tampered `0o022`/`0o7000`
/// source or parent permissions, fsyncs the staged file, renames, and fsyncs the parent
/// directory via `O_NOFOLLOW | O_DIRECTORY`.
pub fn refresh_lkg_from_db_file(db_path: &Path) -> Result<PathBuf, CtlError> {
    harden_regular_file_0600(db_path)?;
    let dest = append_suffix(db_path, ".lkg");
    copy_atomic_0600(db_path, &dest, "lkg-refresh", true)?;
    Ok(dest)
}

fn current_euid() -> u32 {
    crate::transport::current_euid()
}

fn parent_dir_nonempty(path: &Path) -> Result<&Path, CtlError> {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: "has no parent directory".into(),
        })
}

/// Returns `Ok(Some(meta))` for a non-symlink entry, `Ok(None)` when absent, or
/// [`CtlError::SymlinkRefused`] when `path` is a symlink (stripping trailing `/` first so
/// POSIX `lstat` cannot dereference a trailing-slash directory symlink).
pub fn check_not_symlink(path: &Path) -> Result<Option<fs::Metadata>, CtlError> {
    let clean = crate::capture::strip_trailing_slashes(path);
    match fs::symlink_metadata(&clean) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(CtlError::SymlinkRefused(clean));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CtlError::io(format!("stat '{}'", clean.display()), err)),
    }
}

fn map_dir_open_err(dir: &Path, context: &str, err: std::io::Error) -> CtlError {
    let clean = crate::capture::strip_trailing_slashes(dir);
    match err.raw_os_error() {
        Some(libc::ELOOP) => CtlError::SymlinkRefused(clean),
        // macOS returns ENOTDIR (not ELOOP) when O_DIRECTORY | O_NOFOLLOW hits a symlink.
        Some(libc::ENOTDIR)
            if fs::symlink_metadata(&clean)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false) =>
        {
            CtlError::SymlinkRefused(clean)
        }
        Some(libc::ENOTDIR) => CtlError::InvalidPath {
            path: clean.display().to_string(),
            reason: "not a directory".into(),
        },
        _ => CtlError::io(format!("{context} '{}'", clean.display()), err),
    }
}

/// Fsyncs a directory via an `O_NOFOLLOW | O_DIRECTORY` FD after atomic renames or sidecar unlinks,
/// stripping trailing `/` so POSIX `open` never dereferences a trailing-slash directory symlink.
pub fn fsync_dir(dir: &Path) -> Result<(), CtlError> {
    let clean = crate::capture::strip_trailing_slashes(dir);
    let dir_fd = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | libc::O_DIRECTORY)
        .open(&clean)
        .map_err(|err| map_dir_open_err(&clean, "open dir for fsync", err))?;
    let meta = dir_fd
        .metadata()
        .map_err(|err| CtlError::io(format!("fstat dir '{}'", clean.display()), err))?;
    if !meta.is_dir() {
        return Err(CtlError::InvalidPath {
            path: clean.display().to_string(),
            reason: "not a directory".into(),
        });
    }
    dir_fd
        .sync_all()
        .map_err(|err| CtlError::io(format!("fsync dir '{}'", clean.display()), err))
}

/// Creates `dir` (recursively) at `0700` if missing, refusing symlinks (including trailing-slash
/// directory symlinks), failing closed on wrong owner UID, special mode bits (`mode & 0o7000 != 0`),
/// or group/world-writable modes (`mode & 0o022 != 0`), and tightening safe read/exec-excessive
/// permissions to `0700` with post-`fchmod` verification.
pub fn ensure_dir_0700(dir: &Path) -> Result<(), CtlError> {
    ensure_dir_internal(dir, true)
}

/// Creates an external directory at `0700` only if absent, refusing symlinks without `chmod`ing
/// an already-existing system or user directory.
pub fn ensure_external_dir(dir: &Path) -> Result<(), CtlError> {
    ensure_dir_internal(dir, false)
}

fn ensure_dir_internal(dir: &Path, tighten_existing: bool) -> Result<(), CtlError> {
    let clean = crate::capture::strip_trailing_slashes(dir);
    if check_not_symlink(&clean)?.is_none() {
        let _umask = crate::umask::UmaskGuard::restrict_077()?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&clean)
            .map_err(|err| CtlError::io(format!("mkdir 0700 '{}'", clean.display()), err))?;
    }
    if tighten_existing {
        let dir_fd = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&clean)
            .map_err(|err| map_dir_open_err(&clean, "open dir", err))?;
        let fd_meta = dir_fd
            .metadata()
            .map_err(|err| CtlError::io(format!("fstat dir '{}'", clean.display()), err))?;
        if !fd_meta.is_dir() {
            return Err(CtlError::InvalidPath {
                path: clean.display().to_string(),
                reason: "ceased to be a directory before permission check".into(),
            });
        }
        let expected_uid = current_euid();
        let uid = fd_meta.uid();
        let mode = fd_meta.permissions().mode() & 0o7777;
        if uid != expected_uid {
            return Err(CtlError::InsecurePermissions {
                path: clean,
                mode,
                uid,
                expected_uid,
                reason: "directory is not owned by the current effective user".into(),
            });
        }
        if (mode & 0o7000) != 0 {
            return Err(CtlError::InsecurePermissions {
                path: clean.clone(),
                mode,
                uid,
                expected_uid,
                reason: format!(
                    "refusing directory with disallowed special mode bits (mode {mode:04o}); inspect contents and run `chmod 0700 '{}'` or remove it manually",
                    clean.display()
                ),
            });
        }
        if (mode & 0o022) != 0 {
            return Err(CtlError::InsecurePermissions {
                path: clean.clone(),
                mode,
                uid,
                expected_uid,
                reason: format!(
                    "refusing group/world-writable directory (mode {mode:04o}, possible tampering); inspect contents and run `chmod 0700 '{}'` or remove it manually",
                    clean.display()
                ),
            });
        }
        if mode != 0o700 {
            dir_fd
                .set_permissions(fs::Permissions::from_mode(0o700))
                .map_err(|err| CtlError::io(format!("chmod 0700 '{}'", clean.display()), err))?;
            let verified = dir_fd.metadata().map_err(|err| {
                CtlError::io(format!("verify fstat dir '{}'", clean.display()), err)
            })?;
            let verified_mode = verified.permissions().mode() & 0o7777;
            if verified_mode != 0o700 {
                return Err(CtlError::InsecurePermissions {
                    path: clean,
                    mode: verified_mode,
                    uid: verified.uid(),
                    expected_uid,
                    reason: "directory permissions must be 0700".into(),
                });
            }
        }
    } else {
        let Some(meta) = check_not_symlink(&clean)? else {
            return Err(CtlError::InvalidPath {
                path: clean.display().to_string(),
                reason: "directory vanished after creation".into(),
            });
        };
        if !meta.is_dir() {
            return Err(CtlError::InvalidPath {
                path: clean.display().to_string(),
                reason: "exists and is not a directory".into(),
            });
        }
    }
    Ok(())
}

/// Hardens an existing regular file to `0600` via an `O_NOFOLLOW | O_NONBLOCK` FD, failing
/// closed on wrong owner UID, special mode bits (`mode & 0o7000 != 0`), or group/world-writable
/// modes (`mode & 0o022 != 0`), with post-`fchmod` verification.
pub fn harden_regular_file_0600(path: &Path) -> Result<(), CtlError> {
    let file = open_regular_nofollow(path)?;
    let meta = file
        .metadata()
        .map_err(|err| CtlError::io(format!("fstat '{}'", path.display()), err))?;
    let expected_uid = current_euid();
    let uid = meta.uid();
    let mode = meta.permissions().mode() & 0o7777;
    if uid != expected_uid {
        return Err(CtlError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: "file is not owned by the current effective user".into(),
        });
    }
    if (mode & 0o7000) != 0 {
        return Err(CtlError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: format!(
                "refusing file with disallowed special mode bits (mode {mode:04o}); inspect contents and run `chmod 0600 '{}'` or remove it manually",
                path.display()
            ),
        });
    }
    if (mode & 0o022) != 0 {
        return Err(CtlError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: format!(
                "refusing group/world-writable file (mode {mode:04o}, possible tampering); inspect contents and run `chmod 0600 '{}'` or remove it manually",
                path.display()
            ),
        });
    }
    if mode != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| CtlError::io(format!("chmod 0600 '{}'", path.display()), err))?;
        let verified = file
            .metadata()
            .map_err(|err| CtlError::io(format!("verify fstat '{}'", path.display()), err))?;
        let verified_mode = verified.permissions().mode() & 0o7777;
        if verified_mode != 0o600 {
            return Err(CtlError::InsecurePermissions {
                path: path.to_path_buf(),
                mode: verified_mode,
                uid: verified.uid(),
                expected_uid,
                reason: "file permissions must be 0600".into(),
            });
        }
    }
    Ok(())
}

/// Hardens `path` via [`harden_regular_file_0600`] when present, returning `Ok(())` when absent.
///
/// Dangling symlinks still fail closed with [`CtlError::SymlinkRefused`].
pub fn harden_regular_file_0600_if_exists(path: &Path) -> Result<(), CtlError> {
    match harden_regular_file_0600(path) {
        Ok(()) => Ok(()),
        Err(CtlError::Io { ref source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Appends `suffix` to `path` without inserting a path separator.
pub fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Unique sibling temp path for atomic writes.
pub fn unique_tmp_path(base: &Path, tag: &str) -> PathBuf {
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    append_suffix(base, &format!(".{tag}.{}.{seq}.tmp", std::process::id()))
}

/// RAII cleanup guard removing an uncommitted temp file or staging directory on error.
pub struct TempPathGuard {
    path: PathBuf,
    is_dir: bool,
    armed: bool,
}

impl TempPathGuard {
    /// Arms a file cleanup guard.
    pub fn file(path: PathBuf) -> Self {
        Self {
            path,
            is_dir: false,
            armed: true,
        }
    }

    /// Arms a directory cleanup guard.
    pub fn dir(path: PathBuf) -> Self {
        Self {
            path,
            is_dir: true,
            armed: true,
        }
    }

    /// Keeps the path after a successful commit.
    pub fn disarm(&mut self) {
        self.armed = false;
    }

    /// Guarded path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if self.armed {
            if self.is_dir {
                let _ = fs::remove_dir_all(&self.path);
            } else {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Shared atomic `0600` file staging, pre-rename hook, `rename`, and parent directory `fsync`.
pub fn stage_and_commit_0600<T, E, W, B>(
    dest: &Path,
    tag: &str,
    enforce_parent_0700: bool,
    write_fn: W,
    before_rename: B,
) -> Result<T, E>
where
    E: From<CtlError>,
    W: FnOnce(&mut File) -> Result<T, E>,
    B: FnOnce(&Path) -> Result<(), E>,
{
    if let Some(meta) = check_not_symlink(dest).map_err(E::from)?
        && meta.is_dir()
    {
        return Err(E::from(CtlError::InvalidPath {
            path: dest.display().to_string(),
            reason: "refusing to overwrite directory with a file".into(),
        }));
    }
    let parent = parent_dir_nonempty(dest).map_err(E::from)?;
    if enforce_parent_0700 {
        ensure_dir_0700(parent).map_err(E::from)?;
    } else {
        ensure_external_dir(parent).map_err(E::from)?;
    }

    let mut tmp = TempPathGuard::file(unique_tmp_path(dest, tag));
    let outcome = {
        let mut writer = {
            let _umask = crate::umask::UmaskGuard::restrict_077().map_err(E::from)?;
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(O_NOFOLLOW)
                .open(tmp.path())
                .map_err(|err| {
                    E::from(CtlError::io(
                        format!("create '{}'", tmp.path().display()),
                        err,
                    ))
                })?
        };
        writer
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                E::from(CtlError::io(
                    format!("chmod 0600 '{}'", tmp.path().display()),
                    err,
                ))
            })?;
        let res = write_fn(&mut writer)?;
        writer.sync_all().map_err(|err| {
            E::from(CtlError::io(
                format!("fsync '{}'", tmp.path().display()),
                err,
            ))
        })?;
        res
    };

    before_rename(tmp.path())?;

    fs::rename(tmp.path(), dest).map_err(|err| {
        E::from(CtlError::io(
            format!("rename '{}' -> '{}'", tmp.path().display(), dest.display()),
            err,
        ))
    })?;
    tmp.disarm();
    fsync_dir(parent).map_err(E::from)?;
    Ok(outcome)
}

/// Atomically writes `bytes` to `dest` with `0600` perms and `0700` parent enforcement.
pub fn write_atomic_0600(dest: &Path, bytes: &[u8], tag: &str) -> Result<(), CtlError> {
    stage_and_commit_0600(
        dest,
        tag,
        true,
        |file| {
            file.write_all(bytes)
                .map_err(|err| CtlError::io(format!("write '{}'", dest.display()), err))
        },
        |_| Ok(()),
    )
}

/// Atomically writes `bytes` to `dest` at `0600` without mutating an existing external parent's mode.
pub fn write_atomic_0600_external(dest: &Path, bytes: &[u8], tag: &str) -> Result<(), CtlError> {
    stage_and_commit_0600(
        dest,
        tag,
        false,
        |file| {
            file.write_all(bytes)
                .map_err(|err| CtlError::io(format!("write '{}'", dest.display()), err))
        },
        |_| Ok(()),
    )
}

/// Atomically copies regular file `src` to `dest` with `0600` permissions (`O_NOFOLLOW` on both).
pub fn copy_atomic_0600(
    src: &Path,
    dest: &Path,
    tag: &str,
    enforce_parent_0700: bool,
) -> Result<u64, CtlError> {
    let mut reader = open_regular_nofollow(src)?;
    stage_and_commit_0600(
        dest,
        tag,
        enforce_parent_0700,
        |writer| {
            std::io::copy(&mut reader, writer).map_err(|err| {
                CtlError::io(
                    format!("copy '{}' -> '{}'", src.display(), dest.display()),
                    err,
                )
            })
        },
        |_| Ok(()),
    )
}

/// Removes stale SQLite `-wal` and `-shm` sidecar files for `db_path`, refusing symlinks.
/// Returns `true` if any sidecar was removed.
pub fn remove_sqlite_sidecars(db_path: &Path) -> Result<bool, CtlError> {
    let mut removed = false;
    for suffix in ["-wal", "-shm"] {
        let sidecar = append_suffix(db_path, suffix);
        if check_not_symlink(&sidecar)?.is_some() {
            fs::remove_file(&sidecar).map_err(|err| {
                CtlError::io(format!("remove stale '{}'", sidecar.display()), err)
            })?;
            removed = true;
        }
    }
    if removed && let Ok(parent) = parent_dir_nonempty(db_path) {
        fsync_dir(parent)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    fn write_header(path: &Path, version: u32) -> Result<(), String> {
        let mut bytes = vec![0u8; 64];
        bytes[..16].copy_from_slice(SQLITE_MAGIC);
        bytes[60..64].copy_from_slice(&version.to_be_bytes());
        let mut file = File::create(path).map_err(|e| e.to_string())?;
        file.write_all(&bytes).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn temp_dir(tag: &str) -> Result<PathBuf, String> {
        let dir = std::env::temp_dir().join(format!(
            "owo-sqlite-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(dir)
    }

    #[test]
    fn header_user_version_round_trip() -> Result<(), String> {
        let dir = temp_dir("header")?;
        let path = dir.join("t.db");
        write_header(&path, 7)?;
        let version = read_sqlite_header_user_version(&path).map_err(|e| e.to_string())?;
        if version != 7 {
            return Err(format!("expected 7, got {version}"));
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn header_refuses_symlink() -> Result<(), String> {
        let dir = temp_dir("symlink")?;
        let target = dir.join("real.db");
        let link = dir.join("link.db");
        write_header(&target, 1)?;
        let _ = fs::remove_file(&link);
        symlink(&target, &link).map_err(|e| e.to_string())?;
        if read_sqlite_header_user_version(&link).is_ok() {
            return Err("symlink header read must fail closed".into());
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn harden_refuses_group_world_writable_file() -> Result<(), String> {
        let dir = temp_dir("harden-ww")?;
        let path = dir.join("secret");
        write_header(&path, 1)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).map_err(|e| e.to_string())?;
        let err = match harden_regular_file_0600(&path) {
            Ok(()) => {
                let _ = fs::remove_dir_all(&dir);
                return Err("group/world-writable file must fail closed".into());
            }
            Err(err) => err.to_string(),
        };
        if !err.contains("chmod 0600") {
            let _ = fs::remove_dir_all(&dir);
            return Err(format!("expected chmod 0600 guidance, got {err}"));
        }
        let mode = fs::metadata(&path).map_err(|e| e.to_string())?.mode() & 0o777;
        let _ = fs::remove_dir_all(&dir);
        if mode != 0o666 {
            return Err(format!("fail-closed must not chmod, got {mode:04o}"));
        }
        Ok(())
    }

    #[test]
    fn ensure_dir_refuses_group_world_writable_dir() -> Result<(), String> {
        let dir = temp_dir("dir-ww")?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).map_err(|e| e.to_string())?;
        let err = match ensure_dir_0700(&dir) {
            Ok(()) => {
                let _ = fs::remove_dir_all(&dir);
                return Err("group/world-writable directory must fail closed".into());
            }
            Err(err) => err.to_string(),
        };
        let mode = fs::metadata(&dir).map_err(|e| e.to_string())?.mode() & 0o777;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&dir);
        if !err.contains("chmod 0700") {
            return Err(format!("expected chmod 0700 guidance, got {err}"));
        }
        if mode != 0o777 {
            return Err(format!("fail-closed must not chmod, got {mode:04o}"));
        }
        Ok(())
    }

    #[test]
    fn write_atomic_0600_round_trip() -> Result<(), String> {
        let dir = temp_dir("atomic")?;
        let dest = dir.join("note");
        write_atomic_0600(&dest, b"hello", "note").map_err(|e| e.to_string())?;
        let mode = fs::metadata(&dest).map_err(|e| e.to_string())?.mode() & 0o777;
        let bytes = fs::read(&dest).map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        if mode != 0o600 {
            return Err(format!("expected 0600, got {mode:04o}"));
        }
        if bytes != b"hello" {
            return Err("atomic write payload mismatch".into());
        }
        Ok(())
    }

    #[test]
    fn fsync_dir_and_ensure_dir_refuse_symlink_including_trailing_slash() -> Result<(), String> {
        let dir = temp_dir("fsync-sym")?;
        let real = dir.join("real");
        let link = dir.join("link");
        fs::create_dir_all(&real).map_err(|e| e.to_string())?;
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        symlink(&real, &link).map_err(|e| e.to_string())?;
        let link_trailing = PathBuf::from(format!("{}/", link.display()));

        // Nearest valid passing neighbor: real directory succeeds.
        fsync_dir(&real).map_err(|e| e.to_string())?;
        ensure_dir_0700(&real).map_err(|e| e.to_string())?;

        for bad in [&link, &link_trailing] {
            match fsync_dir(bad) {
                Err(CtlError::SymlinkRefused(p)) if p == link => {}
                other => {
                    let _ = fs::remove_dir_all(&dir);
                    return Err(format!("fsync_dir({bad:?}) must refuse symlink, got {other:?}"));
                }
            }
            match ensure_dir_0700(bad) {
                Err(CtlError::SymlinkRefused(p)) if p == link => {}
                other => {
                    let _ = fs::remove_dir_all(&dir);
                    return Err(format!(
                        "ensure_dir_0700({bad:?}) must refuse symlink, got {other:?}"
                    ));
                }
            }
            match check_not_symlink(bad) {
                Err(CtlError::SymlinkRefused(p)) if p == link => {}
                other => {
                    let _ = fs::remove_dir_all(&dir);
                    return Err(format!(
                        "check_not_symlink({bad:?}) must refuse symlink, got {other:?}"
                    ));
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn special_mode_bits_07000_fail_closed_on_dir_and_file() -> Result<(), String> {
        let dir = temp_dir("special-bits")?;
        let sticky_dir = dir.join("sticky-dir");
        fs::create_dir_all(&sticky_dir).map_err(|e| e.to_string())?;
        fs::set_permissions(&sticky_dir, fs::Permissions::from_mode(0o1700))
            .map_err(|e| e.to_string())?;
        match ensure_dir_0700(&sticky_dir) {
            Err(CtlError::InsecurePermissions { mode, .. }) if (mode & 0o7000) == 0o1000 => {}
            other => {
                let _ = fs::set_permissions(&sticky_dir, fs::Permissions::from_mode(0o700));
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("01700 dir must fail closed, got {other:?}"));
            }
        }
        let dir_mode = fs::symlink_metadata(&sticky_dir)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o7777;
        let _ = fs::set_permissions(&sticky_dir, fs::Permissions::from_mode(0o700));
        if dir_mode != 0o1700 {
            let _ = fs::remove_dir_all(&dir);
            return Err(format!("01700 dir must not be chmodded, got {dir_mode:04o}"));
        }

        let sticky_file = dir.join("sticky.db");
        write_header(&sticky_file, 1)?;
        fs::set_permissions(&sticky_file, fs::Permissions::from_mode(0o1600))
            .map_err(|e| e.to_string())?;
        match harden_regular_file_0600(&sticky_file) {
            Err(CtlError::InsecurePermissions { mode, .. }) if (mode & 0o7000) == 0o1000 => {}
            other => {
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("01600 file must fail closed, got {other:?}"));
            }
        }
        let file_mode = fs::symlink_metadata(&sticky_file)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o7777;
        let _ = fs::remove_dir_all(&dir);
        if file_mode != 0o1600 {
            return Err(format!("01600 file must not be chmodded, got {file_mode:04o}"));
        }
        Ok(())
    }

    #[test]
    fn harden_regular_file_0600_if_exists_handles_missing_dangling_0664_and_0644()
    -> Result<(), String> {
        let dir = temp_dir("if-exists")?;
        harden_regular_file_0600_if_exists(&dir.join("absent.db")).map_err(|e| e.to_string())?;

        let dangling = dir.join("dangling.db");
        symlink(dir.join("nonexistent-target"), &dangling).map_err(|e| e.to_string())?;
        match harden_regular_file_0600_if_exists(&dangling) {
            Err(CtlError::SymlinkRefused(p)) if p == dangling => {}
            other => {
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("dangling symlink must fail closed, got {other:?}"));
            }
        }

        let bad = dir.join("group-writable.db");
        write_header(&bad, 1)?;
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o664)).map_err(|e| e.to_string())?;
        match harden_regular_file_0600_if_exists(&bad) {
            Err(CtlError::InsecurePermissions { mode, .. }) if (mode & 0o777) == 0o664 => {}
            other => {
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("0664 file must fail closed, got {other:?}"));
            }
        }

        let safe = dir.join("safe.db");
        write_header(&safe, 1)?;
        fs::set_permissions(&safe, fs::Permissions::from_mode(0o644)).map_err(|e| e.to_string())?;
        harden_regular_file_0600_if_exists(&safe).map_err(|e| e.to_string())?;
        let mode = fs::symlink_metadata(&safe)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o7777;
        let _ = fs::remove_dir_all(&dir);
        if mode != 0o600 {
            return Err(format!("0644 file must auto-tighten to 0600, got {mode:04o}"));
        }
        Ok(())
    }

    #[test]
    fn refresh_lkg_refuses_symlinks_022_and_bare_paths_and_succeeds_on_valid_neighbor()
    -> Result<(), String> {
        let dir = temp_dir("lkg-hardening")?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        let db = dir.join("app.db");
        write_header(&db, 1)?;
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
        let outside = dir.join("outside.db");
        write_header(&outside, 9)?;
        let lkg = append_suffix(&db, ".lkg");
        symlink(&outside, &lkg).map_err(|e| e.to_string())?;

        match refresh_lkg_from_db_file(&db) {
            Err(CtlError::SymlinkRefused(p)) if p == lkg => {}
            other => {
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("symlink .lkg must fail closed, got {other:?}"));
            }
        }
        if read_sqlite_header_user_version(&outside).map_err(|e| e.to_string())? != 9 {
            let _ = fs::remove_dir_all(&dir);
            return Err("symlink target must remain untouched".into());
        }
        fs::remove_file(&lkg).map_err(|e| e.to_string())?;

        // Symlink source DB must also fail closed.
        let sym_src = dir.join("sym-src.db");
        symlink(&db, &sym_src).map_err(|e| e.to_string())?;
        match refresh_lkg_from_db_file(&sym_src) {
            Err(CtlError::SymlinkRefused(p)) if p == sym_src => {}
            other => {
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("symlink src must fail closed, got {other:?}"));
            }
        }

        // Group-writable 0666 source DB must fail closed instead of being laundered into 0600 .lkg.
        fs::set_permissions(&db, fs::Permissions::from_mode(0o666)).map_err(|e| e.to_string())?;
        match refresh_lkg_from_db_file(&db) {
            Err(CtlError::InsecurePermissions { mode, .. }) if (mode & 0o777) == 0o666 => {}
            other => {
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("0666 src DB must fail closed, got {other:?}"));
            }
        }
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;

        // Bare relative filename with empty parent must fail with InvalidPath, not Io(ENOENT).
        match write_atomic_0600(Path::new("bare-relative-file.tmp"), b"x", "bare") {
            Err(CtlError::InvalidPath { .. }) => {}
            other => {
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("bare filename must return InvalidPath, got {other:?}"));
            }
        }

        // Group-writable 0775 parent fails closed without chmod.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o775)).map_err(|e| e.to_string())?;
        let res = refresh_lkg_from_db_file(&db);
        let mode_after = fs::symlink_metadata(&dir)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o777;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        match res {
            Err(CtlError::InsecurePermissions { mode, .. }) if (mode & 0o777) == 0o775 => {}
            other => {
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("0775 parent must fail closed, got {other:?}"));
            }
        }
        if mode_after != 0o775 {
            let _ = fs::remove_dir_all(&dir);
            return Err(format!(
                "fail-closed must not chmod parent, got {mode_after:04o}"
            ));
        }

        // Nearest valid passing neighbor: 0755 parent + 0600 db succeeds, tightens dir to 0700.
        let created = refresh_lkg_from_db_file(&db).map_err(|e| e.to_string())?;
        let lkg_ver = read_sqlite_header_user_version(&created).map_err(|e| e.to_string())?;
        let dir_final = fs::symlink_metadata(&dir)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o7777;
        let lkg_mode = fs::symlink_metadata(&created)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o7777;
        let _ = fs::remove_dir_all(&dir);
        if lkg_ver != 1 || dir_final != 0o700 || lkg_mode != 0o600 {
            return Err(format!(
                "passing neighbor mismatch: ver={lkg_ver}, dir={dir_final:04o}, lkg={lkg_mode:04o}"
            ));
        }
        Ok(())
    }
}
