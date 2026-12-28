//! Regression & Tier 5 Control Parity suite for `#350`:
//! - `kqueue` PTY FD wakeup (`< 1 frame` on idle `socketpair`, `0.0%` idle CPU, `0 fps` paused,
//!   and recycled-FD epoch re-registration)
//! - Demand-driven `CVDisplayLink` / `PresentDriver` selection
//! - Deferred background-tab reflow during live window resize
//! - Kitty `:2` repeat forwarding via `MuxRuntime::inject_window_input(..., auto_repeat = true)`
//! - Double/triple-click selection, unfocused hover-scroll, and modal fractional scroll damping
//! - Native cursor kind (`IBeam` / `PointingHand` / `Arrow`) & plain-text URL hover fingerprint
//! - Tier 5 Control parity for `mux.left_option_as_alt` and `mux.right_option_as_alt` across
//!   Settings UI (hit-tested `inject_batch_in_viewport`), `owo config set`, and `owo mcp`
//!   (`owo_config_set`) over an isolated `owod` hub, plus `host_wake` wakeup verification.

use std::fs;
use std::io::{Cursor, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_cli::execute_config_cmd;
use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::RpcClient;
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::frame_pacing::{
    ActivityDemand, FramePacer, PresentDriver, PresentWakeContext, PtyFdWakeup,
    FUN_AMBIENT_ACTIVE_HZ,
};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::Rect;
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};
use owo_mux::shell::{compute_v16_layout, BoringShell, MuxCursorKind};
use owo_mux::terminal_vt::TermModes;
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const CONTROL_LIMIT: Duration = Duration::from_secs(4);

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: Map::new(),
    }
}

fn until(mut ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    let deadline = Instant::now() + CONTROL_LIMIT;
    while !ready()? {
        if Instant::now() >= deadline {
            return Err("timed out waiting for expected Control/Mux state".into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn pty_fd_wakeup_fires_sub_frame_on_idle_socketpair_and_stays_silent_when_paused() -> TestResult {
    let (mut pty_writer, mut mux_reader) = UnixStream::pair()?;
    mux_reader.set_nonblocking(true)?;

    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_signal = Arc::new((Mutex::new(0usize), Condvar::new()));
    let wake_count_cb = Arc::clone(&wake_count);
    let wake_signal_cb = Arc::clone(&wake_signal);

    let wait_for_wake = |min_count: usize| -> TestResult {
        let (lock, cv) = &*wake_signal;
        let guard = lock.lock().map_err(|_| "wake signal lock")?;
        let (guard, timeout) = cv
            .wait_timeout_while(guard, Duration::from_millis(250), |count| {
                *count < min_count
            })
            .map_err(|_| "wake condvar wait")?;
        if timeout.timed_out() || *guard < min_count {
            return Err(format!("PTY FD wakeup did not reach count {min_count}").into());
        }
        Ok(())
    };

    let wakeup = PtyFdWakeup::new(move || {
        let next = wake_count_cb.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut guard) = wake_signal_cb.0.lock() {
            *guard = next;
            wake_signal_cb.1.notify_all();
        }
    })?;
    wakeup.sync_fds(&[mux_reader.as_raw_fd()], 1);

    // Idle window with zero bytes written must produce zero spurious wakeups.
    thread::sleep(Duration::from_millis(40));
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        0,
        "idle watched PTY FD must trigger zero spurious wakeups"
    );

    // Spontaneous PTY output on an idle window must wake in < 1 frame (< 16 ms @ 60 Hz).
    let t0 = Instant::now();
    pty_writer.write_all(b"hello-from-idle-pty\r\n")?;
    wait_for_wake(1)?;
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(16),
        "idle PTY FD wakeup must fire in < 1 frame (<16ms), took {elapsed:?}"
    );

    // EV_DISPATCH guarantees no spin loop before the main thread drains and rearms.
    thread::sleep(Duration::from_millis(30));
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        1,
        "EV_DISPATCH must deliver once until drained and rearmed"
    );

    // Drain, rearm, and verify a second burst wakes immediately.
    let mut buf = [0u8; 64];
    let n = mux_reader.read(&mut buf)?;
    assert!(n > 0);
    wakeup.rearm();

    let t1 = Instant::now();
    pty_writer.write_all(b"second-burst\r\n")?;
    wait_for_wake(2)?;
    assert!(
        t1.elapsed() < Duration::from_millis(16),
        "rearmed PTY FD wakeup must fire in < 1 frame"
    );
    let _ = mux_reader.read(&mut buf)?;

    // Pausing (e.g. occluded window) suppresses wakeups completely (0 fps).
    wakeup.set_paused(true);
    thread::sleep(Duration::from_millis(15));
    let before_pause = wake_count.load(Ordering::SeqCst);
    pty_writer.write_all(b"occluded-output\r\n")?;
    thread::sleep(Duration::from_millis(40));
    assert_eq!(
        wake_count.load(Ordering::SeqCst),
        before_pause,
        "paused/occluded PTY wakeup must fire zero wakeups"
    );

    // Unpausing immediately surfaces unread buffered bytes.
    wakeup.set_paused(false);
    wait_for_wake(before_pause + 1)?;
    let _ = mux_reader.read(&mut buf)?;

    // Recycled FD integer after close+reattach must re-register when attach_epoch bumps.
    drop(pty_writer);
    drop(mux_reader);
    let (mut pty_writer2, mut mux_reader2) = UnixStream::pair()?;
    mux_reader2.set_nonblocking(true)?;
    let before_reattach = wake_count.load(Ordering::SeqCst);
    wakeup.sync_fds(&[mux_reader2.as_raw_fd()], 2);
    pty_writer2.write_all(b"after-reattach\r\n")?;
    wait_for_wake(before_reattach + 1)?;
    let _ = mux_reader2.read(&mut buf)?;

    drop(wakeup);
    Ok(())
}

