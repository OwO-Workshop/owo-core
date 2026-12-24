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
use owo_mux::clock::ManualClock;
use owo_mux::pty_pool::{
    shard_index_for_session, PtyWorkerPool, SessionSlot, SharedGhosttyVt,
};
use owo_mux::shell::BoringShell;
use owo_mux::terminal_pane::{
    ProgramStatusKind, ProgramStatusState, ProgressState, ReplayFrameDecoder,
    PTY_REPLAY_HEADER_MAGIC, PTY_REPLAY_HEADER_VERSION,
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
