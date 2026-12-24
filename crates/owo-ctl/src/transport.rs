//! Hardened `std` `AF_UNIX` transport (`0700` dir / `0600` socket, `SUN_LEN <= 103`,
//! `_CS_DARWIN_USER_TEMP_DIR` fallback, `flock` lockfile, `umask(0o077)`, `SO_NOSIGPIPE`).

use std::ffi::CString;
use std::fs::{self, File};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use crate::{FRAME_HEADER_LEN, MAX_FRAME_BYTES, MAX_SUN_PATH_BYTES};
use crate::error::CtlError;
use crate::model::is_valid_service_id;
use crate::peer::{
    PeerAuthPolicy, VerifiedPeer, verify_client_peer_with_policy, verify_peer_with_policy,
};

/// Canonical `owod` socket filename.
pub const DEFAULT_SOCKET_NAME: &str = "owod.sock";

/// Canonical `owod` exclusive bind lock filename.
pub const DEFAULT_LOCK_NAME: &str = ".owod.lock";

/// Default `$HOME`-relative OwO root directory name (`~/.owo`).
const DEFAULT_OWO_HOME_DIR: &str = ".owo";

/// Global state subdirectory under `$OWO_HOME` (`$OWO_HOME/global`).
const DEFAULT_GLOBAL_DIR: &str = "global";

/// Runtime socket subdirectory under `$OWO_HOME/global` (`$OWO_HOME/global/run`).
const DEFAULT_RUN_DIR: &str = "run";

/// Environment variable overriding the OwO root directory (`$OWO_HOME`).
const ENV_OWO_HOME: &str = "OWO_HOME";

static UMASK_LOCK: Mutex<()> = Mutex::new(());

/// Returns the current effective Unix user ID (`geteuid()`).
#[must_use]
pub fn current_euid() -> u32 {
    // SAFETY: `geteuid()` is thread-safe and infallible.
    unsafe { libc::geteuid() }
}

/// Validates a Unix socket path against empty input, `SUN_LEN > 103`, NUL/control bytes,
/// and `..` path traversal components.
pub fn validate_socket_path(path: &Path) -> Result<(), CtlError> {
    let raw = path.as_os_str().as_bytes();
    if raw.is_empty() {
        return Err(CtlError::InvalidPath {
            path: String::new(),
            reason: "socket path is empty".into(),
        });
    }
    if raw.len() > MAX_SUN_PATH_BYTES {
        return Err(CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: format!(
                "socket path is {} bytes, exceeding {MAX_SUN_PATH_BYTES}-byte sun_path limit",
                raw.len()
            ),
        });
    }
    if raw.iter().any(|&b| b == 0 || b < 0x20) {
        return Err(CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: "socket path contains NUL or control bytes".into(),
        });
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(CtlError::InvalidPath {
                path: path.display().to_string(),
                reason: "socket path contains disallowed '..' traversal".into(),
            });
        }
    }
    Ok(())
}

/// Deterministic `owod.sock` path resolution:
/// 1. `$OWO_CTL_SOCK` (validated, must be `<= 103` B).
/// 2. `$OWO_RUNTIME_DIR/owod.sock` if set and `<= 103` B.
/// 3. `$OWO_HOME/global/run/owod.sock` (default `~/.owo/global/run/owod.sock`) if `<= 103` B.
/// 4. `<confstr(_CS_DARWIN_USER_TEMP_DIR)>/owo/owod.sock` fallback on macOS.
pub fn resolve_socket_path() -> Result<PathBuf, CtlError> {
    let env_sock = std::env::var_os("OWO_CTL_SOCK").map(PathBuf::from);
    let env_runtime = std::env::var_os("OWO_RUNTIME_DIR").map(PathBuf::from);
    let env_owo_home = std::env::var_os(ENV_OWO_HOME).map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let darwin_tmp = darwin_user_temp_dir();
    resolve_socket_path_with_home(
        env_sock.as_deref(),
        env_runtime.as_deref(),
        env_owo_home.as_deref(),
        home.as_deref(),
        darwin_tmp.as_deref(),
    )
}

/// Pure, testable socket path resolver backing [`resolve_socket_path`] (without `$OWO_HOME` override).
pub fn resolve_socket_path_with(
    env_ctl_sock: Option<&Path>,
    env_runtime_dir: Option<&Path>,
    home_dir: Option<&Path>,
    darwin_user_temp_dir: Option<&Path>,
) -> Result<PathBuf, CtlError> {
    resolve_socket_path_with_home(
        env_ctl_sock,
        env_runtime_dir,
        None,
        home_dir,
        darwin_user_temp_dir,
    )
}

/// Pure, testable socket path resolver supporting `$OWO_HOME/global/run/owod.sock`.
pub fn resolve_socket_path_with_home(
    env_ctl_sock: Option<&Path>,
    env_runtime_dir: Option<&Path>,
    env_owo_home: Option<&Path>,
    home_dir: Option<&Path>,
    darwin_user_temp_dir: Option<&Path>,
) -> Result<PathBuf, CtlError> {
    if let Some(explicit) = env_ctl_sock
        && !explicit.as_os_str().is_empty()
    {
        validate_socket_path(explicit)?;
        return Ok(explicit.to_path_buf());
    }

    let primary = if let Some(rt) = env_runtime_dir
        && !rt.as_os_str().is_empty()
    {
        Some(rt.join(DEFAULT_SOCKET_NAME))
    } else {
        let owo_home = env_owo_home
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| {
                home_dir
                    .filter(|h| !h.as_os_str().is_empty())
                    .map(|h| h.join(DEFAULT_OWO_HOME_DIR))
            });
        owo_home.map(|root| {
            root.join(DEFAULT_GLOBAL_DIR)
                .join(DEFAULT_RUN_DIR)
                .join(DEFAULT_SOCKET_NAME)
        })
    };

    if let Some(ref candidate) = primary
        && candidate.as_os_str().as_bytes().len() <= MAX_SUN_PATH_BYTES
    {
        validate_socket_path(candidate)?;
        return Ok(candidate.clone());
    }

    if let Some(tmp_dir) = darwin_user_temp_dir
        && !tmp_dir.as_os_str().is_empty()
    {
        let fallback = tmp_dir.join("owo").join(DEFAULT_SOCKET_NAME);
        validate_socket_path(&fallback)?;
        return Ok(fallback);
    }

    Err(CtlError::InvalidPath {
        path: primary
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        reason: format!(
            "cannot resolve socket path within {MAX_SUN_PATH_BYTES} bytes (no valid _CS_DARWIN_USER_TEMP_DIR fallback)"
        ),
    })
}