#[test]
fn frame_pacer_select_present_driver_parks_when_occluded_or_idle_with_fd_wakeup() {
    // Seed reduce_motion explicitly so host macOS accessibility settings (e.g. CI VMs) do not skew assertions.
    let mut pacer = FramePacer::new(owo_mux::frame_pacing::PROMOTION_MAX_HZ, false);
    let fd_idle = PresentWakeContext {
        pty_fd_wakeup_armed: true,
        ..Default::default()
    };

    // Visible + idle + kqueue FD wakeup armed => Parked (0.0% idle CPU, zero 1 Hz timer).
    assert_eq!(
        pacer.select_present_driver(1_000_000, ActivityDemand::Idle, fd_idle),
        PresentDriver::Parked
    );

    // Visible + idle without FD wakeup (detached) => OneShotTimer fallback (1 Hz).
    assert_eq!(
        pacer.select_present_driver(
            1_000_000,
            ActivityDemand::Idle,
            PresentWakeContext::default()
        ),
        PresentDriver::OneShotTimer(Duration::from_secs(1))
    );

    // Pending resize debounce or chord timeout with FD wakeup armed => OneShotTimer (never Parked).
    assert_eq!(
        pacer.select_present_driver(
            1_000_000,
            ActivityDemand::Idle,
            PresentWakeContext {
                pending_resize_ms: Some(30),
                ..fd_idle
            }
        ),
        PresentDriver::OneShotTimer(Duration::from_millis(30))
    );
    assert_eq!(
        pacer.select_present_driver(
            1_000_000,
            ActivityDemand::Idle,
            PresentWakeContext {
                has_pending_chords: true,
                ..fd_idle
            }
        ),
        PresentDriver::OneShotTimer(Duration::from_millis(50))
    );

    // Active dirty frame, PTY burst, high-rate motion, or live resize => CVDisplayLink.
    assert_eq!(
        pacer.select_present_driver(1_000_000, ActivityDemand::DiscreteDirty, fd_idle),
        PresentDriver::DisplayLink
    );
    assert_eq!(
        pacer.select_present_driver(
            1_000_000,
            ActivityDemand::Idle,
            PresentWakeContext {
                pty_burst_active: true,
                ..fd_idle
            }
        ),
        PresentDriver::DisplayLink
    );
    assert_eq!(
        pacer.select_present_driver(
            1_000_000,
            ActivityDemand::Idle,
            PresentWakeContext {
                live_resizing: true,
                ..fd_idle
            }
        ),
        PresentDriver::DisplayLink
    );
    assert_eq!(
        pacer.select_present_driver(
            1_000_000,
            ActivityDemand::InteractiveStream { desired_hz: 120 },
            fd_idle
        ),
        PresentDriver::DisplayLink
    );

    // Low-rate Fun ambient (8 Hz) uses OneShotTimer instead of spinning CVDisplayLink at 120 Hz.
    assert!(matches!(
        pacer.select_present_driver(
            1_000_000,
            ActivityDemand::AmbientAnimation {
                desired_hz: FUN_AMBIENT_ACTIVE_HZ
            },
            fd_idle
        ),
        PresentDriver::OneShotTimer(_)
    ));

    // Occluded window ALWAYS parks (CVDisplayLink stopped + zero timers -> 0 fps).
    pacer.set_occluded(true);
    assert_eq!(
        pacer.select_present_driver(
            1_000_000,
            ActivityDemand::InteractiveStream { desired_hz: 120 },
            PresentWakeContext {
                pty_burst_active: true,
                pending_resize_ms: Some(25),
                has_pending_chords: true,
                live_resizing: true,
                pty_fd_wakeup_armed: true,
            }
        ),
        PresentDriver::Parked
    );
}

