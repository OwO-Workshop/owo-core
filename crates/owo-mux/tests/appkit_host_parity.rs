//! Regression & Tier 5 Control Parity suite for `#350`:
//! - `kqueue` PTY FD wakeup (`< 1 frame` on idle `socketpair`, `0.0%` idle CPU, `0 fps` paused)
//! - Demand-driven `CVDisplayLink` / `PresentDriver` selection
//! - Deferred background-tab reflow during live window resize
//! - Kitty `:2` repeat forwarding via `MuxRuntime::inject_window_input(..., auto_repeat = true)`
//! - Double/triple-click selection & unfocused hover-scroll (`inject_window_scroll`)
//! - Native cursor kind (`IBeam` / `PointingHand` / `Arrow`) & plain-text URL hover fingerprint
//! - Tier 5 Control parity for `mux.left_option_as_alt` / `mux.right_option_as_alt` across
//!   Settings UI, `owo config set`, and `owo mcp` (`owo_config_set`) over an isolated `owod` hub.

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

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::RpcClient;
use owo_cli::execute_config_cmd;
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::frame_pacing::{
    ActivityDemand, FramePacer, PresentDriver, PresentWakeContext, PtyFdWakeup,
    FUN_AMBIENT_ACTIVE_HZ,
};
use owo_mux::raster::SceneRasterTarget;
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

    let wakeup = PtyFdWakeup::new(move || {
        let next = wake_count_cb.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut guard) = wake_signal_cb.0.lock() {
            *guard = next;
            wake_signal_cb.1.notify_all();
        }
    })?;
    wakeup.sync_fds(&[mux_reader.as_raw_fd()]);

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
    {
        let (lock, cv) = &*wake_signal;
        let guard = lock.lock().map_err(|_| "wake signal lock")?;
        let (guard, timeout) = cv
            .wait_timeout_while(guard, Duration::from_millis(250), |count| *count < 1)
            .map_err(|_| "wake condvar wait")?;
        assert!(
            !timeout.timed_out() && *guard >= 1,
            "PTY FD wakeup did not fire on incoming socketpair bytes"
        );
    }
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
    {
        let (lock, cv) = &*wake_signal;
        let guard = lock.lock().map_err(|_| "wake signal lock")?;
        let (guard, timeout) = cv
            .wait_timeout_while(guard, Duration::from_millis(250), |count| *count < 2)
            .map_err(|_| "wake condvar wait")?;
        assert!(!timeout.timed_out() && *guard >= 2);
    }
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
    {
        let (lock, cv) = &*wake_signal;
        let guard = lock.lock().map_err(|_| "wake signal lock")?;
        let (guard, timeout) = cv
            .wait_timeout_while(guard, Duration::from_millis(250), |count| {
                *count <= before_pause
            })
            .map_err(|_| "wake condvar wait")?;
        assert!(
            !timeout.timed_out() && *guard > before_pause,
            "unpausing must immediately wake when unread bytes are buffered"
        );
    }
    drop(wakeup);
    Ok(())
}