/// Queries macOS `confstr(_CS_DARWIN_USER_TEMP_DIR)` without trusting `$TMPDIR` or `/tmp`.
#[cfg(target_os = "macos")]
#[must_use]
pub fn darwin_user_temp_dir() -> Option<PathBuf> {
    const CS_DARWIN_USER_TEMP_DIR: libc::c_int = 65537;
    // SAFETY: `confstr(name, null, 0)` queries the required buffer size.
    let needed = unsafe { libc::confstr(CS_DARWIN_USER_TEMP_DIR, std::ptr::null_mut(), 0) };
    if needed == 0 || needed > 4096 {
        return None;
    }
    let mut buf = vec![0u8; needed];
    // SAFETY: `buf` has length `needed` writable bytes.
    let written = unsafe {
        libc::confstr(
            CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
        )
    };
    if written == 0 || written > buf.len() {
        return None;
    }
    let slice = &buf[..written.saturating_sub(1)];
    if slice.is_empty() {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(slice)))
}

#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn darwin_user_temp_dir() -> Option<PathBuf> {
    None
}

/// Ensures `dir` exists as a non-symlink directory owned by `geteuid()` with mode `0700`.
///
/// Group/world-writable directories (`mode & 0o022 != 0`) fail closed without modifying on-disk
/// permissions. Same-UID read/exec-excessive directories (e.g. `0755`) are auto-tightened to
/// `0700` via `O_DIRECTORY | O_NOFOLLOW` + `fchmod`.
pub fn ensure_socket_dir(dir: &Path) -> Result<(), CtlError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(CtlError::SymlinkRefused(dir.to_path_buf()));
        }
        Ok(_) => {}
        Err(ref err) if err.kind() == std::io::ErrorKind::NotFound => {
            let _guard = UMASK_LOCK.lock().map_err(|_| CtlError::LockPoisoned)?;
            // SAFETY: `umask()` is serialized by `UMASK_LOCK` and restored immediately.
            let prev = unsafe { libc::umask(0o077) };
            let created = fs::create_dir_all(dir);
            // SAFETY: restores the prior process umask under `UMASK_LOCK`.
            unsafe { libc::umask(prev) };
            created.map_err(|e| CtlError::io(format!("create_dir_all {}", dir.display()), e))?;
        }
        Err(err) => {
            return Err(CtlError::io(format!("lstat {}", dir.display()), err));
        }
    }

    let c_path = CString::new(dir.as_os_str().as_bytes()).map_err(|_| CtlError::InvalidPath {
        path: dir.display().to_string(),
        reason: "directory path contains NUL byte".into(),
    })?;

    // SAFETY: `c_path` is a NUL-terminated path; `O_DIRECTORY | O_NOFOLLOW` refuses symlinks atomically.
    let raw_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(CtlError::SymlinkRefused(dir.to_path_buf()));
        }
        return Err(CtlError::io(format!("open dir {}", dir.display()), err));
    }
    // SAFETY: `raw_fd` is a newly opened valid file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    // SAFETY: `libc::stat` is a plain C POD struct where all-zeros is valid.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `st` is writable.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(CtlError::io(
            format!("fstat {}", dir.display()),
            std::io::Error::last_os_error(),
        ));
    }

    let expected_uid = current_euid();
    let uid = st.st_uid;
    let mode = u32::from(st.st_mode as u16) & 0o7777;
    if uid != expected_uid {
        return Err(CtlError::InsecurePermissions {
            path: dir.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: "socket directory is not owned by the current effective user".into(),
        });
    }
    if mode & 0o022 != 0 {
        return Err(CtlError::InsecurePermissions {
            path: dir.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: format!(
                "refusing group/world-writable socket directory (mode {mode:04o}, possible tampering); inspect contents and run `chmod 0700 '{}'` or remove it manually",
                dir.display()
            ),
        });
    }
    if mode & 0o077 != 0 {
        // Safe auto-tighten for user-owned read/exec-excessive directory via verified O_NOFOLLOW fd.
        // SAFETY: `fd` refers to the verified user-owned non-symlink directory.
        if unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
            return Err(CtlError::io(
                format!("fchmod 0700 {}", dir.display()),
                std::io::Error::last_os_error(),
            ));
        }
    }
    Ok(())
}

/// Verifies a socket parent directory via `lstat`: non-symlink, directory, owned by `geteuid()`, `0700`.
pub fn verify_socket_dir(dir: &Path) -> Result<(), CtlError> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|err| CtlError::io(format!("lstat {}", dir.display()), err))?;
    if meta.file_type().is_symlink() {
        return Err(CtlError::SymlinkRefused(dir.to_path_buf()));
    }
    if !meta.is_dir() {
        return Err(CtlError::InvalidPath {
            path: dir.display().to_string(),
            reason: "socket parent is not a directory".into(),
        });
    }
    let expected_uid = current_euid();
    let uid = meta.uid();
    let mode = meta.mode() & 0o7777;
    if uid != expected_uid {
        return Err(CtlError::InsecurePermissions {
            path: dir.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: "socket directory is not owned by the current effective user".into(),
        });
    }
    if mode & 0o077 != 0 {
        return Err(CtlError::InsecurePermissions {
            path: dir.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: "socket directory exposes group or world permission bits (must be 0700)".into(),
        });
    }
    Ok(())
}

/// Verifies an existing socket path via `lstat`: non-symlink, `S_IFSOCK`, owned by `geteuid()`, `0600`.
pub fn verify_socket_file(path: &Path) -> Result<(), CtlError> {
    validate_socket_path(path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        verify_socket_dir(parent)?;
    }

    let meta = fs::symlink_metadata(path)
        .map_err(|err| CtlError::io(format!("lstat {}", path.display()), err))?;
    if meta.file_type().is_symlink() {
        return Err(CtlError::SymlinkRefused(path.to_path_buf()));
    }
    if !meta.file_type().is_socket() {
        return Err(CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: "path exists and is not a Unix domain socket".into(),
        });
    }
    let expected_uid = current_euid();
    let uid = meta.uid();
    let mode = meta.mode() & 0o7777;
    if uid != expected_uid {
        return Err(CtlError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: "socket is not owned by the current effective user".into(),
        });
    }
    if mode & 0o077 != 0 {
        return Err(CtlError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: "socket exposes group or world permission bits (must be 0600)".into(),
        });
    }
    Ok(())
}

/// Target `AF_UNIX` `SO_SNDBUF`/`SO_RCVBUF` size (`MAX_FRAME_BYTES + FRAME_HEADER_LEN` = `262_148` B).
///
/// Compile-time capped so peer input can never inflate kernel socket buffers.
pub const AF_UNIX_MTU_BUF_BYTES: usize = MAX_FRAME_BYTES + FRAME_HEADER_LEN;

const _: () = assert!(AF_UNIX_MTU_BUF_BYTES <= libc::c_int::MAX as usize);

fn is_best_effort_sockbuf_errno(errno: Option<i32>) -> bool {
    matches!(errno, Some(libc::ENOBUFS | libc::EINVAL | libc::ENOTCONN))
}

