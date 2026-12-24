//! Concurrency, active/background isolation, DEC 2026 gating, and OSC fidelity tests
//! for `PtyWorkerPool` (`#463`).

use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::left_rail::{SessionLinkState, SessionStatus};
use owo_mux::pty_pool::{
    shard_index_for_session, PtyWorkerPool, SessionSlot, SharedGhosttyVt,
};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::runtime_bridge::{MuxRuntime, PTY_IDLE_TIMEOUT_MS};
use owo_mux::shell::BoringShell;
use owo_mux::terminal_pane::{
    ProgramStatusKind, ProgramStatusState, ProgressState, ReplayFrameDecoder,
    MAX_FRAMED_REPLAY_BYTES, PTY_REPLAY_HEADER_MAGIC, PTY_REPLAY_HEADER_VERSION,
};
use owo_mux::terminal_vt::{GhosttyVt, TerminalVt};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    pred()
}

fn build_owor_frame(replay: &[u8], live: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + replay.len() + live.len());
    out.extend_from_slice(PTY_REPLAY_HEADER_MAGIC);
    out.extend_from_slice(&PTY_REPLAY_HEADER_VERSION.to_be_bytes());
    out.extend_from_slice(&(replay.len() as u64).to_be_bytes());
    out.extend_from_slice(replay);
    out.extend_from_slice(live);
    out
}

