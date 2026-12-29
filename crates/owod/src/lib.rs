//! The OwO Line v2 `owod` persistence and 5-primitive microkernel library modules
//! (Zone B1 zero-network).

pub mod approval;
pub mod config_store;
pub mod db_migrations;
pub mod hub;
pub mod kernel_policy;
pub mod log_store;
pub mod reactor;
pub mod registry;
pub mod state_bus;
pub mod stream_broker;
pub mod supervisor;

/// Target minimum soft `RLIMIT_NOFILE` for `owod` (`v2-master.md` §1, Audit #36).
pub const TARGET_RLIMIT_NOFILE: u64 = 4_096;

/// Structured report describing the result of raising soft `RLIMIT_NOFILE` at daemon startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NofileLimitReport {
    pub previous_soft: u64,
    pub effective_soft: u64,
    pub hard_limit: u64,
    pub target: u64,
    pub raised: bool,
    pub capped_by_hard_limit: bool,
}

/// Pure calculation of the desired soft `RLIMIT_NOFILE` without ever lowering the current soft
/// limit or exceeding `hard_limit` (handling `RLIM_INFINITY`).
#[must_use]
pub const fn compute_target_nofile_soft(cur: u64, max: u64, target: u64) -> u64 {
    let capped_target = if max == libc::RLIM_INFINITY || target <= max {
        target
    } else {
        max
    };
    if cur >= capped_target {
        cur
    } else {
        capped_target
    }
}

/// Raises the current process's soft `RLIMIT_NOFILE` to `min(target, hard_limit)` if currently
/// below that value, never lowering an already-higher soft limit.
pub fn raise_rlimit_nofile(target: u64) -> Result<NofileLimitReport, std::io::Error> {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `rl` is a valid writable `libc::rlimit` struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let previous_soft = rl.rlim_cur;
    let hard_limit = rl.rlim_max;
    let desired = compute_target_nofile_soft(previous_soft, hard_limit, target);
    let mut effective_soft = previous_soft;
    let mut raised = false;

    if desired > previous_soft {
        let updated = libc::rlimit {
            rlim_cur: desired,
            rlim_max: hard_limit,
        };
        // SAFETY: `updated` is a valid `libc::rlimit` with `rlim_cur <= rlim_max`.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &updated) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Re-read the kernel's applied limit so the report reflects reality.
        let mut after = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `after` is a valid writable `libc::rlimit` struct.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut after) } == 0 {
            effective_soft = after.rlim_cur;
        } else {
            effective_soft = desired;
        }
        raised = effective_soft > previous_soft;
    }

    Ok(NofileLimitReport {
        previous_soft,
        effective_soft,
        hard_limit,
        target,
        raised,
        capped_by_hard_limit: effective_soft < target,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_target_nofile_soft_respects_hard_limit_and_never_lowers() {
        assert_eq!(compute_target_nofile_soft(256, 10_240, 4_096), 4_096);
        assert_eq!(compute_target_nofile_soft(256, 2_048, 4_096), 2_048);
        assert_eq!(compute_target_nofile_soft(8_192, 10_240, 4_096), 8_192);
        assert_eq!(
            compute_target_nofile_soft(256, libc::RLIM_INFINITY, 4_096),
            4_096
        );
    }

    #[test]
    fn raise_rlimit_nofile_meets_target_bounded_by_hard_limit() -> Result<(), std::io::Error> {
        let report = raise_rlimit_nofile(TARGET_RLIMIT_NOFILE)?;
        let expected_min = if report.hard_limit == libc::RLIM_INFINITY {
            TARGET_RLIMIT_NOFILE
        } else {
            TARGET_RLIMIT_NOFILE.min(report.hard_limit)
        };
        assert!(
            report.effective_soft >= expected_min,
            "effective_soft {} < expected_min {}",
            report.effective_soft,
            expected_min
        );
        assert_eq!(
            report.capped_by_hard_limit,
            report.effective_soft < TARGET_RLIMIT_NOFILE
        );
        Ok(())
    }
}