#[test]
fn deferred_background_tab_reflow_skips_inactive_tabs_during_live_resize() -> TestResult {
    let mut shell = BoringShell::with_v16_demo_workspace();
    let sessions: Vec<String> = shell
        .left_rail()
        .sessions()
        .iter()
        .map(|s| s.id.clone())
        .collect();
    assert!(sessions.len() >= 2, "demo workspace needs >= 2 sessions");
    let first_id = sessions[0].clone();

    // Activate second tab so first tab moves into `session_terminals` cache at initial dims.
    let _ = shell.cycle_session(1);
    let initial_bg_dims = {
        let bg = shell
            .terminal_for_session(&first_id)
            .ok_or("first session should be cached in background")?;
        (bg.with_vt(|vt| vt.cols()), bg.with_vt(|vt| vt.rows()))
    };

    // Live-drag resize updates ONLY the active tab, deferring background tabs.
    let target_cols = initial_bg_dims.0.saturating_add(24);
    let target_rows = initial_bg_dims.1.saturating_add(8);
    let _ = shell.resize_active_local_terminal_grid(target_cols, target_rows)?;
    assert_eq!(
        (
            shell.terminal().with_vt(|vt| vt.cols()),
            shell.terminal().with_vt(|vt| vt.rows())
        ),
        (target_cols, target_rows),
        "active tab must resize immediately during live drag"
    );
    let bg_during_drag = shell
        .terminal_for_session(&first_id)
        .ok_or("background tab should remain cached")?;
    assert_eq!(
        (
            bg_during_drag.with_vt(|vt| vt.cols()),
            bg_during_drag.with_vt(|vt| vt.rows())
        ),
        initial_bg_dims,
        "background tab must NOT reflow during live drag frames"
    );

    // Finalizing resize (windowDidEndLiveResize:) flushes background-tab reflow once.
    let _ = shell.resize_active_terminal(target_cols, target_rows)?;
    let bg_after_end = shell
        .terminal_for_session(&first_id)
        .ok_or("background tab should remain cached")?;
    assert_eq!(
        (
            bg_after_end.with_vt(|vt| vt.cols()),
            bg_after_end.with_vt(|vt| vt.rows())
        ),
        (target_cols, target_rows),
        "background tab should sync once live resize settles"
    );
    Ok(())
}