fn set_sockbuf_best_effort(
    fd: std::os::fd::RawFd,
    opt_name: libc::c_int,
    opt_label: &'static str,
    requested_bytes: usize,
) -> Result<(), CtlError> {
    let clamped = requested_bytes.min(AF_UNIX_MTU_BUF_BYTES) as libc::c_int;
    // SAFETY: `clamped` is a valid `c_int` matching `SO_SNDBUF` / `SO_RCVBUF`.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            opt_name,
            (&clamped as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if is_best_effort_sockbuf_errno(err.raw_os_error()) {
            return Ok(());
        }
        return Err(CtlError::io(opt_label, err));
    }
    Ok(())
}

/// Applies best-effort full-MTU `SO_SNDBUF` and `SO_RCVBUF` tuning (`AF_UNIX_MTU_BUF_BYTES` =
/// `262_148` B, compile-time capped and never peer-controlled) on an `AF_UNIX` socket.
///
/// Treats `ENOBUFS`, `EINVAL`, and `ENOTCONN` as a clean fallback to kernel defaults while
/// propagating descriptor errors (`EBADF`, `ENOTSOCK`) and leaving `SO_NOSIGPIPE` fail-closed.
pub fn tune_af_unix_buffers(fd: std::os::fd::RawFd) -> Result<(), CtlError> {
    set_sockbuf_best_effort(
        fd,
        libc::SO_SNDBUF,
        "setsockopt(SO_SNDBUF)",
        AF_UNIX_MTU_BUF_BYTES,
    )?;
    set_sockbuf_best_effort(
        fd,
        libc::SO_RCVBUF,
        "setsockopt(SO_RCVBUF)",
        AF_UNIX_MTU_BUF_BYTES,
    )?;
    Ok(())
}

/// Sets `SO_NOSIGPIPE = 1` on macOS sockets to prevent `SIGPIPE` on broken peer writes.
pub fn set_nosigpipe(fd: std::os::fd::RawFd) -> Result<(), CtlError> {
    #[cfg(target_os = "macos")]
    {
        let on: libc::c_int = 1;
        // SAFETY: `on` is a valid `c_int` matching `SO_NOSIGPIPE`.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&on as *const libc::c_int).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(CtlError::io(
                "setsockopt(SO_NOSIGPIPE)",
                std::io::Error::last_os_error(),
            ));
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = fd;
    }
    Ok(())
}

fn try_acquire_lock_file(lock_path: &Path) -> Result<Option<File>, CtlError> {
    let c_path = CString::new(lock_path.as_os_str().as_bytes()).map_err(|_| {
        CtlError::InvalidPath {
            path: lock_path.display().to_string(),
            reason: "lock path contains NUL byte".into(),
        }
    })?;

    // SAFETY: `c_path` is NUL-terminated; `O_NOFOLLOW` refuses symlinks; mode is `0o600`.
    let raw_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(CtlError::SymlinkRefused(lock_path.to_path_buf()));
        }
        return Err(CtlError::io(
            format!("open lock {}", lock_path.display()),
            err,
        ));
    }
    // SAFETY: `raw_fd` is a newly opened valid file descriptor.
    let file = unsafe { File::from_raw_fd(raw_fd) };

    let meta = file
        .metadata()
        .map_err(|err| CtlError::io(format!("fstat lock {}", lock_path.display()), err))?;
    if !meta.is_file() {
        return Err(CtlError::InvalidPath {
            path: lock_path.display().to_string(),
            reason: "socket lock path is not a regular file".into(),
        });
    }
    let expected_uid = current_euid();
    let uid = meta.uid();
    let mode = meta.mode() & 0o7777;
    if uid != expected_uid {
        return Err(CtlError::InsecurePermissions {
            path: lock_path.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: "socket lock file is not owned by the current effective user".into(),
        });
    }
    if mode & 0o022 != 0 {
        return Err(CtlError::InsecurePermissions {
            path: lock_path.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: format!(
                "refusing group/world-writable socket lock file (mode {mode:04o}, possible tampering); inspect contents and run `chmod 0600 '{}'` or remove it manually",
                lock_path.display()
            ),
        });
    }
    if (mode & 0o777) != 0o600 {
        // Safe auto-tighten for user-owned read-excessive lockfile via verified O_NOFOLLOW fd.
        // SAFETY: `file` is open and refers to the verified user-owned regular lock file.
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(CtlError::io(
                format!("fchmod 0600 lock {}", lock_path.display()),
                std::io::Error::last_os_error(),
            ));
        }
    }

    // SAFETY: `LOCK_EX | LOCK_NB` acquires an exclusive non-blocking advisory lock.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(None);
        }
        return Err(CtlError::io(
            format!("flock lock {}", lock_path.display()),
            err,
        ));
    }
    Ok(Some(file))
}

fn acquire_lock_file(lock_path: &Path) -> Result<File, CtlError> {
    try_acquire_lock_file(lock_path)?.ok_or_else(|| CtlError::InvalidPath {
        path: lock_path.display().to_string(),
        reason: "another listener holds the exclusive socket lock".into(),
    })
}

/// Exclusive per-service singleton lock (`flock(LOCK_EX | LOCK_NB)` on `<run_dir>/.<service_id>.lock`,
/// `0600`, `O_NOFOLLOW`, `O_CLOEXEC`) preventing concurrent product daemon instances from corrupting
/// local databases or spinning on `ErrorCode::Conflict`.
///
/// Releasing the lock happens automatically when the guard is dropped (the lock file is left on disk
/// to avoid POSIX unlink-recreate lock races).
#[derive(Debug)]
pub struct ServiceInstanceLock {
    _file: File,
    path: PathBuf,
}

impl ServiceInstanceLock {
    /// Attempts to acquire `<run_dir>/.<service_id>.lock` without blocking.
    ///
    /// Returns:
    /// - `Ok(Some(lock))` when this process exclusively owns the service singleton lock.
    /// - `Ok(None)` when another live instance already holds the lock (caller should exit `0`).
    /// - `Err(_)` on invalid `service_id`, symlink, insecure ownership/permissions, or I/O failure.
    pub fn try_acquire(run_dir: &Path, service_id: &str) -> Result<Option<Self>, CtlError> {
        if !is_valid_service_id(service_id) || service_id == "owod" {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{service_id}' for instance lock"
            )));
        }
        ensure_socket_dir(run_dir)?;
        let lock_path = run_dir.join(format!(".{service_id}.lock"));
        let Some(file) = try_acquire_lock_file(&lock_path)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            _file: file,
            path: lock_path,
        }))
    }

    /// Convenience wrapper deriving `<run_dir>` from the parent directory of `socket_path`
    /// (`<run_dir>/owod.sock` -> `<run_dir>/.<service_id>.lock`).
    pub fn try_acquire_for_socket(
        socket_path: &Path,
        service_id: &str,
    ) -> Result<Option<Self>, CtlError> {
        validate_socket_path(socket_path)?;
        let run_dir = socket_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| CtlError::InvalidPath {
                path: socket_path.display().to_string(),
                reason: "socket path has no parent directory".into(),
            })?;
        Self::try_acquire(run_dir, service_id)
    }

    /// Returns the filesystem path of the held lock file.
    #[must_use]
    pub fn lock_path(&self) -> &Path {
        &self.path
    }
}