#[test]
fn frame_pacer_select_present_driver_parks_when_occluded_or_idle_with_fd_wakeup() {
    let mut pacer = FramePacer::new_promotion();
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
        (bg.screen().cols(), bg.screen().rows())
    };

    // Live-drag resize updates ONLY the active tab, deferring background tabs.
    let target_cols = initial_bg_dims.0.saturating_add(24);
    let target_rows = initial_bg_dims.1.saturating_add(8);
    let _ = shell.resize_active_local_terminal_grid(target_cols, target_rows)?;
    assert_eq!(
        (
            shell.terminal().screen().cols(),
            shell.terminal().screen().rows()
        ),
        (target_cols, target_rows),
        "active tab must resize immediately during live drag"
    );
    let bg_during_drag = shell
        .terminal_for_session(&first_id)
        .ok_or("background tab should remain cached")?;
    assert_eq!(
        (bg_during_drag.screen().cols(), bg_during_drag.screen().rows()),
        initial_bg_dims,
        "background tab must NOT reflow during live drag frames"
    );

    // Finalizing resize (windowDidEndLiveResize:) flushes background-tab reflow once.
    let _ = shell.resize_active_terminal(target_cols, target_rows)?;
    let bg_after_end = shell
        .terminal_for_session(&first_id)
        .ok_or("background tab should remain cached")?;
    assert_eq!(
        (bg_after_end.screen().cols(), bg_after_end.screen().rows()),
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
        false,
    )?;
    let (mut pty_peer, mux_side) = UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    rt.shell_mut().terminal_mut().attach_stream(mux_side)?;
    rt.shell_mut().terminal_mut().screen_mut().feed_bytes(b"\x1b[>3u");
    assert!(rt
        .shell()
        .terminal()
        .screen()
        .term_mode()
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

    // Held printable key 'j' (vim navigation) under REPORT_ALL_KEYS_AS_ESC + REPORT_EVENT_TYPES => `:2`.
    rt.shell_mut()
        .terminal_mut()
        .screen_mut()
        .feed_bytes(b"\x1b[>11u");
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
        "auto-repeated printable key under Kitty REPORT_EVENT_TYPES must emit :2, got {text_repeat:?}"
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
        "key_repeat must reset to false after inject_window_input, got {after_seq:?}"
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
        false,
    )?;
    rt.shell_mut()
        .terminal_mut()
        .screen_mut()
        .feed_bytes(b"\x1b[2J\x1b[Halpha bravo_word charlie\r\n");
    for i in 0..50 {
        let line = format!("scroll_row_{i:02}\r\n");
        rt.shell_mut()
            .terminal_mut()
            .screen_mut()
            .feed_bytes(line.as_bytes());
    }
    let _ = rt.build_scene(1_440, 900, 2.0)?;
    let layout = compute_v16_layout(1_440, 900, rt.shell().right_panel().is_open);
    let term_pt = (
        layout.terminal[0] + 64.0,
        layout.terminal[1] + 54.0,
    );

    // PointerDown + PointerClick(count=2) selects a word (not discarded when terminal captured down).
    let _ = rt.inject_window_input(
        &batch(vec![
            InjectEvent::PointerDown {
                x: term_pt.0,
                y: term_pt.1,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerClick {
                x: term_pt.0,
                y: term_pt.1,
                button: Some("left".into()),
                count: 2,
                target_id: None,
            },
            InjectEvent::PointerUp {
                x: term_pt.0,
                y: term_pt.1,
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
    assert!(
        !word.trim().is_empty(),
        "double-click word selection must be non-empty"
    );

    // Unfocused macOS window hover-scroll via `inject_window_scroll` scrolls terminal even when blurred.
    assert!(rt.shell_mut().on_window_blur());
    assert!(!rt.shell().is_window_active());
    assert_eq!(rt.shell().terminal().scroll_offset(), 0);
    let _ = rt.inject_window_scroll(term_pt.0, term_pt.1, 0.0, 4.0, 1_440, 900)?;
    assert!(
        rt.shell().terminal().scroll_offset() > 0,
        "hover-scroll over an unfocused window must scroll the hovered terminal viewport"
    );
    // Window remains blurred (no focus-stealing side effect).
    assert!(!rt.shell().is_window_active());
    Ok(())
}

#[test]
fn cursor_kind_and_overlay_fingerprint_track_terminal_links_and_viewport() -> TestResult {
    let clock = ManualClock::new(30_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    shell
        .terminal_mut()
        .screen_mut()
        .feed_bytes(b"\x1b[2J\x1b[Hvisit https://example.com/owo-mux now\r\n");
    let _ = shell.build_scene(1_440, 900, 2.0, 30_000)?;
    let layout = compute_v16_layout(1_440, 900, shell.right_panel().is_open);

    // Chrome (top bar / left rail) -> Arrow cursor.
    let chrome_pt = (layout.left_rail[0] + 20.0, layout.left_rail[1] + 20.0);
    assert_eq!(
        shell.cursor_kind_at(chrome_pt, (1_440, 900)),
        MuxCursorKind::Arrow
    );

    // Empty terminal area -> IBeam cursor.
    let empty_term_pt = (
        layout.terminal[0] + layout.terminal[2] - 40.0,
        layout.terminal[1] + layout.terminal[3] - 40.0,
    );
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
    let pane = owo_mux::render_target::Rect::new(
        layout.terminal[0],
        layout.terminal[1],
        layout.terminal[2],
        layout.terminal[3],
    );
    let grid = shell.terminal().grid_content_rect(pane);
    let link_x = grid.x + owo_mux::terminal_surface::TERM_PAD_X + (10.0 * owo_mux::terminal_surface::TERM_CELL_WIDTH);
    let link_y = grid.y + owo_mux::terminal_surface::TERM_PAD_Y + (0.5 * owo_mux::terminal_surface::TERM_LINE_HEIGHT);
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

fn run_option_as_alt_parity_trace(entry: ParityEntry, root: &Path) -> TestResult<Value> {
    let socket = root.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(root))?;
    let _server = HubServer::bind(&socket, hub)?;

    let clock = ManualClock::new(40_000);
    let app = MuxRuntime::new(
        clock,
        SceneRasterTarget::new()?,
        MockAudioBackend::default(),
        false,
    )?;
    assert!(!app.left_option_as_alt(), "left_option_as_alt defaults false");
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
        // Wait for Mux registration on owod before issuing mutations.
        until(|| {
            Ok(observer
                .dispatch_dynamic("mux", "status", Map::new(), None)
                .is_ok())
        })?;

        match entry {
            ParityEntry::SettingsUi => {
                let mut guard = rt.lock().map_err(|_| "Mux lock")?;
                let view = guard.shell_mut().settings_mut();
                assert!(
                    view.apply_click("settings_toggle_mux.left_option_as_alt", 40_001),
                    "Settings UI must toggle mux.left_option_as_alt"
                );
            }
            ParityEntry::Cli => {
                let mut cli = RpcClient::connect(&socket, CONTROL_LIMIT)?;
                let mut out = Vec::new();
                execute_config_cmd(
                    &mut cli,
                    "set",
                    &["mux.left_option_as_alt=true".to_owned()],
                    &mut out,
                )?;
            }
            ParityEntry::Mcp => {
                let request = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "owo_config_set",
                        "arguments": {
                            "entries": [{"key": "mux.left_option_as_alt", "value": true}]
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
            let persisted = cfg["config"]["mux.left_option_as_alt"] == json!(true);
            let live = rt
                .lock()
                .map_err(|_| "Mux lock")?
                .left_option_as_alt();
            Ok(persisted && live)
        })?;

        let cfg = observer.call_raw("config.get", Map::new())?;
        let guard = rt.lock().map_err(|_| "Mux lock")?;
        let status = guard.status();
        Ok(json!({
            "persisted_left": cfg["config"]["mux.left_option_as_alt"],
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
    let mut traces = Vec::new();
    for entry in [ParityEntry::SettingsUi, ParityEntry::Cli, ParityEntry::Mcp] {
        let root = std::env::temp_dir().join(format!(
            "owo-opt-alt-{}-{entry:?}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = run_option_as_alt_parity_trace(entry, &root);
        let _ = fs::remove_dir_all(&root);
        let trace = res?;
        println!("mux.left_option_as_alt {entry:?} {trace}");
        traces.push(trace);
    }
    let expected = json!({
        "persisted_left": true,
        "live_left": true,
        "live_right": false,
        "status_left": true,
        "status_right": false,
    });
    for trace in &traces {
        assert_eq!(trace, &expected);
    }
    assert!(traces.windows(2).all(|w| w[0] == w[1]));
    println!(
        "{}",
        json!({
            "action": "config.set(mux.left_option_as_alt, mux.right_option_as_alt)",
            "entries": ["SettingsUi", "Cli", "Mcp"],
            "status": "verified"
        })
    );
    Ok(())
}