#[test]
fn kitty_repeat_event_kind_forwards_colon_two_on_auto_repeat() -> TestResult {
    let clock = ManualClock::new(10_000);
    let mut rt = MuxRuntime::new(
        clock,
        SceneRasterTarget::new()?,
        MockAudioBackend::default(),
    )?;
    let (mut pty_peer, mux_side) = UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    rt.shell_mut().terminal_mut().attach_stream_with_decoder(
        mux_side,
        owo_mux::terminal_workspace::ReplayFrameDecoder::Live,
    )?;
    rt.shell_mut().terminal_mut().feed_bytes(b"\x1b[>3u");
    assert!(rt
        .shell()
        .terminal()
        .with_vt(|vt| vt.modes())
        .contains(TermModes::DISAMBIGUATE_ESC_CODES | TermModes::REPORT_EVENT_TYPES));

    // Initial non-repeat ArrowRight => press (no `:2`).
    let _ = rt.inject_window_input(
        &batch(vec![InjectEvent::KeyTap {
            key: "right".into(),
            modifiers: Vec::new(),
            count: 1,
        }]),
        1_440,
        900,
        false,
    )?;
    let mut buf = [0u8; 128];
    let n1 = pty_peer.read(&mut buf)?;
    let press_seq = std::str::from_utf8(&buf[..n1])?;
    assert!(
        !press_seq.contains(":2"),
        "non-repeat key press must not emit Kitty :2 repeat suffix, got {press_seq:?}"
    );

    // Held auto-repeat ArrowRight => Kitty `:2` repeat suffix.
    let _ = rt.inject_window_input(
        &batch(vec![InjectEvent::KeyTap {
            key: "right".into(),
            modifiers: Vec::new(),
            count: 1,
        }]),
        1_440,
        900,
        true,
    )?;
    let n2 = pty_peer.read(&mut buf)?;
    let repeat_seq = std::str::from_utf8(&buf[..n2])?;
    assert_eq!(
        repeat_seq, "\x1b[1;1:2C",
        "auto_repeat=true under Kitty REPORT_EVENT_TYPES must emit :2 repeat sequence"
    );

    // Held printable 'j' under `\x1b[>3u` (REPORT_EVENT_TYPES without REPORT_ALL_KEYS_AS_ESC)
    // still routes cleanly to the PTY, and under `\x1b[>11u` emits explicit `:2` repeat sequence.
    let _ = rt.inject_window_input(
        &batch(vec![InjectEvent::Text { text: "j".into() }]),
        1_440,
        900,
        true,
    )?;
    let n_j_basic = pty_peer.read(&mut buf)?;
    assert_eq!(
        std::str::from_utf8(&buf[..n_j_basic])?,
        "j",
        "printable repeat under >3u without REPORT_ALL_KEYS_AS_ESC must emit plain UTF-8"
    );

    rt.shell_mut().terminal_mut().feed_bytes(b"\x1b[>11u");
    let _ = rt.inject_window_input(
        &batch(vec![InjectEvent::Text { text: "j".into() }]),
        1_440,
        900,
        true,
    )?;
    let n3 = pty_peer.read(&mut buf)?;
    let text_repeat = std::str::from_utf8(&buf[..n3])?;
    assert!(
        text_repeat.contains(":2"),
        "auto-repeated printable key under Kitty REPORT_ALL_KEYS_AS_ESC+REPORT_EVENT_TYPES must emit :2, got {text_repeat:?}"
    );

    // Next non-repeat press must NOT retain sticky repeat state.
    let _ = rt.inject_window_input(
        &batch(vec![InjectEvent::KeyTap {
            key: "right".into(),
            modifiers: Vec::new(),
            count: 1,
        }]),
        1_440,
        900,
        false,
    )?;
    let n4 = pty_peer.read(&mut buf)?;
    let after_seq = std::str::from_utf8(&buf[..n4])?;
    assert!(
        !after_seq.contains(":2"),
        "SessionControl::AutoRepeat must reset after inject_window_input, got {after_seq:?}"
    );
    Ok(())
}