/// Sets `FD_CLOEXEC` on `fd` while preserving any existing descriptor flags.
fn set_cloexec(fd: std::os::fd::RawFd) -> Result<(), CtlError> {
    // SAFETY: `F_GETFD` queries descriptor flags on a valid open FD.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(CtlError::io(
            "fcntl(F_GETFD)",
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: `F_SETFD` preserves existing flags and sets `FD_CLOEXEC`.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(CtlError::io(
            "fcntl(F_SETFD, FD_CLOEXEC)",
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

/// Cuts a `getsockname` path at its first NUL: macOS `launchd` sockets report the whole
/// zero-padded `sun_path`, which `lstat` rejects.
fn launchd_bound_path(bound_path: &Path) -> &Path {
    let bytes = bound_path.as_os_str().as_bytes();
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    Path::new(std::ffi::OsStr::from_bytes(&bytes[..end]))
}

/// Verifies that `listener` is a listening `AF_UNIX`/`SOCK_STREAM` socket bound to the same
/// `(dev, ino)` socket file as `path`, and not an already-connected stream.
fn validate_listening_unix_fd(listener: &UnixListener, path: &Path) -> Result<(), CtlError> {
    let fd = listener.as_raw_fd();

    let mut sock_type: libc::c_int = 0;
    let mut opt_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `sock_type` and `opt_len` match `SO_TYPE` (`c_int`).
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut sock_type as *mut libc::c_int).cast::<libc::c_void>(),
            &mut opt_len,
        )
    } != 0
    {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOTSOCK) {
            return Err(CtlError::InvalidPath {
                path: path.display().to_string(),
                reason: "handed-off launchd descriptor is not a socket".into(),
            });
        }
        return Err(CtlError::io(
            format!("getsockopt(SO_TYPE) launchd fd {}", path.display()),
            err,
        ));
    }
    if sock_type != libc::SOCK_STREAM {
        return Err(CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: "handed-off launchd descriptor is not a SOCK_STREAM socket".into(),
        });
    }

    let local_addr = listener.local_addr().map_err(|err| {
        if err.kind() == std::io::ErrorKind::InvalidInput {
            CtlError::InvalidPath {
                path: path.display().to_string(),
                reason: "handed-off launchd descriptor is not an AF_UNIX socket".into(),
            }
        } else {
            CtlError::io(format!("getsockname launchd fd {}", path.display()), err)
        }
    })?;
    let Some(bound_path) = local_addr.as_pathname() else {
        return Err(CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: "handed-off launchd descriptor is not bound to a Unix socket path".into(),
        });
    };

    let bound_path = launchd_bound_path(bound_path);
    let bound_meta = fs::symlink_metadata(bound_path).map_err(|err| {
        CtlError::io(
            format!("lstat launchd bound socket {}", bound_path.display()),
            err,
        )
    })?;
    let expected_meta = fs::symlink_metadata(path)
        .map_err(|err| CtlError::io(format!("lstat {}", path.display()), err))?;
    if bound_meta.dev() != expected_meta.dev() || bound_meta.ino() != expected_meta.ino() {
        return Err(CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: "handed-off launchd descriptor is bound to a different socket path".into(),
        });
    }

    // Reject already-connected streams.
    // SAFETY: `libc::sockaddr_storage` is a plain C POD struct where all-zeros is valid.
    let mut peer_addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut peer_len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: `peer_addr` and `peer_len` point to writable storage for `getpeername`.
    let peer_rc = unsafe {
        libc::getpeername(
            fd,
            (&mut peer_addr as *mut libc::sockaddr_storage).cast::<libc::sockaddr>(),
            &mut peer_len,
        )
    };
    if peer_rc == 0 {
        return Err(CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: "handed-off launchd descriptor is a connected stream, not a listener".into(),
        });
    }

    // Verify the socket is not a hung-up/unconnected stream (macOS XNU returns ENOPROTOOPT from
    // `getsockopt(SO_ACCEPTCONN)` on AF_UNIX, while a listening socket never reports POLLHUP/POLLERR).
    #[cfg(target_os = "macos")]
    {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to 1 valid `pollfd` struct with non-blocking timeout `0`.
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc < 0 {
            return Err(CtlError::io(
                format!("poll launchd fd {}", path.display()),
                std::io::Error::last_os_error(),
            ));
        }
        if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            return Err(CtlError::InvalidPath {
                path: path.display().to_string(),
                reason: "handed-off launchd descriptor is not in listening state".into(),
            });
        }
    }
    #[cfg(target_os = "linux")]
    {
        let mut accepting: libc::c_int = 0;
        let mut acc_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `accepting` and `acc_len` match `SO_ACCEPTCONN` (`c_int`).
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ACCEPTCONN,
                (&mut accepting as *mut libc::c_int).cast::<libc::c_void>(),
                &mut acc_len,
            )
        } != 0
        {
            return Err(CtlError::io(
                format!("getsockopt(SO_ACCEPTCONN) launchd fd {}", path.display()),
                std::io::Error::last_os_error(),
            ));
        }
        if accepting == 0 {
            return Err(CtlError::InvalidPath {
                path: path.display().to_string(),
                reason: "handed-off launchd descriptor is not in listening state".into(),
            });
        }
    }

    Ok(())
}

/// Hardened `0700`/`0600` `AF_UNIX` server listener holding an exclusive `flock` lockfile
/// (or adopting a `launchd`-managed bound listening FD without unlinking on drop).
pub struct CtlUnixListener {
    listener: UnixListener,
    path: PathBuf,
    _lock_file: Option<File>,
    policy: PeerAuthPolicy,
    /// `true` for locally bound listeners (unlinks `path` on `Drop`); `false` for `launchd`-managed FDs.
    owns_socket_file: bool,
}

impl CtlUnixListener {
    /// Binds a `0600` `AF_UNIX` socket inside a verified `0700` directory with default peer auth.
    pub fn bind(path: &Path) -> Result<Self, CtlError> {
        Self::bind_with_policy(path, PeerAuthPolicy::default())
    }

