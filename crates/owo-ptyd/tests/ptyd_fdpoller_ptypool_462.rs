//! Regression tests for `#462`:
//! 1. Persistent `FdPoller` + `FdPollerWaker` and zero-churn `poll(2)` `wait_ready`.
//! 2. O(N) `PtydService::list_sessions` across 30+ live sessions (single SQL query, cached
//!    canonicalization, and accurate shared-cwd ambiguity detection).
//! 3. Sharded `UserInteractive` `PtyIoPool` (`2..=4` shards) multiplexing concurrent multi-session
//!    output bursts, stalled-viewer backpressure/eviction, on-demand `EVFILT_TIMER` idle
//!    quiescence, and clean shutdown/reaping with zero zombies.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{wait_ready, FdPoller, PollEvent, PollInterest};
use owo_ptyd::{
    CreateSessionParams, LivePtySession, PtyIoPool, PtyLogChunk, PtySpawnConfig, PtyTelemetryEvent,
    PtyTelemetryUpdate, PtydConfig, PtydService,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> Result<Self, std::io::Error> {
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "owo-ptyd-462-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    pred()
}

#[test]
fn wait_ready_poll_and_fd_poller_coalesce_wakes_without_fd_churn() -> TestResult {
    let (a, mut b) = UnixStream::pair()?;
    a.set_nonblocking(true)?;
    b.set_nonblocking(true)?;

    // 500 back-to-back one-shot `wait_ready` calls must complete rapidly with zero kqueue fd churn.
    let started = Instant::now();
    for _ in 0..500 {
        let r = wait_ready(a.as_raw_fd(), PollInterest::Readable, Duration::ZERO)?;
        assert!(!r.readable && !r.hangup);
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "500 wait_ready(poll) calls took too long: {:?}",
        started.elapsed()
    );

    // Persistent FdPoller coalesces bursts of cross-thread waker triggers and stays clean.
    let mut poller = FdPoller::new()?;
    let waker = poller.waker();
    for _ in 0..32 {
        waker.wake()?;
    }
    let mut events: Vec<PollEvent> = Vec::new();
    let n = poller.wait(&mut events, Some(Duration::from_millis(200)))?;
    assert!(n >= 1 && events.iter().any(|e| e.wake));
    // After consuming the coalesced wake, poller goes completely idle (0 events).
    assert_eq!(poller.wait(&mut events, Some(Duration::from_millis(15)))?, 0);

    // Multiplex two fds simultaneously with distinct tokens.
    let (c, mut d) = UnixStream::pair()?;
    c.set_nonblocking(true)?;
    d.set_nonblocking(true)?;
    poller.register(a.as_raw_fd(), 101, PollInterest::Readable)?;
    poller.register(c.as_raw_fd(), 202, PollInterest::Readable)?;
    b.write_all(b"A")?;
    d.write_all(b"C")?;

    let mut saw_a = false;
    let mut saw_c = false;
    let deadline = Instant::now() + Duration::from_millis(500);
    while (!saw_a || !saw_c) && Instant::now() < deadline {
        poller.wait(&mut events, Some(Duration::from_millis(50)))?;
        for ev in &events {
            if ev.token == 101 && ev.readable {
                saw_a = true;
            }
            if ev.token == 202 && ev.readable {
                saw_c = true;
            }
        }
    }
    assert!(saw_a && saw_c, "expected both multiplexed tokens to fire");

    poller.deregister(a.as_raw_fd())?;
    poller.deregister(c.as_raw_fd())?;
    Ok(())
}

fn mk_session_params(
    session_id: String,
    title: String,
    program: String,
    args: Vec<String>,
    cwd: Option<String>,
    spawn_pty: bool,
) -> CreateSessionParams {
    CreateSessionParams {
        session_id: Some(session_id),
        title,
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program,
        args,
        cwd,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty,
        ..Default::default()
    }
}

#[test]
fn list_sessions_scales_linearly_across_32_live_sessions_with_shared_cwds() -> TestResult {
    let dir = ScratchDir::new("list-32")?;
    let ptyd_dir = dir.path.join("ptyd");
    let shared_cwd = dir.path.join("shared-ws");
    let unique_cwd = dir.path.join("unique-ws");
    fs::create_dir_all(&ptyd_dir)?;
    fs::create_dir_all(&shared_cwd)?;
    fs::create_dir_all(&unique_cwd)?;

    let mut svc = PtydService::open(PtydConfig::in_dir(&ptyd_dir))?;

    let shared_alias = dir.path.join("shared-ws-link");
    std::os::unix::fs::symlink(&shared_cwd, &shared_alias)?;

    // Executable `claude` shim so every live session resolves to the `claude` profile
    // (`supports_ctx == true`) and exercises the O(N) `shared_cwd_counts` + cached canonicalize
    // path across all 32 live sessions.
    let bin_dir = dir.path.join("bin");
    fs::create_dir_all(&bin_dir)?;
    let fake_claude = bin_dir.join("claude");
    fs::write(&fake_claude, b"#!/bin/sh\nexec /bin/cat\n")?;
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755))?;
    }
    let fake_claude_str = fake_claude.to_string_lossy().into_owned();

    const TOTAL_SESSIONS: usize = 32;
    for idx in 0..TOTAL_SESSIONS {
        let cwd = if idx == 0 {
            Some(unique_cwd.to_string_lossy().into_owned())
        } else if idx % 2 == 0 {
            Some(shared_cwd.to_string_lossy().into_owned())
        } else {
            Some(shared_alias.to_string_lossy().into_owned())
        };
        let _view = svc.create_session(mk_session_params(
            format!("s32-{idx:02}"),
            format!("Session {idx:02}"),
            fake_claude_str.clone(),
            Vec::new(),
            cwd,
            true,
        ))?;
    }

    // Also add 4 detached sessions sharing the same cwd (must not break count or views).
    for idx in 0..4usize {
        let _ = svc.create_session(mk_session_params(
            format!("s32-det-{idx}"),
            format!("Detached {idx}"),
            "/bin/sh".to_owned(),
            Vec::new(),
            Some(shared_cwd.to_string_lossy().into_owned()),
            false,
        ))?;
    }

    // Run 10 back-to-back `list_sessions()` calls across all 36 sessions (32 live + 4 detached).
    let started = Instant::now();
    let mut last_views = Vec::new();
    for _ in 0..10 {
        last_views = svc.list_sessions()?;
    }
    let elapsed = started.elapsed();

    assert_eq!(last_views.len(), TOTAL_SESSIONS + 4);
    let live_count = last_views.iter().filter(|v| v.live).count();
    assert_eq!(live_count, TOTAL_SESSIONS);
    assert!(
        elapsed < Duration::from_secs(5),
        "10 O(N) list_sessions() calls over 32 live sessions took too long: {elapsed:?}"
    );

    // Spot-check parity between `list_sessions()` and `session_view()`.
    let single = svc.session_view("s32-00")?;
    let from_list = last_views
        .iter()
        .find(|v| v.session.session_id == "s32-00")
        .ok_or("missing s32-00 in list_sessions")?;
    assert_eq!(single.live, from_list.live);
    assert_eq!(single.child_pid, from_list.child_pid);
    assert_eq!(single.agent_profile, from_list.agent_profile);
    assert_eq!(single.ctx_pct, from_list.ctx_pct);

    // Cleanly close all live sessions.
    for idx in 0..TOTAL_SESSIONS {
        let _ = svc.close_session(&format!("s32-{idx:02}"))?;
    }
    Ok(())
}