#[test]
fn thirty_concurrent_streaming_ptys_parse_in_parallel_with_zero_hidden_tab_wakeups() -> TestResult {
    const SESSION_COUNT: usize = 30;
    const LINES_PER_SESSION: usize = 40;

    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_cb = Arc::clone(&wake_count);
    let shard_count = PtyWorkerPool::default_shard_count().max(2);
    let pool = PtyWorkerPool::new(
        shard_count,
        Arc::new(move || {
            wake_cb.fetch_add(1, Ordering::SeqCst);
        }),
    )?;
    assert_eq!(pool.shard_count(), shard_count);

    let mut shell = BoringShell::with_v16_live_workspace(
        Some(std::path::PathBuf::from("/tmp")),
        Some("test-host".into()),
    );
    shell.set_pty_worker_pool(Arc::clone(&pool));

    // Create 30 live sessions (index 0 = active tab, indices 1..30 = 29 hidden tabs).
    let mut session_ids = Vec::with_capacity(SESSION_COUNT);
    let first_id = shell.left_rail().active_session_id().to_owned();
    assert!(!first_id.is_empty());
    session_ids.push(first_id);
    for idx in 1..SESSION_COUNT {
        let sid = shell.left_rail_mut().create_live_shell_session(
            None,
            &format!("tab-{idx:02}"),
            "test-host",
            "ws",
        );
        session_ids.push(sid);
    }
    // Keep session 0 active, sessions 1..30 hidden.
    let active_id = session_ids[0].clone();
    assert!(shell.left_rail_mut().select_session(&active_id));
    // Sync active terminal via public helper path by attaching all 30 streams.
    let mut peers: Vec<UnixStream> = Vec::with_capacity(SESSION_COUNT);
    for sid in &session_ids {
        let (client, peer) = UnixStream::pair()?;
        shell.attach_pty_stream_for_session(sid, client)?;
        peers.push(peer);
    }
    assert!(pool.has_attached_sessions());
    assert_eq!(wake_count.load(Ordering::SeqCst), 0);

    // Phase 1: Stream concurrently across all 29 hidden tabs while active tab is idle.
    // Must parse in parallel across P-core shards with STRICTLY 0 main-queue / CVDisplayLink wakeups.
    let mut writers = Vec::with_capacity(SESSION_COUNT - 1);
    for (idx, mut peer) in peers.split_off(1).into_iter().enumerate() {
        let tab_idx = idx + 1;
        writers.push(thread::spawn(move || -> Result<UnixStream, String> {
            for line in 0..LINES_PER_SESSION {
                let payload = format!(
                    "\x1b[38;5;{}mHIDDEN-{tab_idx:02}-LINE-{line:02}\x1b[0m\r\n",
                    16 + (tab_idx % 200)
                );
                peer.write_all(payload.as_bytes())
                    .map_err(|e| e.to_string())?;
            }
            peer.flush().map_err(|e| e.to_string())?;
            Ok(peer)
        }));
    }
    let mut hidden_peers = Vec::with_capacity(SESSION_COUNT - 1);
    for handle in writers {
        let peer = handle
            .join()
            .map_err(|_| "hidden writer thread panicked")?
            .map_err(std::io::Error::other)?;
        hidden_peers.push(peer);
    }

    // Wait for all 29 hidden sessions to finish parsing their final marker on shard threads.
    let all_hidden_parsed = wait_until(Duration::from_secs(5), || {
        session_ids[1..].iter().enumerate().all(|(i, sid)| {
            let tab_idx = i + 1;
            let expected = format!("HIDDEN-{tab_idx:02}-LINE-{:02}", LINES_PER_SESSION - 1);
            shell.terminal_for_session(sid).is_some_and(|t| {
                t.screen()
                    .visible_lines()
                    .iter()
                    .any(|line| line.contains(&expected))
            })
        })
    });
    assert!(
        all_hidden_parsed,
        "all 29 hidden sessions must finish VT parsing on worker shards"
    );

    // Zero hidden-tab wakeups!
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        0,
        "hidden-tab PTY output must produce strictly 0 CVDisplayLink / main-queue wakeups"
    );

    // Verify multiple distinct P-core shard threads processed the 29 sessions in parallel.
    let mut worker_hashes = HashSet::new();
    let mut shard_indices = HashSet::new();
    for sid in &session_ids[1..] {
        let term = shell
            .terminal_for_session(sid)
            .ok_or("missing hidden session terminal")?;
        let slot = term.screen().slot();
        assert!(slot.bg_generation() > 0, "hidden tab must bump bg_gen");
        assert!(
            slot.total_parsed_bytes() > 0,
            "hidden tab must record parsed bytes"
        );
        let wh = slot.last_worker_thread_hash();
        assert_ne!(wh, 0, "hidden tab must record shard worker thread hash");
        worker_hashes.insert(wh);
        shard_indices.insert(slot.shard_index());
        assert_eq!(
            slot.shard_index(),
            shard_index_for_session(sid, shard_count)
        );
    }
    assert!(
        worker_hashes.len() >= 2,
        "expected >=2 distinct shard worker threads across 29 hidden sessions, got {}",
        worker_hashes.len()
    );
    assert!(
        shard_indices.len() >= 2,
        "expected sessions distributed across >=2 shards, got {:?}",
        shard_indices
    );

    // Poll on Thread 1 must report active_bytes == 0 and bg_bytes > 0 (never waking DisplayLink).
    let poll_hidden = shell.poll_terminal_result()?;
    assert_eq!(
        poll_hidden.active_bytes, 0,
        "hidden-tab output must report 0 active_bytes"
    );
    assert!(
        poll_hidden.bg_bytes > 0,
        "hidden-tab output must report non-zero bg_bytes"
    );

    // Phase 2: Stream on the active tab (tab 0) -> MUST wake main queue and report active_bytes > 0.
    let mut active_peer = peers.remove(0);
    active_peer.write_all(b"ACTIVE-TAB-LIVE-MARKER\r\n")?;
    active_peer.flush()?;
    assert!(
        wait_until(Duration::from_secs(3), || {
            wake_count.load(Ordering::SeqCst) >= 1
        }),
        "active-tab PTY output must fire main-queue wake callback"
    );
    let poll_active = shell.poll_terminal_result()?;
    assert!(
        poll_active.active_bytes >= b"ACTIVE-TAB-LIVE-MARKER\r\n".len(),
        "active-tab poll must report active_bytes, got {poll_active:?}"
    );
    assert!(shell
        .terminal()
        .screen()
        .visible_lines()
        .iter()
        .any(|l| l.contains("ACTIVE-TAB-LIVE-MARKER")));

    // Phase 3: Switch active tab from session 0 to session 1 via Cmd+2 -> old tab 0 becomes hidden
    // (0 wakeups), new tab 1 wakes main queue!
    let target_sid = session_ids[1].clone();
    let clock = ManualClock::new(2_000);
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: None,
            events: vec![InjectEvent::KeyTap {
                key: "2".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: serde_json::Map::new(),
        },
        &clock,
    )?;
    assert_eq!(shell.left_rail().active_session_id(), target_sid);
    let wakes_before_switch_writes = wake_count.load(Ordering::SeqCst);

    // Write to old active tab (now hidden) -> 0 wakeups.
    active_peer.write_all(b"OLD-ACTIVE-NOW-HIDDEN\r\n")?;
    active_peer.flush()?;
    assert!(wait_until(Duration::from_secs(3), || {
        shell.terminal_for_session(&active_id).is_some_and(|t| {
            t.screen()
                .visible_lines()
                .iter()
                .any(|l| l.contains("OLD-ACTIVE-NOW-HIDDEN"))
        })
    }));
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        wakes_before_switch_writes,
        "demoted active tab must no longer fire main-queue wakeups"
    );

    // Write to newly active tab 1 -> fires wake callback.
    hidden_peers[0].write_all(b"NEW-ACTIVE-TAB-1\r\n")?;
    hidden_peers[0].flush()?;
    assert!(wait_until(Duration::from_secs(3), || {
        wake_count.load(Ordering::SeqCst) > wakes_before_switch_writes
    }));

    drop(active_peer);
    drop(hidden_peers);
    drop(shell);
    assert!(wait_until(Duration::from_secs(3), || {
        !pool.has_attached_sessions()
    }));
    Ok(())
}

