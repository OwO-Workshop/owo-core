//! macOS Apple Silicon thread Quality-of-Service (QoS) helpers.
//!
//! Invokes `pthread_set_qos_class_self_np` on macOS so latency-sensitive reactor,
//! PTY host, worker, and background log-writer threads receive appropriate
//! P-core / E-core scheduling hints. No-op on non-macOS targets.

use std::io;

/// Thread scheduling Quality-of-Service class for the current OS thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadQos {
    /// Latency-critical event loops (`owod-reactor`, `owo-ptyd-host`).
    UserInteractive,
    /// User-triggered RPC/blocking worker threads (`owod-worker-0..3`).
    UserInitiated,
    /// Background I/O and batched log persistence (`owod-log-writer`).
    Utility,
}

/// Applies `qos` to the calling OS thread via macOS `pthread_set_qos_class_self_np`.
///
/// On non-macOS targets this is a no-op returning `Ok(())`.
pub fn set_current_thread_qos(qos: ThreadQos) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let class = match qos {
            ThreadQos::UserInteractive => libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
            ThreadQos::UserInitiated => libc::qos_class_t::QOS_CLASS_USER_INITIATED,
            ThreadQos::Utility => libc::qos_class_t::QOS_CLASS_UTILITY,
        };
        // SAFETY: `pthread_set_qos_class_self_np` operates only on the calling thread with
        // a valid `qos_class_t` variant and relative priority `0`.
        let rc = unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = qos;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ThreadQos, set_current_thread_qos};

    #[cfg(target_os = "macos")]
    fn current_thread_qos_raw() -> std::io::Result<u32> {
        let mut class = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
        let mut rel_priority: libc::c_int = 0;
        // SAFETY: `pthread_self()` returns the calling thread handle and both out-pointers
        // point to valid stack locals for the duration of the call.
        let rc = unsafe {
            libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut rel_priority)
        };
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc));
        }
        Ok(class as u32)
    }

    #[test]
    fn set_current_thread_qos_applies_each_class() -> Result<(), Box<dyn std::error::Error>> {
        // Run on dedicated threads so the test runner thread's QoS is untouched.
        for qos in [
            ThreadQos::UserInteractive,
            ThreadQos::UserInitiated,
            ThreadQos::Utility,
        ] {
            let handle = std::thread::Builder::new()
                .name("qos-unit-test".to_owned())
                .spawn(move || -> Result<(), String> {
                    set_current_thread_qos(qos).map_err(|e| e.to_string())?;
                    #[cfg(target_os = "macos")]
                    {
                        let actual = current_thread_qos_raw().map_err(|e| e.to_string())?;
                        let expected = match qos {
                            ThreadQos::UserInteractive => {
                                libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as u32
                            }
                            ThreadQos::UserInitiated => {
                                libc::qos_class_t::QOS_CLASS_USER_INITIATED as u32
                            }
                            ThreadQos::Utility => libc::qos_class_t::QOS_CLASS_UTILITY as u32,
                        };
                        if actual != expected {
                            return Err(format!(
                                "QoS mismatch for {qos:?}: expected {expected:#x}, got {actual:#x}"
                            ));
                        }
                    }
                    Ok(())
                })?;
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(msg)) => return Err(msg.into()),
                Err(_) => return Err("qos test thread panicked".into()),
            }
        }
        Ok(())
    }
}