    /// Binds a `0600` `AF_UNIX` socket with an explicit [`PeerAuthPolicy`].
    pub fn bind_with_policy(path: &Path, policy: PeerAuthPolicy) -> Result<Self, CtlError> {
        validate_socket_path(path)?;
        let parent = path.parent().ok_or_else(|| CtlError::InvalidPath {
            path: path.display().to_string(),
            reason: "socket path has no parent directory".into(),
        })?;
        ensure_socket_dir(parent)?;

        let lock_path = parent.join(DEFAULT_LOCK_NAME);
        let lock_file = acquire_lock_file(&lock_path)?;

        // Check if an entry already exists at `path`.
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(CtlError::SymlinkRefused(path.to_path_buf()));
                }
                if !meta.file_type().is_socket() {
                    return Err(CtlError::InvalidPath {
                        path: path.display().to_string(),
                        reason: "refusing to overwrite non-socket file".into(),
                    });
                }
                let expected_uid = current_euid();
                let uid = meta.uid();
                let mode = meta.mode() & 0o7777;
                if uid != expected_uid {
                    return Err(CtlError::InsecurePermissions {
                        path: path.to_path_buf(),
                        mode,
                        uid,
                        expected_uid,
                        reason: "existing socket is not owned by the current effective user".into(),
                    });
                }
                if mode & 0o022 != 0 {
                    return Err(CtlError::InsecurePermissions {
                        path: path.to_path_buf(),
                        mode,
                        uid,
                        expected_uid,
                        reason: format!(
                            "refusing group/world-writable existing socket (mode {mode:04o}, possible tampering); inspect and remove '{}' or run `chmod 0600 '{}'` manually",
                            path.display(),
                            path.display()
                        ),
                    });
                }
                // Only unlink if the socket is genuinely stale (ECONNREFUSED; never unlink on
                // transient EAGAIN/EMFILE/EACCES that can occur against a live launchd socket).
                match UnixStream::connect(path) {
                    Ok(_) => {
                        return Err(CtlError::InvalidPath {
                            path: path.display().to_string(),
                            reason: "socket is already in use by an active listener".into(),
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                        fs::remove_file(path).map_err(|unlink_err| {
                            CtlError::io(
                                format!("unlink stale socket {}", path.display()),
                                unlink_err,
                            )
                        })?;
                    }
                    Err(err) => {
                        return Err(CtlError::io(
                            format!("probe existing socket {}", path.display()),
                            err,
                        ));
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(CtlError::io(format!("lstat {}", path.display()), err));
            }
        }

        let listener = {
            let _guard = UMASK_LOCK.lock().map_err(|_| CtlError::LockPoisoned)?;
            // SAFETY: `umask()` is serialized by `UMASK_LOCK` and restored immediately.
            let prev = unsafe { libc::umask(0o077) };
            let bound = UnixListener::bind(path);
            // SAFETY: restores the prior process umask under `UMASK_LOCK`.
            unsafe { libc::umask(prev) };
            bound.map_err(|err| CtlError::io(format!("bind {}", path.display()), err))?
        };

        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|err| CtlError::io(format!("chmod 0600 {}", path.display()), err))?;
        verify_socket_file(path)?;

        Ok(Self {
            listener,
            path: path.to_path_buf(),
            _lock_file: Some(lock_file),
            policy,
            owns_socket_file: true,
        })
    }

    /// Adopts a `launchd`-handed-off listening `AF_UNIX` descriptor with default peer auth.
    ///
    /// Fails closed unless `path` passes [`verify_socket_file`] and `fd` is a listening
    /// `AF_UNIX`/`SOCK_STREAM` socket; sets `FD_CLOEXEC` and skips `unlink` in [`Drop`] so
    /// `launchd` retains ownership of the socket path across restarts and graceful quits.
    pub fn from_launchd_fd(fd: OwnedFd, path: &Path) -> Result<Self, CtlError> {
        Self::from_launchd_fd_with_policy(fd, path, PeerAuthPolicy::default())
    }

    /// Adopts a `launchd`-handed-off listening `AF_UNIX` descriptor with an explicit
    /// [`PeerAuthPolicy`], skipping `unlink` in [`Drop`].
    pub fn from_launchd_fd_with_policy(
        fd: OwnedFd,
        path: &Path,
        policy: PeerAuthPolicy,
    ) -> Result<Self, CtlError> {
        // Set FD_CLOEXEC immediately to narrow any concurrent fork+exec inheritance window.
        set_cloexec(fd.as_raw_fd())?;
        verify_socket_file(path)?;
        let listener = UnixListener::from(fd);
        validate_listening_unix_fd(&listener, path)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
            _lock_file: None,
            policy,
            owns_socket_file: false,
        })
    }

    /// Returns `true` when this listener wraps a `launchd`-handed-off FD (so `Drop` preserves
    /// the socket file on disk).
    #[must_use]
    pub const fn is_launchd_managed(&self) -> bool {
        !self.owns_socket_file
    }

    /// Returns the bound socket path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the underlying raw file descriptor for `kqueue`/`poll(2)` integration.
    #[must_use]
    pub fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.listener.as_raw_fd()
    }

    /// Toggles non-blocking mode on the listener socket.
    pub fn set_nonblocking(&self, nonblocking: bool) -> Result<(), CtlError> {
        self.listener
            .set_nonblocking(nonblocking)
            .map_err(|err| CtlError::io(format!("set_nonblocking {}", self.path.display()), err))
    }

    /// Accepts one connection, sets `SO_NOSIGPIPE`, runs strict fail-closed server peer
    /// authentication (`peer_euid == geteuid()`; never permits `launchd` UID 0), and applies
    /// best-effort full-MTU `SO_SNDBUF`/`SO_RCVBUF` tuning.
    pub fn accept_verified(&self) -> Result<(UnixStream, VerifiedPeer), CtlError> {
        let (stream, _addr) = self
            .listener
            .accept()
            .map_err(|err| CtlError::io(format!("accept {}", self.path.display()), err))?;
        // On Darwin/BSD, accepted streams inherit O_NONBLOCK from a non-blocking
        // listener; reset to blocking so framing writes > 8 KiB never hit WouldBlock.
        stream.set_nonblocking(false).map_err(|err| {
            CtlError::io(format!("set_nonblocking accepted {}", self.path.display()), err)
        })?;
        set_nosigpipe(stream.as_raw_fd())?;
        let peer = verify_peer_with_policy(stream.as_raw_fd(), &self.policy)?;
        tune_af_unix_buffers(stream.as_raw_fd())?;
        Ok((stream, peer))
    }
}