#[test]
fn synchronized_update_2026_gates_active_wakeups_until_esu_or_watchdog() -> TestResult {
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_cb = Arc::clone(&wake_count);
    let pool = PtyWorkerPool::new(
        2,
        Arc::new(move || {
            wake_cb.fetch_add(1, Ordering::SeqCst);
        }),
    )?;

    let slot = SessionSlot::new(GhosttyVt::new(80, 24)?, true);
    let (client, mut peer) = UnixStream::pair()?;
    let handle = pool.attach_session(
        "sync-2026-test",
        Arc::clone(&slot),
        client,
        ReplayFrameDecoder::Live,
        &[],
        true,
    )?;

    // 1. Send BSU (?2026h) + partial frame without ESU -> shard must NOT wake main queue.
    peer.write_all(b"\x1b[?2026h\x1b[1;1HFRAME_PART_1")?;
    peer.flush()?;
    assert!(wait_until(Duration::from_secs(2), || {
        slot.total_parsed_bytes() >= b"\x1b[?2026h\x1b[1;1HFRAME_PART_1".len() as u64
    }));
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        0,
        "active tab inside ?2026h synchronized update must not wake CVDisplayLink"
    );
    assert!(!slot.active_dirty.load(Ordering::Acquire));

    // 2. Send ESU (?2026l) -> wakes main queue immediately.
    peer.write_all(b"_PART_2\x1b[?2026l")?;
    peer.flush()?;
    assert!(wait_until(Duration::from_secs(2), || {
        wake_count.load(Ordering::SeqCst) >= 1
    }));
    assert!(slot.active_dirty.load(Ordering::Acquire));
    let _ = slot.take_active_dirty();

    let vt = SharedGhosttyVt::from_slot(Arc::clone(&slot));
    assert!(vt
        .visible_lines()
        .iter()
        .any(|l| l.contains("FRAME_PART_1_PART_2")));

    // 3. Send unterminated BSU (?2026h) -> shard EVFILT_TIMER watchdog flushes after ~155ms and wakes.
    let wakes_before_watchdog = wake_count.load(Ordering::SeqCst);
    peer.write_all(b"\x1b[?2026h\x1b[2;1HWATCHDOG_FRAME")?;
    peer.flush()?;
    assert!(
        wait_until(Duration::from_secs(2), || {
            wake_count.load(Ordering::SeqCst) > wakes_before_watchdog
        }),
        "shard EVFILT_TIMER watchdog must flush expired ?2026h sync update and wake main queue"
    );
    assert!(vt
        .visible_lines()
        .iter()
        .any(|l| l.contains("WATCHDOG_FRAME")));

    handle.detach();
    drop(peer);
    Ok(())
}