#[test]
fn pty_io_pool_handles_concurrent_bursts_backpressure_eviction_and_idle_timer() -> TestResult {
    let pool = PtyIoPool::with_default_shards()?;
    assert!(
        (2..=4).contains(&pool.shard_count()),
        "expected default shard count in 2..=4, got {}",
        pool.shard_count()
    );

    // 1. Multi-session concurrent output burst + stalled viewer eviction on the same shared pool:
    //    6 sessions bursting concurrently, with session 0 carrying BOTH a stalled viewer and a
    //    healthy sibling viewer, and sessions 1..6 carrying active viewers on the same shards.
    const LINES_PER_BURST: usize = 70_000; // ~4.6 MiB > 4 MiB VIEWER_QUEUE_MAX_BYTES
    let burst_script = format!(
        "read -r go; awk 'BEGIN {{ for (i = 1; i <= {LINES_PER_BURST}; i++) {{ printf \"B%06d-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnop\\n\", i }} }}'; exec /bin/cat"
    );
    let mut burst_session = LivePtySession::spawn_in_pool(
        Arc::clone(&pool),
        "pool-burst-0",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), burst_script],
            ..Default::default()
        },
    )?;

    let (stalled_client, stalled_fd) = UnixStream::pair()?;
    stalled_client.set_read_timeout(Some(Duration::from_millis(150)))?;
    let (close_tx, close_rx) = mpsc::channel::<u32>();
    let _stalled_vid = burst_session.attach_stream_with_close(
        OwnedFd::from(stalled_fd),
        false,
        Some((77, close_tx)),
    )?;

    let (mut healthy_client, healthy_fd) = UnixStream::pair()?;
    healthy_client.set_read_timeout(Some(Duration::from_millis(100)))?;
    let _healthy_vid = burst_session.attach_stream(OwnedFd::from(healthy_fd), false)?;
    assert_eq!(burst_session.metrics()?.attached_viewers, 2);

    // Spawn 5 sibling sessions on the same pool producing concurrent output.
    let mut siblings = Vec::new();
    let mut sibling_viewers = Vec::new();
    for idx in 1..=5usize {
        let s = LivePtySession::spawn_in_pool(
            Arc::clone(&pool),
            format!("pool-sib-{idx}"),
            &PtySpawnConfig {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    format!("for i in $(seq 1 200); do printf 'SIB{idx}-%03d\\n' \"$i\"; done; echo SIB_END_{idx}; exec /bin/cat"),
                ],
                ..Default::default()
            },
        )?;
        let (v, fd) = UnixStream::pair()?;
        v.set_read_timeout(Some(Duration::from_millis(100)))?;
        let _ = s.attach_stream(OwnedFd::from(fd), true)?;
        siblings.push(s);
        sibling_viewers.push(v);
    }

    // Trigger burst on session 0 and drain healthy sibling concurrently.
    let started = Instant::now();
    healthy_client.write_all(b"go\n")?;
    let end_marker = format!(
        "B{LINES_PER_BURST:06}-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnop"
    );
    let mut received = Vec::with_capacity(5 * 1024 * 1024);
    let mut buf = [0u8; 32 * 1024];
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        match healthy_client.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let scan_from = received.len().saturating_sub(end_marker.len());
                received.extend_from_slice(&buf[..n]);
                if received[scan_from..]
                    .windows(end_marker.len())
                    .any(|w| w == end_marker.as_bytes())
                {
                    break;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(err) => return Err(err.into()),
        }
    }
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "healthy viewer took too long under stalled sibling: {:?}",
        started.elapsed()
    );
    let healthy_text = String::from_utf8_lossy(&received);
    assert!(healthy_text.contains("B000001-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnop"));
    assert!(healthy_text.contains(&end_marker));

    // Stalled viewer must be evicted promptly and emit its `stream.close` notification (stream_id 77).
    assert!(
        wait_until(Duration::from_secs(2), || {
            burst_session
                .metrics()
                .is_ok_and(|m| m.attached_viewers == 1)
        }),
        "stalled viewer was not evicted"
    );
    let closed_stream_id = close_rx.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(closed_stream_id, 77);

    // All 5 sibling sessions on the same pool must deliver their complete output unblocked.
    let sib_deadline = Instant::now() + Duration::from_secs(6);
    for (offset, viewer) in sibling_viewers.iter_mut().enumerate() {
        let idx = offset + 1;
        let marker = format!("SIB_END_{idx}");
        let mut acc = Vec::new();
        let mut tmp = [0u8; 4096];
        while Instant::now() < sib_deadline {
            match viewer.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    acc.extend_from_slice(&tmp[..n]);
                    if String::from_utf8_lossy(&acc).contains(&marker) {
                        break;
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(err) => return Err(err.into()),
            }
        }
        let text = String::from_utf8_lossy(&acc);
        assert!(text.contains(&format!("SIB{idx}-001")));
        assert!(text.contains(&format!("SIB{idx}-200")));
        assert!(text.contains(&marker));
    }

    // 2. Verify on-demand EVFILT_TIMER transitions `agent_state` busy -> idle after ~2s quiescence.
    let (log_tx, log_rx) = mpsc::sync_channel::<PtyLogChunk>(32);
    let mut idle_sess = LivePtySession::spawn_with_sinks_and_ephemeral_env_in_pool(
        Arc::clone(&pool),
        "pool-idle-timer",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo WORK_STARTED; exec /bin/cat".into()],
            ..Default::default()
        },
        &[],
        Default::default(),
        Some(log_tx),
        None,
    )?;

    let mut saw_busy = false;
    let mut saw_idle = false;
    let timer_deadline = Instant::now() + Duration::from_secs(5);
    while (!saw_busy || !saw_idle) && Instant::now() < timer_deadline {
        if let Ok(chunk) = log_rx.recv_timeout(Duration::from_millis(100)) {
            if chunk.message == "agent_state" {
                match chunk.payload.get("state").and_then(|v| v.as_str()) {
                    Some("busy") => saw_busy = true,
                    Some("idle") => saw_idle = true,
                    _ => {}
                }
            }
        }
    }
    assert!(saw_busy, "expected agent_state=busy after output");
    assert!(
        saw_idle,
        "expected on-demand EVFILT_TIMER to emit agent_state=idle after quiescence"
    );

    // Cleanly terminate and reap every child; dropping `pool` must join all shards promptly.
    idle_sess.terminate();
    burst_session.terminate();
    for mut sib in siblings {
        sib.terminate();
    }
    drop(stalled_client);
    drop(healthy_client);
    drop(sibling_viewers);
    drop(pool);
    Ok(())
}

