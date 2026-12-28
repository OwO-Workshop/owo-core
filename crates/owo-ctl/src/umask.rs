//! Process-wide `umask(0o077)` serialization for socket and SQLite file creation.
//!
//! `libc::umask` is process-global. One mutex in this crate serializes every temporary
//! restrictive umask so concurrent socket binds and database opens cannot restore a
//! permissive mask while another thread is still creating a `0600`/`0700` path.

use std::sync::{Mutex, MutexGuard};

use crate::error::CtlError;

/// Process-wide lock serializing temporary `umask(0o077)` guards.
static UMASK_LOCK: Mutex<()> = Mutex::new(());

/// RAII guard that sets `umask(0o077)` for the current process and restores the prior mask.
pub struct UmaskGuard {
    _lock: MutexGuard<'static, ()>,
    previous: libc::mode_t,
}

impl UmaskGuard {
    /// Acquires the process-wide umask lock and installs `0o077`.
    ///
    /// Returns [`CtlError::LockPoisoned`] when the mutex is poisoned.
    pub fn restrict_077() -> Result<Self, CtlError> {
        let lock = UMASK_LOCK.lock().map_err(|_| CtlError::LockPoisoned)?;
        // SAFETY: `libc::umask` is process-global, serialized by `UMASK_LOCK`, and cannot fail.
        let previous = unsafe { libc::umask(0o077) };
        Ok(Self {
            _lock: lock,
            previous,
        })
    }
}

impl Drop for UmaskGuard {
    fn drop(&mut self) {
        // SAFETY: restores the prior process umask while `UMASK_LOCK` is still held.
        let _ = unsafe { libc::umask(self.previous) };
    }
}

#[cfg(test)]
mod tests {
    use super::UmaskGuard;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Barrier};
    use std::thread;

    #[test]
    fn concurrent_restrict_077_never_leaks_permissive_create_mode() -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "owo-umask-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for i in 0..4 {
            let dir = dir.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || -> Result<(), String> {
                barrier.wait();
                let _guard = UmaskGuard::restrict_077().map_err(|e| e.to_string())?;
                let path = dir.join(format!("f{i}"));
                fs::write(&path, b"x").map_err(|e| e.to_string())?;
                let mode = fs::metadata(&path)
                    .map_err(|e| e.to_string())?
                    .permissions()
                    .mode()
                    & 0o777;
                if mode > 0o600 {
                    return Err(format!(
                        "created file mode {mode:#o} leaked a permissive umask"
                    ));
                }
                Ok(())
            }));
        }
        for handle in handles {
            handle
                .join()
                .map_err(|_| "umask worker panicked".to_owned())??;
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