#[test]
fn fail_closed_owor_headers_and_peer_eof_update_link_state_and_epoch() -> TestResult {
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_cb = Arc::clone(&wake_count);
    let pool = PtyWorkerPool::new(
        2,
        Arc::new(move || {
            wake_cb.fetch_add(1, Ordering::SeqCst);
        }),
    )?;

    let clock = ManualClock::new(1_000);
    let mut rt = MuxRuntime::new_live(
        clock,
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        false,
        None,
    )?;
    rt.set_pty_worker_pool(Arc::clone(&pool));
    let active_id = rt.shell().left_rail().active_session_id().to_owned();

    // 1. Bad OWOR magic in initial_bytes fails closed and leaves link_state == Disconnected.
    let (client_bad, _peer_bad) = UnixStream::pair()?;
    let bad_magic = b"NOPE\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00";
    let err = rt
        .shell_mut()
        .attach_pty_stream_for_session_with_decoder_and_initial(
            &active_id,
            client_bad,
            ReplayFrameDecoder::new_framed(),
            bad_magic,
        );
    assert!(err.is_err(), "bad OWOR magic must fail closed");
    assert!(!rt.shell().terminal().is_attached());
    assert_eq!(
        rt.shell().terminal().link_state(),
        SessionLinkState::Disconnected
    );
    assert!(!pool.has_attached_sessions());

    // 2. Oversized OWOR replay_bytes (> MAX_FRAMED_REPLAY_BYTES) fails closed.
    let (client_big, _peer_big) = UnixStream::pair()?;
    let mut oversized = Vec::with_capacity(16);
    oversized.extend_from_slice(PTY_REPLAY_HEADER_MAGIC);
    oversized.extend_from_slice(&PTY_REPLAY_HEADER_VERSION.to_be_bytes());
    oversized.extend_from_slice(&(MAX_FRAMED_REPLAY_BYTES + 1).to_be_bytes());
    let err = rt
        .shell_mut()
        .attach_pty_stream_for_session_with_decoder_and_initial(
            &active_id,
            client_big,
            ReplayFrameDecoder::new_framed(),
            &oversized,
        );
    assert!(err.is_err(), "oversized OWOR replay_bytes must fail closed");
    assert_eq!(
        rt.shell().terminal().link_state(),
        SessionLinkState::Disconnected
    );

    // 3. Async malformed OWOR header over socket: zero parsed bytes, detaches, bumps epoch.
    let (client_async, mut peer_async) = UnixStream::pair()?;
    rt.shell_mut()
        .attach_pty_stream_for_session_with_decoder(
            &active_id,
            client_async,
            ReplayFrameDecoder::new_framed(),
        )?;
    let epoch_before = rt.pty_attachment_epoch();
    let _ = rt.poll_live_data();
    peer_async.write_all(bad_magic)?;
    peer_async.flush()?;
    assert!(wait_until(Duration::from_secs(2), || {
        !rt.shell().terminal().is_attached()
    }));
    assert_eq!(
        rt.shell().terminal().screen().slot().total_parsed_bytes(),
        0,
        "rejected async OWOR header bytes must not be counted as parsed"
    );
    assert_eq!(
        rt.shell().terminal().screen().slot().take_active_bytes(),
        0,
        "rejected async OWOR header must not count as active bytes"
    );
    assert!(rt.poll_terminal_result().is_err());
    assert!(
        rt.pty_attachment_epoch() > epoch_before,
        "pooled async OWOR error must bump pty_attachment_epoch"
    );
    assert!(rt.poll_live_data());
    assert_eq!(
        rt.shell().terminal().link_state(),
        SessionLinkState::Disconnected
    );

    // 4. Clean peer EOF on active tab: detaches, wakes active callback, bumps epoch, marks dirty.
    let (client_eof, peer_eof) = UnixStream::pair()?;
    rt.attach_live_pty_for_session(&active_id, active_id.clone(), client_eof)?;
    let _ = rt.poll_terminal_result()?;
    let _ = rt.poll_live_data();
    let epoch_before_eof = rt.pty_attachment_epoch();
    let wakes_before_eof = wake_count.load(Ordering::SeqCst);
    drop(peer_eof);
    assert!(wait_until(Duration::from_secs(2), || {
        !rt.shell().terminal().is_attached() && wake_count.load(Ordering::SeqCst) > wakes_before_eof
    }));
    let eof_res = rt.poll_terminal_result()?;
    assert!(eof_res.status_changed);
    assert!(
        rt.pty_attachment_epoch() > epoch_before_eof,
        "pooled peer EOF must bump pty_attachment_epoch"
    );
    assert!(
        rt.poll_live_data(),
        "pooled peer EOF must mark terminal dirty so offline banner repaints"
    );
    assert_eq!(
        rt.shell().terminal().link_state(),
        SessionLinkState::Disconnected
    );

    // 5. Hidden tab peer EOF: 0 active wakeups, reports status_changed on poll.
    let hidden_id = rt.shell_mut().left_rail_mut().create_live_shell_session(
        None,
        "hidden-eof",
        "test-host",
        "ws",
    );
    assert!(rt.shell_mut().left_rail_mut().select_session(&active_id));
    let (hidden_client, hidden_peer) = UnixStream::pair()?;
    rt.attach_live_pty_for_session(&hidden_id, hidden_id.clone(), hidden_client)?;
    let wakes_before_hidden_eof = wake_count.load(Ordering::SeqCst);
    drop(hidden_peer);
    assert!(wait_until(Duration::from_secs(2), || {
        rt.shell()
            .terminal_for_session(&hidden_id)
            .is_some_and(|t| !t.is_attached())
    }));
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        wakes_before_hidden_eof,
        "hidden-tab EOF must not wake active DisplayLink"
    );
    let hidden_eof_res = rt.poll_terminal_result()?;
    assert!(hidden_eof_res.status_changed);
    Ok(())
}