#[test]
fn post_exit_large_replay_survives_viewer_input_and_half_close_and_reaps_cleanly() -> TestResult {
    let pool = PtyIoPool::new(2)?;
    let (log_tx, log_rx) = mpsc::sync_channel::<PtyLogChunk>(32);
    let (tel_tx, tel_rx) = mpsc::sync_channel::<PtyTelemetryEvent>(32);

    // Emit >300 KiB (exceeding OS AF_UNIX socket buffer) and exit naturally with code 42.
    let total_lines: usize = 5_000;
    let cmd = format!(
        "awk 'BEGIN {{ for (i = 1; i <= {total_lines}; i++) {{ printf \"R%05d-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnop\\n\", i }} }}'; exit 42"
    );
    let mut sess = LivePtySession::spawn_with_sinks_and_ephemeral_env_in_pool(
        Arc::clone(&pool),
        "post-exit-replay",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), cmd],
            ..Default::default()
        },
        &[],
        Default::default(),
        Some(log_tx),
        Some(tel_tx),
    )?;
    let child_pid = sess.child_pid();

    // Wait for natural exit, semantic `session_exited` (exit_code=42), and `ChildExited` telemetry.
    assert!(
        wait_until(Duration::from_secs(5), || !sess.is_alive()),
        "child did not exit in time"
    );
    let mut saw_exit_42 = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !saw_exit_42 && Instant::now() < deadline {
        if let Ok(ev) = log_rx.recv_timeout(Duration::from_millis(50)) {
            if ev.message == "session_exited" && ev.payload.get("exit_code").and_then(|v| v.as_i64()) == Some(42) {
                saw_exit_42 = true;
            }
        }
    }
    assert!(saw_exit_42, "expected session_exited with exit_code=42");

    let mut saw_child_exited = false;
    let tel_deadline = Instant::now() + Duration::from_secs(2);
    while !saw_child_exited && Instant::now() < tel_deadline {
        if let Ok(ev) = tel_rx.recv_timeout(Duration::from_millis(50)) {
            if matches!(ev.update, PtyTelemetryUpdate::ChildExited) {
                saw_child_exited = true;
            }
        }
    }
    assert!(saw_child_exited, "expected PtyTelemetryUpdate::ChildExited");

    // Verify child was reaped (no zombie): waitpid(pid, WNOHANG) -> -1 / ECHILD.
    let pid_i32 = i32::try_from(child_pid)?;
    // SAFETY: inspecting direct child PID with WNOHANG only.
    let wait_rc = unsafe { libc::waitpid(pid_i32, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(wait_rc, -1, "expected child to already be reaped");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );

    // 1. Attach to the already-exited session, immediately write inbound bytes AND half-close
    //    (SHUT_WR) before reading — the full >300 KiB scrollback must still flush losslessly!
    let expected = sess.scrollback_snapshot()?;
    assert!(
        expected.len() > 256 * 1024,
        "expected >256 KiB scrollback, got {}",
        expected.len()
    );
    let (mut client, pty_end) = UnixStream::pair()?;
    client.set_read_timeout(Some(Duration::from_millis(200)))?;
    let (close_tx, close_rx) = mpsc::channel::<u32>();
    let _vid = sess.attach_stream_with_close(OwnedFd::from(pty_end), true, Some((101, close_tx)))?;

    // Simulate terminal DA/OSC reply + write-half close while replay is still queued in out_buf.
    let _ = client.write_all(b"\x1b[?1;2c");
    // SAFETY: `SHUT_WR` on an open UnixStream fd only half-closes our write side.
    unsafe {
        let _ = libc::shutdown(client.as_raw_fd(), libc::SHUT_WR);
    }

    let mut received = Vec::with_capacity(expected.len());
    let mut buf = [0u8; 16 * 1024];
    let drain_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < drain_deadline {
        match client.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(err) => return Err(err.into()),
        }
    }
    assert_eq!(
        received.len(),
        expected.len(),
        "post-exit replay was truncated by viewer input/SHUT_WR"
    );
    assert_eq!(received, expected);
    assert_eq!(close_rx.recv_timeout(Duration::from_secs(2))?, 101);

    // 2. Stalled non-reading viewer attached to an exited session with >256 KiB queued must
    //    time out after PTY_WRITE_TIMEOUT (~2s) and emit its StreamCloseGuard notification.
    let (_stalled_client, stalled_end) = UnixStream::pair()?;
    let (stall_tx, stall_rx) = mpsc::channel::<u32>();
    let _ = sess.attach_stream_with_close(OwnedFd::from(stalled_end), true, Some((202, stall_tx)))?;
    assert_eq!(
        stall_rx.recv_timeout(Duration::from_secs(5))?,
        202,
        "stalled post-exit viewer must be evicted by write-stall timer"
    );

    // 3. Terminating then attempting attach must fail closed WITHOUT firing StreamCloseGuard
    //    (preventing double `stream.close` emission).
    sess.terminate();
    let (_dead_client, dead_end) = UnixStream::pair()?;
    let (fail_tx, fail_rx) = mpsc::channel::<u32>();
    assert!(sess
        .attach_stream_with_close(OwnedFd::from(dead_end), false, Some((303, fail_tx)))
        .is_err());
    assert!(
        fail_rx.try_recv().is_err(),
        "failed attach must not trigger StreamCloseGuard"
    );

    drop(pool);
    Ok(())
}