#[test]
fn double_and_triple_click_select_word_and_line_and_unfocused_hover_scroll_works() -> TestResult {
    let clock = ManualClock::new(20_000);
    let mut rt = MuxRuntime::new(
        clock,
        SceneRasterTarget::new()?,
        MockAudioBackend::default(),
    )?;
    rt.shell_mut()
        .terminal_mut()
        .feed_bytes(b"\x1b[2J\x1b[Halpha bravo_word charlie\r\n");
    let _ = rt.build_scene(1_440, 900, 2.0)?;
    let layout = compute_v16_layout(1_440, 900, rt.shell().right_panel().is_open);
    let pane = Rect::new(
        layout.terminal[0],
        layout.terminal[1],
        layout.terminal[2],
        layout.terminal[3],
    );
    let grid = rt.shell().terminal().grid_content_rect(pane);
    let word_pt = (
        grid.x
            + owo_mux::terminal_surface::TERM_PAD_X
            + (8.0 * owo_mux::terminal_surface::TERM_CELL_WIDTH),
        grid.y
            + owo_mux::terminal_surface::TERM_PAD_Y
            + (0.5 * owo_mux::terminal_surface::TERM_LINE_HEIGHT),
    );

    // Double-click (PointerDown + PointerClick count=2) selects the word `bravo_word`.
    let _ = rt.inject_window_input(
        &batch(vec![
            InjectEvent::PointerDown {
                x: word_pt.0,
                y: word_pt.1,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerClick {
                x: word_pt.0,
                y: word_pt.1,
                button: Some("left".into()),
                count: 2,
                target_id: None,
                meta: false,
            },
            InjectEvent::PointerUp {
                x: word_pt.0,
                y: word_pt.1,
                button: Some("left".into()),
            },
        ]),
        1_440,
        900,
        false,
    )?;
    let word = rt
        .shell()
        .terminal_copy_selection()
        .ok_or("double-click should select a word")?;
    assert_eq!(word.trim(), "bravo_word");

    // Triple-click (PointerDown + PointerClick count=3) selects the entire line.
    let _ = rt.inject_window_input(
        &batch(vec![
            InjectEvent::PointerDown {
                x: word_pt.0,
                y: word_pt.1,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerClick {
                x: word_pt.0,
                y: word_pt.1,
                button: Some("left".into()),
                count: 3,
                target_id: None,
                meta: false,
            },
            InjectEvent::PointerUp {
                x: word_pt.0,
                y: word_pt.1,
                button: Some("left".into()),
            },
        ]),
        1_440,
        900,
        false,
    )?;
    let line = rt
        .shell()
        .terminal_copy_selection()
        .ok_or("triple-click should select a line")?;
    assert!(
        line.contains("alpha") && line.contains("bravo_word") && line.contains("charlie"),
        "triple-click must select the whole line, got {line:?}"
    );

    // Seed scrollback and verify unfocused hover-scroll via `inject_window_scroll`.
    for i in 0..50 {
        let row = format!("scroll_row_{i:02}\r\n");
        rt.shell_mut().terminal_mut().feed_bytes(row.as_bytes());
    }
    assert!(rt.shell_mut().on_window_blur());
    assert!(!rt.shell().is_window_active());
    assert_eq!(rt.shell().terminal().with_vt(|vt| vt.scroll_offset()), 0);
    let _ = rt.inject_window_scroll(word_pt.0, word_pt.1, 0.0, 4.0, 1_440, 900)?;
    assert!(
        rt.shell().terminal().with_vt(|vt| vt.scroll_offset()) > 0,
        "hover-scroll over an unfocused window must scroll the hovered terminal viewport"
    );
    assert!(!rt.shell().is_window_active());

    // Sub-pixel trackpad inertia tails must NOT cause runaway scrolling in discrete Settings modal.
    assert!(rt.shell_mut().on_window_focus());
    rt.shell_mut().settings_mut().is_open = true;
    rt.shell_mut().settings_mut().set_scroll_offset(0);
    for _ in 0..10 {
        let _ = rt.inject_window_scroll(720.0, 450.0, 0.0, -0.005, 1_440, 900)?;
    }
    assert_eq!(
        rt.shell().settings().scroll_offset(),
        0,
        "10 sub-pixel trackpad tail events (total -0.05) must not slam Settings modal"
    );
    let _ = rt.inject_window_scroll(720.0, 450.0, 0.0, -1.0, 1_440, 900)?;
    assert_eq!(
        rt.shell().settings().scroll_offset(),
        1,
        "normal discrete scroll must still advance Settings modal by 1"
    );
    Ok(())
}

#[test]
fn cursor_kind_and_overlay_fingerprint_track_terminal_links_and_viewport() -> TestResult {
    let clock = ManualClock::new(30_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    shell
        .terminal_mut()
        .feed_bytes(b"\x1b[2J\x1b[Hvisit https://example.com/owo-mux now\r\n");
    let _ = shell.build_scene(1_440, 900, 2.0, 30_000)?;
    let layout = compute_v16_layout(1_440, 900, shell.right_panel().is_open);

    // Chrome (left rail) AND terminal bottom telemetry strip -> Arrow cursor.
    let chrome_pt = (layout.left_rail[0] + 20.0, layout.left_rail[1] + 20.0);
    assert_eq!(
        shell.cursor_kind_at(chrome_pt, (1_440, 900)),
        MuxCursorKind::Arrow
    );
    let telemetry_pt = (
        layout.terminal[0] + 40.0,
        layout.terminal[1] + layout.terminal[3] - 6.0,
    );
    assert_eq!(
        shell.cursor_kind_at(telemetry_pt, (1_440, 900)),
        MuxCursorKind::Arrow
    );

    // Empty terminal grid cell -> IBeam cursor.
    let pane = Rect::new(
        layout.terminal[0],
        layout.terminal[1],
        layout.terminal[2],
        layout.terminal[3],
    );
    let grid = shell.terminal().grid_content_rect(pane);
    let empty_term_pt = (grid.x + grid.width - 40.0, grid.y + grid.height - 40.0);
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerMove {
            x: empty_term_pt.0,
            y: empty_term_pt.1,
        }]),
        &clock,
        1_440,
        900,
    )?;
    assert_eq!(
        shell.cursor_kind_at(empty_term_pt, (1_440, 900)),
        MuxCursorKind::IBeam
    );
    let fp_before_link = shell.terminal_overlay_fingerprint();

    // Hover over the plain-text URL on row 0 -> overlay fingerprint changes & cursor becomes PointingHand.
    let link_x = grid.x
        + owo_mux::terminal_surface::TERM_PAD_X
        + (10.0 * owo_mux::terminal_surface::TERM_CELL_WIDTH);
    let link_y = grid.y
        + owo_mux::terminal_surface::TERM_PAD_Y
        + (0.5 * owo_mux::terminal_surface::TERM_LINE_HEIGHT);
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerMove {
            x: link_x,
            y: link_y,
        }]),
        &clock,
        1_440,
        900,
    )?;
    assert_ne!(
        shell.terminal_overlay_fingerprint(),
        fp_before_link,
        "hovering plain-text URL must change terminal_overlay_fingerprint for redraw wake"
    );
    assert_eq!(
        shell.cursor_kind_at((link_x, link_y), (1_440, 900)),
        MuxCursorKind::PointingHand
    );
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum ParityEntry {
    SettingsUi,
    Cli,
    Mcp,
}