#[test]
fn send_input_large_backpressure_evfilt_write_and_broken_pipe() -> TestResult {
    let pool = PtyWorkerPool::new(2, Arc::new(|| {}))?;
    let mut shell = BoringShell::with_v16_live_workspace(
        Some(std::path::PathBuf::from("/tmp")),
        Some("test-host".into()),
    );
    shell.set_pty_worker_pool(Arc::clone(&pool));
    let (client, mut peer) = UnixStream::pair()?;
    shell.attach_active_pty_stream(client)?;

    // Send 256 KiB payload (> default Unix socket send buffer) to exercise WouldBlock + EVFILT_WRITE.
    let payload: Vec<u8> = (0..(256 * 1024)).map(|i| b'A' + (i % 26) as u8).collect();
    let sent = shell.send_terminal_input(&payload)?;
    assert_eq!(sent, payload.len());

    let expected = payload.clone();
    let reader = thread::spawn(move || -> Result<UnixStream, String> {
        // Brief pause lets the shard fill kernel SO_SNDBUF and arm EVFILT_WRITE.
        thread::sleep(Duration::from_millis(20));
        let mut received = Vec::with_capacity(expected.len());
        let mut buf = [0u8; 8192];
        while received.len() < expected.len() {
            let n = peer.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err(format!(
                    "unexpected EOF at {}/{}",
                    received.len(),
                    expected.len()
                ));
            }
            received.extend_from_slice(&buf[..n]);
        }
        if received != expected {
            return Err("received payload mismatch".into());
        }
        Ok(peer)
    });
    let peer = reader
        .join()
        .map_err(|_| "reader thread panicked")?
        .map_err(std::io::Error::other)?;
    assert!(wait_until(Duration::from_secs(2), || {
        shell.terminal().pending_outbound_len() == 0
    }));

    // Peer closes -> subsequent send disconnects cleanly via BrokenPipe without spinning.
    drop(peer);
    let _ = shell.send_terminal_input(b"after-close");
    assert!(wait_until(Duration::from_secs(2), || {
        !shell.terminal().is_attached()
    }));
    Ok(())
}