impl Drop for CtlUnixListener {
    fn drop(&mut self) {
        if !self.owns_socket_file {
            return;
        }
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && meta.file_type().is_socket()
            && !meta.file_type().is_symlink()
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Connects to a verified `0600` `AF_UNIX` socket (inside a verified `0700` user-owned parent dir),
/// sets `SO_NOSIGPIPE` and timeouts, and runs mutual fail-closed peer authentication before reading
/// byte 0 — permitting macOS `launchd` socket activation (`peer_euid == 0 && LOCAL_PEERPID == 1`)
/// on the client side only.
pub fn connect_verified(
    path: &Path,
    timeout: Duration,
) -> Result<(UnixStream, VerifiedPeer), CtlError> {
    connect_verified_with_policy(path, timeout, &PeerAuthPolicy::default())
}

/// Connects to a verified `0600` `AF_UNIX` socket with an explicit [`PeerAuthPolicy`],
/// permitting macOS `launchd` socket activation (cold `pid == 1` and warm user-UID handoff) on
/// the client side only. Callers enforcing `verify_code_signing` that receive a cold `launchd`
/// peer (`peer.pid == 1`) should re-verify `LOCAL_PEERTOKEN` once the spawned daemon accepts.
pub fn connect_verified_with_policy(
    path: &Path,
    timeout: Duration,
    policy: &PeerAuthPolicy,
) -> Result<(UnixStream, VerifiedPeer), CtlError> {
    verify_socket_file(path)?;
    let stream = UnixStream::connect(path)
        .map_err(|err| CtlError::io(format!("connect {}", path.display()), err))?;
    set_nosigpipe(stream.as_raw_fd())?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| CtlError::io("set_read_timeout", err))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|err| CtlError::io("set_write_timeout", err))?;
    let peer = verify_client_peer_with_policy(stream.as_raw_fd(), policy)?;
    tune_af_unix_buffers(stream.as_raw_fd())?;
    Ok((stream, peer))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn launchd_bound_path_trims_trailing_nul_padding() {
        let padded = Path::new(std::ffi::OsStr::from_bytes(b"/a/owod.sock\0\0\0"));
        assert_eq!(launchd_bound_path(padded), Path::new("/a/owod.sock"));
        assert_eq!(
            launchd_bound_path(Path::new("/a/owod.sock")),
            Path::new("/a/owod.sock")
        );
    }

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    pub(crate) struct ScratchDir {
        path: PathBuf,
    }

    impl ScratchDir {
        pub(crate) fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
            let base = std::env::var_os("OWO_TEST_TMPDIR")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
                .or_else(darwin_user_temp_dir)
                .or_else(|| {
                    std::env::var_os("TMPDIR")
                        .map(PathBuf::from)
                        .filter(|p| !p.as_os_str().is_empty())
                })
                .ok_or("no private temp dir available for unit tests")?;
            let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("owo-ctl-tx-{tag}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
            Ok(Self { path: dir })
        }

        pub(crate) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn default_socket_path_uses_owo_home_and_home_dot_owo_with_darwin_fallback() -> TestResult {
        // Explicit OWO_HOME resolves to $OWO_HOME/global/run/owod.sock.
        let via_owo_home = resolve_socket_path_with_home(
            None,
            None,
            Some(Path::new("/var/owo")),
            Some(Path::new("/home/alice")),
            Some(Path::new("/var/folders/ab/cd/T")),
        )?;
        assert_eq!(via_owo_home, Path::new("/var/owo/global/run/owod.sock"));

        // Default (no OWO_HOME) resolves to $HOME/.owo/global/run/owod.sock.
        let via_home = resolve_socket_path_with(
            None,
            None,
            Some(Path::new("/home/alice")),
            Some(Path::new("/var/folders/ab/cd/T")),
        )?;
        assert_eq!(
            via_home,
            Path::new("/home/alice/.owo/global/run/owod.sock")
        );

        // Empty OWO_HOME falls through to $HOME/.owo/global/run/owod.sock.
        let empty_owo_home = resolve_socket_path_with_home(
            None,
            None,
            Some(Path::new("")),
            Some(Path::new("/home/alice")),
            Some(Path::new("/var/folders/ab/cd/T")),
        )?;
        assert_eq!(
            empty_owo_home,
            Path::new("/home/alice/.owo/global/run/owod.sock")
        );

        // Explicit OWO_RUNTIME_DIR still takes precedence over OWO_HOME.
        let via_runtime = resolve_socket_path_with_home(
            None,
            Some(Path::new("/var/run/owo")),
            Some(Path::new("/var/owo")),
            Some(Path::new("/home/alice")),
            Some(Path::new("/var/folders/ab/cd/T")),
        )?;
        assert_eq!(via_runtime, Path::new("/var/run/owo/owod.sock"));

        // Exact 103-byte $OWO_HOME/global/run/owod.sock fits; 104-byte falls back to Darwin temp dir.
        let suffix_len = "/global/run/owod.sock".len();
        let exact_home = format!("/{}", "x".repeat(MAX_SUN_PATH_BYTES - suffix_len - 1));
        let resolved_exact = resolve_socket_path_with_home(
            None,
            None,
            Some(Path::new(&exact_home)),
            None,
            Some(Path::new("/var/folders/ab/cd/T")),
        )?;
        assert_eq!(resolved_exact.as_os_str().as_bytes().len(), MAX_SUN_PATH_BYTES);
        assert_eq!(
            resolved_exact,
            Path::new(&exact_home)
                .join("global")
                .join("run")
                .join(DEFAULT_SOCKET_NAME)
        );

        let over_home = format!("/{}", "x".repeat(MAX_SUN_PATH_BYTES - suffix_len));
        let fallback = resolve_socket_path_with_home(
            None,
            None,
            Some(Path::new(&over_home)),
            None,
            Some(Path::new("/var/folders/ab/cd/T")),
        )?;
        assert_eq!(fallback, Path::new("/var/folders/ab/cd/T/owo/owod.sock"));

        // Empty HOME falls back to Darwin temp dir instead of emitting a relative path.
        let empty_home = resolve_socket_path_with(
            None,
            None,
            Some(Path::new("")),
            Some(Path::new("/var/folders/ab/cd/T")),
        )?;
        assert_eq!(empty_home, Path::new("/var/folders/ab/cd/T/owo/owod.sock"));
        Ok(())
    }