#[test]
fn large_viewer_paste_applies_backpressure_without_disconnecting_viewer() -> TestResult {
    let pool = PtyIoPool::new(2)?;
    // Slow consumer reads stdin in 4 KiB chunks with short sleeps so master_in_buf (>64 KiB)
    // exercises pause/resume backpressure before printing total byte count.
    let py_script = concat!(
        "import os, sys, time\n",
        "os.write(1, b'PASTE_READY\\n')\n",
        "total = 0\n",
        "target = 131072\n",
        "while total < target:\n",
        "    chunk = os.read(0, 4096)\n",
        "    if not chunk: break\n",
        "    total += len(chunk)\n",
        "    time.sleep(0.005)\n",
        "os.write(1, f'PASTE_BYTES={total}\\n'.encode())\n",
    );
    let mut sess = LivePtySession::spawn_in_pool(
        Arc::clone(&pool),
        "large-paste-bp",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!("stty raw -echo; exec /usr/bin/python3 -u -c \"{py_script}\""),
            ],
            ..Default::default()
        },
    )?;

    assert!(
        wait_until(Duration::from_secs(5), || {
            sess.scrollback_snapshot()
                .is_ok_and(|b| String::from_utf8_lossy(&b).contains("PASTE_READY"))
        }),
        "paste child did not become ready"
    );

    let (mut client, pty_end) = UnixStream::pair()?;
    client.set_read_timeout(Some(Duration::from_millis(200)))?;
    client.set_write_timeout(Some(Duration::from_secs(5)))?;
    let _vid = sess.attach_stream(OwnedFd::from(pty_end), false)?;

    // Send 128 KiB (> 64 KiB MASTER_IN_QUEUE_MAX_BYTES) from a writer thread.
    let mut writer = client.try_clone()?;
    let writer_thread = thread::spawn(move || -> std::io::Result<()> {
        let payload = vec![b'P'; 131_072];
        writer.write_all(&payload)
    });

    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match client.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if String::from_utf8_lossy(&out).contains("PASTE_BYTES=131072") {
                    break;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(err) => return Err(err.into()),
        }
    }
    writer_thread.join().map_err(|_| "writer thread panicked")??;
    let out_text = String::from_utf8_lossy(&out);
    assert!(
        out_text.contains("PASTE_BYTES=131072"),
        "expected full 128 KiB paste delivery without viewer eviction, got: {out_text:?}"
    );
    sess.terminate();
    drop(pool);
    Ok(())
}