#[test]
fn mux_runtime_isolates_hidden_control_bytes_and_preserves_overflowed_osc_metadata() -> TestResult {
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_cb = Arc::clone(&wake_count);
    let pool = PtyWorkerPool::new(
        4,
        Arc::new(move || {
            wake_cb.fetch_add(1, Ordering::SeqCst);
        }),
    )?;

    let clock = ManualClock::new(1_000);
    let mut rt = MuxRuntime::new_live(
        clock.clone(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        false,
        None,
    )?;
    rt.set_pty_worker_pool(Arc::clone(&pool));

    let active_id = rt.shell().left_rail().active_session_id().to_owned();
    let hidden_id = rt.shell_mut().left_rail_mut().create_live_shell_session(
        None,
        "hidden-tab",
        "test-host",
        "ws",
    );
    assert!(rt.shell_mut().left_rail_mut().select_session(&active_id));

    let (active_client, mut active_peer) = UnixStream::pair()?;
    let (hidden_client, mut hidden_peer) = UnixStream::pair()?;
    rt.attach_live_pty_for_session(&active_id, active_id.clone(), active_client)?;
    rt.attach_live_pty_for_session(&hidden_id, hidden_id.clone(), hidden_client)?;

    // Move active session to Idle by advancing clock past PTY_IDLE_TIMEOUT_MS.
    clock.advance_ms(PTY_IDLE_TIMEOUT_MS + 1_000);
    let _ = rt.poll_terminal_result()?;
    let active_status = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == active_id)
        .map(|s| s.status);
    assert_eq!(active_status, Some(SessionStatus::Idle));

    // Stream control-only bytes (no grid gen bump) on hidden tab: must NOT wake active tab
    // AND must NOT misattribute activity to the idle active tab!
    let wakes_before = wake_count.load(Ordering::SeqCst);
    hidden_peer.write_all(b"\x1b[0m\x1b[0m\x1b[0m")?;
    hidden_peer.flush()?;
    assert!(wait_until(Duration::from_secs(2), || {
        rt.shell()
            .terminal_for_session(&hidden_id)
            .is_some_and(|t| t.screen().slot().total_parsed_bytes() >= 12)
    }));
    assert_eq!(wake_count.load(Ordering::SeqCst), wakes_before);
    let ctrl_res = rt.poll_terminal_result()?;
    assert_eq!(ctrl_res.active_bytes, 0);
    assert!(ctrl_res.bg_bytes >= 12);
    let active_status_after = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == active_id)
        .map(|s| s.status);
    assert_eq!(
        active_status_after,
        Some(SessionStatus::Idle),
        "hidden control-only bytes must not flip idle active tab to Running"
    );

    // Overflow MAX_SLOT_EVENTS (4096) after OSC 2 title + OSC 7 CWD on hidden tab:
    // sync_metadata() fallback must STILL propagate title & CWD onto left_rail!
    let mut flood = Vec::with_capacity(5_100);
    flood.extend_from_slice(b"\x1b]2;overflow-survived-title\x07\x1b]7;file://localhost/tmp\x07");
    flood.resize(flood.len() + 5_000, 0x07);
    let expected_total = rt
        .shell()
        .terminal_for_session(&hidden_id)
        .map_or(0, |t| t.screen().slot().total_parsed_bytes())
        + flood.len() as u64;
    hidden_peer.write_all(&flood)?;
    hidden_peer.flush()?;
    assert!(wait_until(Duration::from_secs(3), || {
        rt.shell()
            .terminal_for_session(&hidden_id)
            .is_some_and(|t| t.screen().slot().total_parsed_bytes() >= expected_total)
    }));
    assert_eq!(wake_count.load(Ordering::SeqCst), wakes_before);
    let _ = rt.poll_terminal_result()?;
    let hidden_sess = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == hidden_id)
        .ok_or("missing hidden session")?;
    assert_eq!(
        rt.shell().left_rail().effective_session_title(hidden_sess),
        "overflow-survived-title"
    );

    // Active tab output + concurrent resize + build_scene stress stays tear-free and updates status.
    let writer = thread::spawn(move || -> Result<UnixStream, String> {
        for i in 0..80 {
            let line = format!("\x1b[32mstream-burst-{i:03}\x1b[0m\r\n");
            active_peer
                .write_all(line.as_bytes())
                .map_err(|e| e.to_string())?;
        }
        active_peer.flush().map_err(|e| e.to_string())?;
        Ok(active_peer)
    });
    for step in 0..10 {
        let cols = if step % 2 == 0 { 80 } else { 92 };
        let rows = if step % 2 == 0 { 24 } else { 28 };
        let _ = rt.shell_mut().terminal_mut().resize(cols, rows);
        let _ = rt.build_scene(1440, 900, 1.0)?;
    }
    let _keep_active_peer = writer
        .join()
        .map_err(|_| "active writer panicked")?
        .map_err(std::io::Error::other)?;
    assert!(wait_until(Duration::from_secs(2), || {
        wake_count.load(Ordering::SeqCst) > wakes_before
    }));
    let active_res = rt.poll_terminal_result()?;
    assert!(active_res.active_bytes > 0);
    let active_status_live = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == active_id)
        .map(|s| s.status);
    assert_eq!(active_status_live, Some(SessionStatus::Running));
    Ok(())
}