    #[test]
    fn from_launchd_fd_accepts_verified_and_skips_unlink_on_drop() -> TestResult {
        let dir = ScratchDir::new("launchd")?;
        let sock_path = dir.path().join("owod.sock");

        let raw_listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
        let owned_fd: OwnedFd = raw_listener.into();

        // Clear FD_CLOEXEC beforehand so the assertion proves `from_launchd_fd` sets it.
        // SAFETY: `F_SETFD` clears descriptor flags on a valid open FD.
        let clear_rc = unsafe { libc::fcntl(owned_fd.as_raw_fd(), libc::F_SETFD, 0) };
        assert_eq!(clear_rc, 0);

        let listener = CtlUnixListener::from_launchd_fd(owned_fd, &sock_path)?;
        assert!(listener.is_launchd_managed());
        assert_eq!(listener.path(), sock_path.as_path());

        // Verify FD_CLOEXEC was applied on the adopted FD.
        // SAFETY: `F_GETFD` queries descriptor flags on a valid open FD.
        let fd_flags = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_GETFD) };
        assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0);

        let accept_handle = thread::spawn(move || listener.accept_verified());

        let (mut client_stream, client_peer) =
            connect_verified(&sock_path, Duration::from_secs(2))?;
        let (mut server_stream, accepted_peer) = accept_handle
            .join()
            .map_err(|_| "accept thread panicked")??;
        assert_eq!(client_peer.euid, current_euid());
        assert_eq!(accepted_peer.euid, current_euid());

        // Both ends must survive listener shutdown and client setup.
        use std::io::{Read, Write};
        let mut byte = [0];
        client_stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        server_stream.write_all(b"L")?;
        client_stream.read_exact(&mut byte)?;
        assert_eq!(byte, *b"L");

        // `listener` has now been dropped inside `accept_handle`; launchd socket MUST remain on disk.
        assert!(
            fs::symlink_metadata(&sock_path).is_ok(),
            "from_launchd_fd Drop MUST NOT unlink launchd-owned socket"
        );

        // Contrast: `bind()` owns the socket file and MUST unlink on Drop.
        let owned_sock = dir.path().join("owned.sock");
        {
            let owned_listener = CtlUnixListener::bind(&owned_sock)?;
            assert!(!owned_listener.is_launchd_managed());
            assert!(fs::symlink_metadata(&owned_sock).is_ok());
        }
        assert!(
            fs::symlink_metadata(&owned_sock).is_err(),
            "bind() Drop MUST unlink listener-owned socket"
        );
        Ok(())
    }

    #[test]
    fn from_launchd_fd_fails_closed_on_invalid_fd_or_insecure_socket() -> TestResult {
        let dir = ScratchDir::new("launchd-bad")?;
        let sock_path = dir.path().join("owod.sock");

        // Regular file FD is rejected.
        let reg_path = dir.path().join("not-a-socket");
        let reg_file = File::create(&reg_path)?;
        let reg_fd: OwnedFd = reg_file.into();
        let setup_listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
        assert!(matches!(
            CtlUnixListener::from_launchd_fd(reg_fd, &sock_path),
            Err(CtlError::InvalidPath { ref reason, .. }) if reason.contains("not a socket")
        ));
        drop(setup_listener);
        fs::remove_file(&sock_path)?;

        // Unbound AF_UNIX socketpair FD is rejected.
        let (stream_a, _stream_b) = UnixStream::pair()?;
        let stream_fd: OwnedFd = stream_a.into();
        let valid_listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
        assert!(matches!(
            CtlUnixListener::from_launchd_fd(stream_fd, &sock_path),
            Err(CtlError::InvalidPath { ref reason, .. }) if reason.contains("not bound")
        ));

        // Connected server-side AF_UNIX stream sharing `sock_path` is rejected via `getpeername`.
        let client_conn = UnixStream::connect(&sock_path)?;
        let (accepted_stream, _) = valid_listener.accept()?;
        let accepted_fd: OwnedFd = accepted_stream.into();
        assert!(matches!(
            CtlUnixListener::from_launchd_fd(accepted_fd, &sock_path),
            Err(CtlError::InvalidPath { ref reason, .. }) if reason.contains("connected stream")
        ));

        // Disconnected accepted AF_UNIX stream (peer closed -> ENOTCONN) is rejected as non-listening.
        let peer_closing = UnixStream::connect(&sock_path)?;
        let (closed_peer_stream, _) = valid_listener.accept()?;
        drop(peer_closing);
        drop(client_conn);
        let closed_peer_fd: OwnedFd = closed_peer_stream.into();
        assert!(matches!(
            CtlUnixListener::from_launchd_fd(closed_peer_fd, &sock_path),
            Err(CtlError::InvalidPath { ref reason, .. }) if reason.contains("listening")
        ));
        drop(valid_listener);

        // Bound listener FD for a different socket path is rejected.
        let other_sock = dir.path().join("other.sock");
        let other_listener = UnixListener::bind(&other_sock)?;
        fs::set_permissions(&other_sock, fs::Permissions::from_mode(0o600))?;
        let other_fd: OwnedFd = other_listener.into();
        assert!(matches!(
            CtlUnixListener::from_launchd_fd(other_fd, &sock_path),
            Err(CtlError::InvalidPath { .. })
        ));

        // Symlink socket path is rejected.
        let link_path = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&sock_path, &link_path)?;
        let fresh_sock = dir.path().join("fresh.sock");
        let fresh_listener = UnixListener::bind(&fresh_sock)?;
        fs::set_permissions(&fresh_sock, fs::Permissions::from_mode(0o600))?;
        let fresh_fd: OwnedFd = fresh_listener.into();
        assert!(matches!(
            CtlUnixListener::from_launchd_fd(fresh_fd, &link_path),
            Err(CtlError::SymlinkRefused(_))
        ));

        // World/group-readable 0644 socket path is rejected.
        let bad_mode_sock = dir.path().join("bad-mode.sock");
        let bad_listener = UnixListener::bind(&bad_mode_sock)?;
        fs::set_permissions(&bad_mode_sock, fs::Permissions::from_mode(0o644))?;
        let bad_fd: OwnedFd = bad_listener.into();
        assert!(matches!(
            CtlUnixListener::from_launchd_fd(bad_fd, &bad_mode_sock),
            Err(CtlError::InsecurePermissions { .. })
        ));
        Ok(())
    }

    #[test]
    fn accept_verified_resets_inherited_nonblocking_flag() -> TestResult {
        let dir = ScratchDir::new("accept-blocking")?;
        let sock_path = dir.path().join("owod.sock");
        let listener = CtlUnixListener::bind(&sock_path)?;
        listener.set_nonblocking(true)?;

        let client = UnixStream::connect(&sock_path)?;
        let (server, _peer) = loop {
            match listener.accept_verified() {
                Ok(pair) => break pair,
                Err(CtlError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(err) => return Err(Box::new(err)),
            }
        };

        // SAFETY: `fcntl(F_GETFL)` reads descriptor status flags on a valid open FD.
        let flags = unsafe { libc::fcntl(server.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0, "fcntl(F_GETFL) failed");
        assert_eq!(
            flags & libc::O_NONBLOCK,
            0,
            "accepted stream must clear inherited O_NONBLOCK"
        );
        drop(client);
        Ok(())
    }

    fn getsockopt_c_int(
        fd: std::os::fd::RawFd,
        opt_name: libc::c_int,
    ) -> Result<libc::c_int, Box<dyn std::error::Error>> {
        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `val` and `len` match `SO_SNDBUF` / `SO_RCVBUF` (`c_int`).
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                opt_name,
                (&mut val as *mut libc::c_int).cast::<libc::c_void>(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(Box::new(std::io::Error::last_os_error()));
        }
        Ok(val)
    }

    fn build_padded_json_frame(target_payload_bytes: usize) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let probe = crate::model::Envelope::Req {
            id: 1,
            method: "mtu.probe".into(),
            params: serde_json::Map::from_iter([("p".into(), serde_json::Value::String(String::new()))]),
        };
        let overhead = serde_json::to_vec(&probe)?.len();
        assert!(
            target_payload_bytes >= overhead,
            "target payload {target_payload_bytes} smaller than envelope overhead {overhead}"
        );
        let pad_len = target_payload_bytes - overhead;
        let env = crate::model::Envelope::Req {
            id: 1,
            method: "mtu.probe".into(),
            params: serde_json::Map::from_iter([(
                "p".into(),
                serde_json::Value::String("a".repeat(pad_len)),
            )]),
        };
        let wire = crate::codec::encode_frame(&env, crate::MAX_FRAME_BYTES)?;
        assert_eq!(wire.len(), target_payload_bytes + crate::FRAME_HEADER_LEN);
        Ok(wire)
    }

    #[test]
    fn accept_and_connect_tune_af_unix_buffers_and_roundtrip_full_mtu_without_deadlock() -> TestResult {
        use std::io::Write;

        // Wire compatibility invariants MUST remain unchanged (#527).
        assert_eq!(crate::MAX_FRAME_BYTES, 262_144);
        assert_eq!(crate::MIN_NEGOTIATED_FRAME_BYTES, 4_096);

        let expected_min = (crate::MAX_FRAME_BYTES + crate::FRAME_HEADER_LEN) as libc::c_int;
        let dir = ScratchDir::new("mtu-rt")?;
        let sock_path = dir.path().join("owod.sock");
        let listener = CtlUnixListener::bind(&sock_path)?;

        let accept_handle = thread::spawn(move || listener.accept_verified());
        let (mut client_stream, _client_peer) =
            connect_verified(&sock_path, Duration::from_millis(500))?;
        let (mut server_stream, _server_peer) = accept_handle
            .join()
            .map_err(|_| "accept thread panicked")??;
        server_stream.set_read_timeout(Some(Duration::from_millis(500)))?;
        server_stream.set_write_timeout(Some(Duration::from_millis(500)))?;

        for (label, fd) in [
            ("client", client_stream.as_raw_fd()),
            ("server", server_stream.as_raw_fd()),
        ] {
            let snd = getsockopt_c_int(fd, libc::SO_SNDBUF)?;
            let rcv = getsockopt_c_int(fd, libc::SO_RCVBUF)?;
            assert!(
                snd >= expected_min,
                "{label} SO_SNDBUF={snd} must be >= {expected_min}"
            );
            assert!(
                rcv >= expected_min,
                "{label} SO_RCVBUF={rcv} must be >= {expected_min}"
            );
        }

        // Simultaneous > 8 KiB (16 KiB) and full 256 KiB (MAX_FRAME_BYTES) writes before
        // either peer reads: deadlocks on untuned 8 KiB Darwin buffers, succeeds with full-MTU tuning.
        for payload_len in [16 * 1024, crate::MAX_FRAME_BYTES] {
            let wire = build_padded_json_frame(payload_len)?;
            client_stream.write_all(&wire)?;
            server_stream.write_all(&wire)?;

            let from_client = crate::codec::read_frame(&mut server_stream, crate::MAX_FRAME_BYTES)?;
            let from_server = crate::codec::read_frame(&mut client_stream, crate::MAX_FRAME_BYTES)?;
            let reencoded_c = crate::codec::encode_frame(&from_client, crate::MAX_FRAME_BYTES)?;
            let reencoded_s = crate::codec::encode_frame(&from_server, crate::MAX_FRAME_BYTES)?;
            assert_eq!(reencoded_c.len(), payload_len + crate::FRAME_HEADER_LEN);
            assert_eq!(reencoded_s.len(), payload_len + crate::FRAME_HEADER_LEN);
            assert_eq!(reencoded_c, wire);
            assert_eq!(reencoded_s, wire);
        }
        Ok(())
    }

    #[test]
    fn tune_af_unix_buffers_best_effort_fallback_cap_and_fail_closed_nosigpipe() -> TestResult {
        assert_eq!(AF_UNIX_MTU_BUF_BYTES, 262_148);
        assert!(is_best_effort_sockbuf_errno(Some(libc::ENOBUFS)));
        assert!(is_best_effort_sockbuf_errno(Some(libc::EINVAL)));
        assert!(is_best_effort_sockbuf_errno(Some(libc::ENOTCONN)));
        assert!(!is_best_effort_sockbuf_errno(Some(libc::EBADF)));
        assert!(!is_best_effort_sockbuf_errno(Some(libc::ENOTSOCK)));
        assert!(!is_best_effort_sockbuf_errno(Some(libc::EPERM)));
        assert!(!is_best_effort_sockbuf_errno(None));

        // Real syscall EINVAL fallback (0-byte SO_SNDBUF is rejected with EINVAL on Darwin/POSIX)
        // must degrade cleanly without disturbing the socket.
        let (sock_a, _sock_b) = UnixStream::pair()?;
        set_sockbuf_best_effort(sock_a.as_raw_fd(), libc::SO_SNDBUF, "setsockopt(SO_SNDBUF)", 0)?;

        // Over-limit request is compile-time capped to AF_UNIX_MTU_BUF_BYTES (never peer-inflated).
        set_sockbuf_best_effort(
            sock_a.as_raw_fd(),
            libc::SO_SNDBUF,
            "setsockopt(SO_SNDBUF)",
            usize::MAX,
        )?;
        let snd = getsockopt_c_int(sock_a.as_raw_fd(), libc::SO_SNDBUF)?;
        assert!(snd >= AF_UNIX_MTU_BUF_BYTES as libc::c_int);
        #[cfg(target_os = "macos")]
        assert!(
            snd <= (AF_UNIX_MTU_BUF_BYTES * 2) as libc::c_int,
            "capped SO_SNDBUF={snd} should not exceed bounded MTU range"
        );

        // Non-best-effort errors (EBADF) still fail closed.
        let bad_tune = tune_af_unix_buffers(-1);
        assert!(matches!(
            bad_tune,
            Err(CtlError::Io { ref source, .. }) if source.raw_os_error() == Some(libc::EBADF)
        ));

        // SO_NOSIGPIPE remains strictly fail-closed on Darwin.
        #[cfg(target_os = "macos")]
        {
            let bad_nosigpipe = set_nosigpipe(-1);
            assert!(matches!(
                bad_nosigpipe,
                Err(CtlError::Io { ref source, .. }) if source.raw_os_error() == Some(libc::EBADF)
            ));
        }
        Ok(())
    }
}