#[test]
fn ptyd_service_drop_tears_down_live_sessions_and_viewers_cleanly() -> TestResult {
    let dir = ScratchDir::new("drop-live")?;
    let ptyd_dir = dir.path.join("ptyd");
    fs::create_dir_all(&ptyd_dir)?;

    let mut svc = PtydService::open(PtydConfig::in_dir(&ptyd_dir))?;
    let mut clients = Vec::new();
    let mut close_rxs = Vec::new();
    for idx in 0..4u32 {
        let sid = format!("drop-live-{idx}");
        let _ = svc.create_session(mk_session_params(
            sid.clone(),
            sid.clone(),
            "/bin/sh".to_owned(),
            vec!["-c".to_owned(), "exec /bin/cat".to_owned()],
            None,
            true,
        ))?;
        let (client, pty_end) = UnixStream::pair()?;
        let (tx, rx) = mpsc::channel::<u32>();
        let _ = svc.attach_stream_fd_with_close(
            &format!("pty.{sid}"),
            OwnedFd::from(pty_end),
            false,
            Some((idx + 1, tx)),
        )?;
        clients.push(client);
        close_rxs.push((idx + 1, rx));
    }

    let started = Instant::now();
    drop(svc);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "PtydService::drop hung tearing down live sessions + io_pool: {:?}",
        started.elapsed()
    );
    for (expected_id, rx) in close_rxs {
        assert_eq!(rx.recv_timeout(Duration::from_secs(1))?, expected_id);
    }
    drop(clients);
    Ok(())
}
