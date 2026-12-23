//! Regression tests for `#460`: `crates/owo-ptyd/owo-component.json` sets
//! `launch.process_type = "Interactive"` and `LivePtySession::spawn` clears inherited
//! macOS `PRIO_DARWIN_BG` throttling in `pre_exec` so child PTY processes stay P-core eligible.

use std::fs;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::process::Command;
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use owo_ptyd::{LivePtySession, PtySpawnConfig};
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn ptyd_component_manifest_declares_interactive_process_type() -> TestResult {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("owo-component.json");
    let raw = fs::read_to_string(&manifest_path)?;
    let parsed: Value = serde_json::from_str(&raw)?;
    assert_eq!(
        parsed
            .pointer("/launch/process_type")
            .and_then(Value::as_str),
        Some("Interactive"),
        "crates/owo-ptyd/owo-component.json must declare launch.process_type = Interactive"
    );
    Ok(())
}

/// Runs inside an isolated subprocess so enabling `PRIO_DARWIN_BG` never affects sibling tests.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "invoked via subprocess by pty_child_clears_inherited_prio_darwin_bg"]
fn pty_child_clears_inherited_prio_darwin_bg_worker() -> TestResult {
    if std::env::var_os("OWO_TEST_PRIO_DARWIN_BG_WORKER").is_none() {
        return Ok(());
    }

    // SAFETY: `setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG)` operates only on this
    // isolated child test process.
    let proc_rc = unsafe { libc::setpriority(libc::PRIO_DARWIN_PROCESS, 0, libc::PRIO_DARWIN_BG) };
    if proc_rc != 0 {
        return Err(format!(
            "setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG) failed: {}",
            std::io::Error::last_os_error()
        )
        .into());
    }
    // SAFETY: `setpriority(PRIO_DARWIN_THREAD, 0, PRIO_DARWIN_BG)` operates only on this
    // isolated worker thread.
    let thr_rc = unsafe { libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG) };
    if thr_rc != 0 {
        return Err(format!(
            "setpriority(PRIO_DARWIN_THREAD, 0, PRIO_DARWIN_BG) failed: {}",
            std::io::Error::last_os_error()
        )
        .into());
    }
    // SAFETY: `getpriority` with `who = 0` queries only the calling process's background state.
    let parent_proc = unsafe { libc::getpriority(libc::PRIO_DARWIN_PROCESS, 0) };
    assert_eq!(
        parent_proc, 1,
        "precondition failed: worker process must have PRIO_DARWIN_PROCESS=1 before spawning PTY"
    );
    // SAFETY: `getpriority` with `who = 0` queries only the calling thread's background state.
    let parent_thr = unsafe { libc::getpriority(libc::PRIO_DARWIN_THREAD, 0) };
    assert_eq!(
        parent_thr, 1,
        "precondition failed: worker thread must have PRIO_DARWIN_THREAD=1 before spawning PTY"
    );

    let script = format!(
        "import ctypes; lib = ctypes.CDLL(None); print('PRIO_PROC=' + str(lib.getpriority({}, 0)) + ' PRIO_THR=' + str(lib.getpriority({}, 0)) + ' DONE')",
        libc::PRIO_DARWIN_PROCESS,
        libc::PRIO_DARWIN_THREAD
    );
    let cfg = PtySpawnConfig {
        program: "/usr/bin/python3".to_owned(),
        args: vec!["-c".to_owned(), script],
        ..PtySpawnConfig::default()
    };
    let mut session = LivePtySession::spawn("prio-darwin-bg-test", &cfg)?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut observed = String::new();
    while Instant::now() < deadline {
        if let Ok(snap) = session.scrollback_snapshot() {
            observed = String::from_utf8_lossy(&snap).into_owned();
            if observed.contains("DONE") {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    session.terminate();

    assert!(
        observed.contains("PRIO_PROC=0 PRIO_THR=0 DONE"),
        "expected PTY child to clear inherited PRIO_DARWIN_BG on both process and thread, got output: {observed:?}"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn pty_child_clears_inherited_prio_darwin_bg() -> TestResult {
    let exe = std::env::current_exe()?;
    let output = Command::new(exe)
        .arg("--exact")
        .arg("pty_child_clears_inherited_prio_darwin_bg_worker")
        .arg("--ignored")
        .arg("--nocapture")
        .env("OWO_TEST_PRIO_DARWIN_BG_WORKER", "1")
        .output()?;
    assert!(
        output.status.success(),
        "isolated PRIO_DARWIN_BG worker failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