fn run_option_as_alt_parity_trace(entry: ParityEntry, key: &str, root: &Path) -> TestResult<Value> {
    let socket = root.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(root))?;
    let _server = HubServer::bind(&socket, hub)?;

    let clock = ManualClock::new(40_000);
    let mut app = MuxRuntime::new(
        clock,
        SceneRasterTarget::new()?,
        MockAudioBackend::default(),
    )?;
    let host_wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&host_wakes);
    app.set_host_wake_callback(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    assert!(
        !app.left_option_as_alt(),
        "left_option_as_alt defaults false"
    );
    assert!(
        !app.right_option_as_alt(),
        "right_option_as_alt defaults false"
    );

    let rt = Arc::new(Mutex::new(app));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let runtime = Arc::clone(&rt);
        let path = socket.clone();
        let shutdown = Arc::clone(&stop);
        thread::spawn(move || run_owod_mux_loop(&path, runtime, shutdown))
    };

    let result = (|| -> TestResult<Value> {
        let mut observer = RpcClient::connect(&socket, CONTROL_LIMIT)?;
        until(|| {
            Ok(observer
                .dispatch_dynamic("mux", "status", Map::new(), None)
                .is_ok())
        })?;
        let wakes_before_write = host_wakes.load(Ordering::SeqCst);

        match entry {
            ParityEntry::SettingsUi => {
                let mut guard = rt.lock().map_err(|_| "Mux lock")?;
                // Route through real `BoringShell::inject_batch_in_viewport` Settings UI hit-testing.
                let _ = guard.inject_in_viewport(
                    &batch(vec![InjectEvent::KeyTap {
                        key: ",".into(),
                        modifiers: vec!["cmd".into()],
                        count: 1,
                    }]),
                    1_440,
                    900,
                )?;
                guard.shell_mut().settings_mut().set_search_query(key);
                let _ = guard.inject_in_viewport(
                    &batch(vec![InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some(format!("settings_toggle_{key}")),
                        meta: false,
                    }]),
                    1_440,
                    900,
                )?;
            }
            ParityEntry::Cli => {
                let mut cli = RpcClient::connect(&socket, CONTROL_LIMIT)?;
                let mut out = Vec::new();
                execute_config_cmd(&mut cli, "set", &[format!("{key}=true")], &mut out)?;
            }
            ParityEntry::Mcp => {
                let request = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "owo_config_set",
                        "arguments": {
                            "entries": [{"key": key, "value": true}]
                        }
                    }
                });
                let mut mcp = McpServer::new(RpcClient::connect(&socket, CONTROL_LIMIT)?);
                let mut bytes = Vec::new();
                mcp.serve_stdio(Cursor::new(format!("{request}\n")), &mut bytes)?;
                let lines = String::from_utf8(bytes)?;
                let replies = lines
                    .lines()
                    .map(serde_json::from_str::<Value>)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let response = replies
                    .iter()
                    .find(|r| r["id"] == 1)
                    .ok_or("missing MCP owo_config_set response")?;
                assert!(
                    response.get("error").is_none(),
                    "MCP owo_config_set failed: {response}"
                );
            }
        }

        // Converge both owod retained config AND live MuxRuntime state.
        until(|| {
            let cfg = observer.call_raw("config.get", Map::new())?;
            let persisted = cfg["config"][key] == json!(true);
            let guard = rt.lock().map_err(|_| "Mux lock")?;
            let live = if key == "mux.left_option_as_alt" {
                guard.left_option_as_alt()
            } else {
                guard.right_option_as_alt()
            };
            Ok(persisted && live)
        })?;

        // Remote CLI/MCP writes must wake a parked AppKit host via `host_wake`.
        if !matches!(entry, ParityEntry::SettingsUi) {
            assert!(
                host_wakes.load(Ordering::SeqCst) > wakes_before_write,
                "remote {entry:?} config write must invoke host_wake so parked AppKit repaints"
            );
        }

        // Verify no spurious Undo history pollution on remote config.get sync.
        let cfg_before_dup = observer.call_raw("config.get", Map::new())?;
        let rev_before_dup = cfg_before_dup["config_rev"].as_u64().unwrap_or(0);
        if matches!(entry, ParityEntry::Cli) {
            let mut cli = RpcClient::connect(&socket, CONTROL_LIMIT)?;
            let mut out = Vec::new();
            execute_config_cmd(&mut cli, "set", &[format!("{key}=true")], &mut out)?;
            let cfg_after_dup = observer.call_raw("config.get", Map::new())?;
            let rev_after_dup = cfg_after_dup["config_rev"].as_u64().unwrap_or(0);
            assert_eq!(
                rev_after_dup, rev_before_dup,
                "idempotent duplicate write must cost zero extra config revisions"
            );
        }

        let cfg = observer.call_raw("config.get", Map::new())?;
        let guard = rt.lock().map_err(|_| "Mux lock")?;
        let status = guard.status();
        Ok(json!({
            "key": key,
            "persisted": cfg["config"][key],
            "live_left": guard.left_option_as_alt(),
            "live_right": guard.right_option_as_alt(),
            "status_left": status["left_option_as_alt"],
            "status_right": status["right_option_as_alt"],
        }))
    })();

    stop.store(true, Ordering::Release);
    worker.join().map_err(|_| "Mux worker join failed")??;
    result
}