#[test]
fn pooled_sessions_preserve_osc_signals_and_owor_replay_framing() -> TestResult {
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_cb = Arc::clone(&wake_count);
    let pool = PtyWorkerPool::new(
        4,
        Arc::new(move || {
            wake_cb.fetch_add(1, Ordering::SeqCst);
        }),
    )?;

    let mut shell = BoringShell::with_v16_live_workspace(
        Some(std::path::PathBuf::from("/tmp")),
        Some("test-host".into()),
    );
    shell.set_pty_worker_pool(Arc::clone(&pool));
    let active_id = shell.left_rail().active_session_id().to_owned();
    let hidden_id = shell.left_rail_mut().create_live_shell_session(
        None,
        "hidden-osc",
        "test-host",
        "ws",
    );
    assert!(shell.left_rail_mut().select_session(&active_id));

    // Attach active session with OWOR v1 framed initial bytes (replay suppresses DSR + OSC 52,
    // while live trailing bytes emit DSR reply back over socket + OSC 7501/7577/9;4/2/7/133).
    let (active_client, mut active_peer) = UnixStream::pair()?;
    active_peer.set_nonblocking(true)?;
    let initial_framed = build_owor_frame(
        b"REPLAY_LINE\r\n\x1b[6n\x1b]52;c;c3RhbGU=\x07",
        b"LIVE_LINE\r\n\x1b[6n",
    );
    shell.attach_pty_stream_for_session_with_decoder_and_initial(
        &active_id,
        active_client,
        ReplayFrameDecoder::new_framed(),
        &initial_framed,
    )?;

    // Shard must flush the live DSR reply (\x1b[row;colR) back to active_peer without the replay DSR!
    let mut reply_buf = Vec::new();
    let got_dsr = wait_until(Duration::from_secs(2), || {
        let mut tmp = [0u8; 64];
        if let Ok(n) = active_peer.read(&mut tmp) {
            reply_buf.extend_from_slice(&tmp[..n]);
        }
        reply_buf.ends_with(b"R")
    });
    assert!(got_dsr, "expected live DSR reply from shard, got {reply_buf:?}");
    assert_eq!(
        reply_buf.iter().filter(|&&b| b == b'R').count(),
        1,
        "replay DSR must be suppressed; only live DSR reply expected: {reply_buf:?}"
    );
    assert!(
        shell.take_pending_clipboard_copy().is_none(),
        "stale replay OSC 52 must not overwrite clipboard"
    );

    // Attach hidden session and stream OSC 0/2 title, OSC 7 CWD, OSC 7501 status, OSC 7577 resume,
    // and OSC 9;4 progress across the shard thread.
    let (hidden_client, mut hidden_peer) = UnixStream::pair()?;
    shell.attach_pty_stream_for_session(&hidden_id, hidden_client)?;
    let wakes_before_hidden_osc = wake_count.load(Ordering::SeqCst);

    let osc_stream = concat!(
        "\x1b]7;file://localhost/tmp\x07",
        "\x1b]2;running cargo test\x07",
        "\x1b]7501;state=blocked:kind=permission:title=YnVpbGRpbmctNDYz\x07",
        "\x1b]7577;app=claude-code:session_id=sess-463-resume\x07",
        "\x1b]9;4;1;72\x07",
    );
    hidden_peer.write_all(osc_stream.as_bytes())?;
    hidden_peer.flush()?;

    assert!(wait_until(Duration::from_secs(2), || {
        shell
            .terminal_for_session(&hidden_id)
            .is_some_and(|t| t.screen().slot().total_parsed_bytes() >= osc_stream.len() as u64)
    }));
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        wakes_before_hidden_osc,
        "hidden-tab OSC telemetry must not fire active CVDisplayLink wakeups"
    );

    let poll_res = shell.poll_terminal_result()?;
    assert_eq!(poll_res.active_bytes, 0);
    assert!(poll_res.bg_bytes >= osc_stream.len());
    assert!(
        poll_res.status_changed,
        "hidden-tab OSC title/status/cwd events must set status_changed"
    );

    let hidden_term = shell
        .terminal_for_session(&hidden_id)
        .ok_or("missing hidden terminal")?;
    let ps = hidden_term
        .last_program_status()
        .ok_or("missing OSC 7501 ProgramStatus")?;
    assert_eq!(ps.kind, ProgramStatusKind::Permission);
    assert_eq!(ps.state, ProgramStatusState::Blocked);
    assert_eq!(ps.title, "building-463");
    let prog = hidden_term
        .last_progress()
        .ok_or("missing OSC 9;4 ProgressReport")?;
    assert_eq!(prog.state, ProgressState::Set);
    assert_eq!(prog.progress, Some(72));
    let resume = hidden_term
        .last_session_resume()
        .ok_or("missing OSC 7577 SessionResume")?;
    assert_eq!(resume.app.as_deref(), Some("claude-code"));
    assert_eq!(resume.session_id.as_deref(), Some("sess-463-resume"));

    let rail_sess = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == hidden_id)
        .ok_or("missing hidden session in left rail")?;
    assert_eq!(
        shell.left_rail().effective_session_title(rail_sess),
        "building-463"
    );
    Ok(())
}