#[test]
fn option_as_alt_tier5_control_parity_across_settings_cli_and_mcp() -> TestResult {
    for (key_idx, (key, expected_left, expected_right)) in [
        ("mux.left_option_as_alt", true, false),
        ("mux.right_option_as_alt", false, true),
    ]
    .into_iter()
    .enumerate()
    {
        let mut traces = Vec::new();
        for (entry_idx, entry) in [ParityEntry::SettingsUi, ParityEntry::Cli, ParityEntry::Mcp]
            .into_iter()
            .enumerate()
        {
            let root = std::env::temp_dir()
                .join(format!("oa-{}-{key_idx}-{entry_idx}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::DirBuilder::new().mode(0o700).create(&root)?;
            let res = run_option_as_alt_parity_trace(entry, key, &root);
            let _ = fs::remove_dir_all(&root);
            let trace = res?;
            println!("{key} {entry:?} {trace}");
            traces.push(trace);
        }
        let expected = json!({
            "key": key,
            "persisted": true,
            "live_left": expected_left,
            "live_right": expected_right,
            "status_left": expected_left,
            "status_right": expected_right,
        });
        for trace in &traces {
            assert_eq!(trace, &expected);
        }
        // Negative divergence comparator sanity check (`spec/control-parity/README.md`).
        let mut mutated = traces.clone();
        mutated[0]["live_left"] = json!(!expected_left);
        assert!(
            !mutated.windows(2).all(|w| w[0] == w[1]),
            "parity comparator must detect synthetic divergence"
        );
    }
    println!(
        "{}",
        json!({
            "action": "config.set(mux.left_option_as_alt, mux.right_option_as_alt)",
            "entries": ["SettingsUi", "Cli", "Mcp"],
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}