#[test]
fn occlusion_pause_drains_pty_without_waking_and_flushes_on_resume() -> TestResult {
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_cb = Arc::clone(&wake_count);
    let pool = PtyWorkerPool::new(
        2,
        Arc::new(move || {
            wake_cb.fetch_add(1, Ordering::SeqCst);
        }),
    )?;

    let slot = SessionSlot::new(GhosttyVt::new(80, 24)?, true);
    let (client, mut peer) = UnixStream::pair()?;
    let handle = pool.attach_session(
        "occluded-tab",
        Arc::clone(&slot),
        client,
        ReplayFrameDecoder::Live,
        &[],
        true,
    )?;

    pool.set_paused(true);
    peer.write_all(b"OCCLUDED_OUTPUT_LINE\r\n")?;
    peer.flush()?;
    assert!(
        wait_until(Duration::from_secs(2), || {
            slot.total_parsed_bytes() >= b"OCCLUDED_OUTPUT_LINE\r\n".len() as u64
        }),
        "paused pool must keep draining sockets so owo-ptyd never stalls"
    );
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        0,
        "occluded/paused pool must suppress main-queue wakeups"
    );
    assert!(slot.active_dirty.load(Ordering::Acquire));

    // Unpause -> immediately wakes once because active_dirty is set!
    pool.set_paused(false);
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        1,
        "resuming from occlusion must fire wake callback when active_dirty is true"
    );

    handle.detach();
    drop(peer);
    Ok(())
}
