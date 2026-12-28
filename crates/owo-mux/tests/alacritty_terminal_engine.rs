use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use owo_ctl::agent_profile::AgentActivitySignal;
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::clock::ManualClock;
use owo_mux::left_rail::SessionLinkState;
use owo_mux::palette::{DEFAULT_BIOME, PaletteRegistry};
use owo_mux::pty_transport::{PTY_MAX_POLL_READ_BYTES, PtyTransport};
use owo_mux::render_target::{Rect, RenderScene};
use owo_mux::shell::{BoringShell, PtyShellAction};
use owo_mux::terminal_input::{
    TerminalKey, TerminalKeyEventKind, TerminalModifiers, encode_key_event,
};
use owo_mux::terminal_vt::{UnderlineStyle, VtDamage};
use owo_mux::terminal_workspace::{Rgb, TerminalColor, TerminalSession};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        events,
        surface: Some("mux".into()),
        extra: Default::default(),
    }
}

fn read_available(peer: &mut UnixStream) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match peer.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) => return Err(Box::new(err)),
        }
    }
    Ok(out)
}

#[test]
fn terminal_query_replies_dsr_da1_da2_kitty_and_osc10_11_auto_flush() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(DEFAULT_BIOME);

    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    let mut term = TerminalSession::new_empty("query-test", 80, 24)?;
    term.with_vt_mut(|vt| vt.set_palette(owo_mux::terminal_vt::vt_palette_from_theme(&theme)));
    term.attach_stream_with_decoder(
        mux_stream,
        owo_mux::terminal_workspace::ReplayFrameDecoder::Live,
    )?;

    // Move cursor to 1-based row 5, col 10 then ask DSR (CSI 6 n), DSR status (CSI 5 n),
    // DA1 (CSI c), DA2 (CSI > c), Kitty keyboard query (CSI ? u), and OSC 10/11 color queries.
    peer.write_all(b"\x1b[5;10H\x1b[6n\x1b[5n\x1b[c\x1b[>c\x1b[?u\x1b]10;?\x07\x1b]11;?\x1b\\")?;
    let read = term.poll_output()?;
    assert!(read > 0);

    let replies = String::from_utf8(read_available(&mut peer)?)?;
    assert!(
        replies.contains("\x1b[5;10R"),
        "expected DSR cursor position reply \\x1b[5;10R, got {replies:?}"
    );
    assert!(
        replies.contains("\x1b[0n"),
        "expected DSR status OK reply \\x1b[0n, got {replies:?}"
    );
    assert!(
        replies.contains("\x1b[?62;"),
        "expected Ghostty VT220 DA1 reply \\x1b[?62;..., got {replies:?}"
    );
    assert!(
        replies.contains("\x1b[>1;"),
        "expected Ghostty VT220 DA2 reply \\x1b[>1;..., got {replies:?}"
    );
    assert!(
        replies.contains("\x1b[?0u"),
        "expected Kitty keyboard mode query reply \\x1b[?0u, got {replies:?}"
    );

    let expected_fg = format!(
        "\x1b]10;rgb:{0:02x}{0:02x}/{1:02x}{1:02x}/{2:02x}{2:02x}",
        theme.tokens.text.r, theme.tokens.text.g, theme.tokens.text.b
    );
    let expected_bg = format!(
        "\x1b]11;rgb:{0:02x}{0:02x}/{1:02x}{1:02x}/{2:02x}{2:02x}",
        theme.tokens.term_bg.r, theme.tokens.term_bg.g, theme.tokens.term_bg.b
    );
    assert!(
        replies.contains(&expected_fg),
        "expected OSC 10 active palette fg {expected_fg:?}, got {replies:?}"
    );
    assert!(
        replies.contains(&expected_bg),
        "expected OSC 11 active palette bg {expected_bg:?}, got {replies:?}"
    );
    Ok(())
}

#[test]
fn synchronized_output_2026_buffers_atomically_and_has_timeout_safety() -> TestResult {
    let mut screen = TerminalSession::new_empty("vt", 40, 6)?;
    screen.feed_bytes(b"BEFORE");
    assert_eq!(
        screen.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("BEFORE")
    );

    // Begin Synchronized Update (?2026h): partial frame must NOT mutate visible grid yet.
    screen.feed_bytes(b"\x1b[?2026h\x1b[2J\x1b[HPARTIAL");
    assert!(screen.with_vt(|vt| vt.is_synchronized_update_active()));
    assert_eq!(
        screen.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("BEFORE"),
        "grid must hold pre-BSU atomic snapshot while ?2026h is active"
    );

    // End Synchronized Update (?2026l): entire update commits atomically.
    screen.feed_bytes(b"_DONE\x1b[?2026l");
    assert!(!screen.with_vt(|vt| vt.is_synchronized_update_active()));
    assert_eq!(
        screen.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("PARTIAL_DONE")
    );

    // Misbehaving app leaves ?2026h open: safety timeout unfreezes the grid.
    screen.feed_bytes(b"\x1b[?2026h\x1b[2J\x1b[HSTUCK");
    assert!(screen.with_vt(|vt| vt.is_synchronized_update_active()));
    assert_eq!(
        screen.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("PARTIAL_DONE")
    );
    std::thread::sleep(Duration::from_millis(170));
    assert!(
        screen
            .surface_mut()
            .flush_expired_sync_update(&mut Vec::new())
    );
    assert!(!screen.with_vt(|vt| vt.is_synchronized_update_active()));
    assert_eq!(
        screen.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("STUCK")
    );
    Ok(())
}

#[test]
fn vt_features_charset_bce_colon_sgr_dim_strikethrough_cursor_shapes_and_reflow() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(DEFAULT_BIOME);
    let mut term = TerminalSession::new_empty("vt-features", 40, 8)?;

    // ESC ( B charset designation, DCS, and APC must NEVER leak literal text onto the grid.
    term.feed_bytes(b"\x1b(Bhello\x1bP1+q544e\x1b\\\x1b_Gignored\x1b\\ world");
    assert_eq!(
        term.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("hello world")
    );

    // BCE (Background Color Erase): red bg (41) + clear line (CSI K) fills erased cells with red bg.
    term.feed_bytes(b"\r\n\x1b[41mA\x1b[K\x1b[0m");
    let row1 = term.viewport_row_cells(1).ok_or("missing row 1")?;
    assert_eq!(row1[0].ch, 'A');
    assert_eq!(row1[0].bg, Some(TerminalColor::Indexed(1)));
    assert_eq!(
        row1[5].bg,
        Some(TerminalColor::Indexed(1)),
        "BCE must fill erased cells with active background color"
    );

    // Colon SGR truecolor (38:2::R:G:B), dim (SGR 2), italic (SGR 3), strikethrough (SGR 9),
    // and DECSCUSR beam cursor (CSI 6 SP q).
    term.feed_bytes(b"\r\n\x1b[2;3;9;38:2::12:34:56mstyled\x1b[0m\x1b[6 q");
    let row2 = term.viewport_row_cells(2).ok_or("missing row 2")?;
    assert_eq!(row2[0].fg, Some(TerminalColor::Rgb(Rgb::new(12, 34, 56))));
    assert!(row2[0].dim);
    assert!(row2[0].italic);
    assert!(row2[0].strikethrough);

    let mut scene = RenderScene::new(
        1_440,
        900,
        1.0,
        theme.tokens.bg,
        theme.skin.clone(),
        theme.chrome_style,
    );
    let mut hits = Vec::new();
    term.append_terminal_scene_with_options(
        Rect::new(304.0, 68.0, 784.0, 820.0),
        &theme,
        owo_mux::terminal_workspace::TerminalRenderOptions {
            viewport_focused: true,
            cursor_blink_visible: true,
            empty_placeholder: None,
        },
        &mut scene,
        &mut hits,
    );
    let styled_run = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_2_0")
        .ok_or("missing styled cell_grid run")?;
    let cg = styled_run
        .cell_grid_style()
        .ok_or("terminal run must use CellGridStyle")?;
    assert!(cg.dim && cg.italic && cg.strikethrough);

    let beam_cursor = scene
        .quads
        .iter()
        .find(|q| q.id == "terminal_cursor")
        .ok_or("missing beam cursor quad")?;
    assert!(
        (beam_cursor.width - 2.0).abs() < 0.01,
        "DECSCUSR beam cursor must render 2px wide bar, got width={}",
        beam_cursor.width
    );

    // Resize reflow: 30-char line wrapped at 15 cols reflows back onto 1 line when widened to 40 cols.
    let mut reflow = TerminalSession::new_empty("vt", 15, 6)?;
    reflow.feed_bytes(b"0123456789abcdefghij0123456789");
    assert_eq!(
        reflow.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("0123456789abcde")
    );
    assert_eq!(
        reflow.with_vt(|vt| vt.line_text(1)).as_deref(),
        Some("fghij0123456789")
    );
    reflow.resize(40, 6)?;
    assert_eq!(
        reflow.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("0123456789abcdefghij0123456789")
    );
    Ok(())
}

#[test]
fn large_bracketed_paste_never_truncates_under_wouldblock() -> TestResult {
    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    let mut term = TerminalSession::new_empty("large-paste", 80, 24)?;
    term.attach_stream_with_decoder(
        mux_stream,
        owo_mux::terminal_workspace::ReplayFrameDecoder::Live,
    )?;
    term.feed_bytes(b"\x1b[?2004h");
    assert!(
        term.with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::BRACKETED_PASTE)
    );

    // >256 KiB payload exceeds macOS AF_UNIX default socket buffer (~8-64 KiB), guaranteeing WouldBlock.
    let payload_body = "x".repeat(300 * 1024);
    let expected = format!("\x1b[200~{payload_body}\x1b[201~");
    let accepted = term.send_paste(&payload_body)?;
    assert_eq!(accepted, expected.len());
    assert!(
        term.pending_outbound_len() > 0,
        "expected outbound queue to hold unwritten remainder under WouldBlock"
    );

    // Interleave peer reads with `poll_output()` until outbound queue drains completely.
    let mut received = Vec::with_capacity(expected.len());
    for _ in 0..2000 {
        received.extend_from_slice(&read_available(&mut peer)?);
        let _ = term.poll_output()?;
        if received.len() >= expected.len() && term.pending_outbound_len() == 0 {
            break;
        }
    }
    received.extend_from_slice(&read_available(&mut peer)?);
    assert_eq!(term.pending_outbound_len(), 0);
    assert_eq!(received.len(), expected.len());
    assert!(
        received.starts_with(b"\x1b[200~"),
        "missing bracketed paste start marker"
    );
    assert!(
        received.ends_with(b"\x1b[201~"),
        "missing bracketed paste end marker \\x1b[201~ — paste was truncated!"
    );
    assert_eq!(received, expected.as_bytes());
    Ok(())
}

#[test]
fn shell_keyboard_focus_mouse_osc52_and_background_resize_sync() -> TestResult {
    let clock = ManualClock::new(100);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(mux_stream)?;

    // 1. Legacy Shift+Enter, Opt+Enter, Shift+Tab, Opt+Backspace, Ctrl+Space, F1..F12, Insert.
    let key_cases: &[(&str, &[&str], &[u8])] = &[
        ("Enter", &["shift"], b"\x1b\r"),
        ("Enter", &["alt"], b"\x1b\r"),
        ("Tab", &["shift"], b"\x1b[Z"),
        ("Backspace", &["alt"], b"\x1b\x7f"),
        ("space", &["ctrl"], b"\x00"),
        ("[", &["ctrl"], b"\x1b"),
        ("\\", &["ctrl"], b"\x1c"),
        ("]", &["ctrl"], b"\x1d"),
        ("^", &["ctrl"], b"\x1e"),
        ("_", &["ctrl"], b"\x1f"),
        ("b", &["alt"], b"\x1bb"),
        ("ArrowLeft", &["alt"], b"\x1b[1;3D"),
        ("ArrowRight", &["ctrl"], b"\x1b[1;5C"),
        ("F1", &[], b"\x1bOP"),
        ("F5", &[], b"\x1b[15~"),
        ("F12", &[], b"\x1b[24~"),
        ("Insert", &[], b"\x1b[2~"),
    ];
    for (key, mods, expected) in key_cases {
        shell.inject_batch(
            &batch(vec![InjectEvent::KeyTap {
                key: (*key).to_owned(),
                modifiers: mods.iter().map(|s| (*s).to_owned()).collect(),
                count: 1,
            }]),
            &clock,
        )?;
        let got = read_available(&mut peer)?;
        assert_eq!(
            got.as_slice(),
            *expected,
            "key={key} mods={mods:?}: expected {expected:?}, got {got:?}"
        );
    }

    // 2. DECCKM (?1h) switches arrows and Home/End to SS3; alt screen forwards PageUp/PageDown.
    shell.terminal_mut().feed_bytes(b"\x1b[?1h\x1b[?1049h");
    for (key, expected) in [
        ("ArrowUp", b"\x1bOA".as_slice()),
        ("Home", b"\x1bOH".as_slice()),
        ("End", b"\x1bOF".as_slice()),
        ("PageUp", b"\x1b[5~".as_slice()),
        ("PageDown", b"\x1b[6~".as_slice()),
    ] {
        shell.inject_batch(
            &batch(vec![InjectEvent::KeyTap {
                key: key.to_owned(),
                modifiers: Vec::new(),
                count: 1,
            }]),
            &clock,
        )?;
        assert_eq!(read_available(&mut peer)?, expected, "key={key}");
    }

    // 3. Kitty keyboard protocol (CSI > 1 u): Shift+Enter -> CSI 13;2u, Escape -> CSI 27u.
    shell.terminal_mut().feed_bytes(b"\x1b[>1u");
    shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "Enter".into(),
            modifiers: vec!["shift".into()],
            count: 1,
        }]),
        &clock,
    )?;
    assert_eq!(read_available(&mut peer)?, b"\x1b[13;2u");
    shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "Escape".into(),
            modifiers: Vec::new(),
            count: 1,
        }]),
        &clock,
    )?;
    assert_eq!(read_available(&mut peer)?, b"\x1b[27u");

    // 4. Focus reporting (?1004h): blur -> CSI O, focus -> CSI I.
    shell.terminal_mut().feed_bytes(b"\x1b[?1004h");
    let _ = shell.on_window_blur();
    assert_eq!(read_available(&mut peer)?, b"\x1b[O");
    let _ = shell.on_window_focus();
    assert_eq!(read_available(&mut peer)?, b"\x1b[I");

    // 5. Mouse reporting (?1002h drag + ?1003h hover + ?1006h SGR + right/middle buttons + Ctrl mod).
    shell.terminal_mut().feed_bytes(b"\x1b[?1003;1006h");
    let (_, rects) = shell.build_scene(1440, 900, 1.0, 0)?;
    let vp = rects
        .iter()
        .find(|r| r.id == "terminal_viewport")
        .ok_or("missing terminal_viewport")?;
    let x0 = vp.x + 24.0;
    let y0 = vp.y + 24.0;
    let x1 = x0 + 24.0;
    shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerMove { x: x0, y: y0 },
            InjectEvent::PointerDown {
                x: x0,
                y: y0,
                button: Some("right".into()),
                target_id: None,
            },
            InjectEvent::PointerMove { x: x1, y: y0 },
            InjectEvent::PointerUp {
                x: x1,
                y: y0,
                button: Some("right".into()),
            },
        ]),
        &clock,
    )?;
    let mouse_wire = String::from_utf8(read_available(&mut peer)?)?;
    assert!(
        mouse_wire.contains("\x1b[<35;"),
        "expected ?1003 hover report (cb=35), got {mouse_wire:?}"
    );
    assert!(
        mouse_wire.contains("\x1b[<2;"),
        "expected right button press (cb=2), got {mouse_wire:?}"
    );
    assert!(
        mouse_wire.contains("\x1b[<34;"),
        "expected right button drag motion (cb=34), got {mouse_wire:?}"
    );
    assert!(
        mouse_wire.ends_with('m'),
        "expected SGR release suffix 'm', got {mouse_wire:?}"
    );

    // 6. OSC 52 clipboard store surfaces via `poll_active_terminal` + `take_pending_clipboard_copy`.
    peer.write_all(b"\x1b]52;c;aGVsbG8tb3NjNTI=\x07")?;
    let _ = shell.poll_active_terminal()?;
    assert_eq!(
        shell.take_pending_clipboard_copy().as_deref(),
        Some("hello-osc52")
    );

    // 7. Background PTY resize sync on session switch.
    let sessions: Vec<String> = shell
        .left_rail()
        .sessions()
        .iter()
        .map(|s| s.id.clone())
        .collect();
    if sessions.len() >= 2 {
        let s2 = sessions[1].clone();
        let (s2_mux, _s2_peer) = UnixStream::pair()?;
        shell.attach_pty_stream_for_session(&s2, s2_mux)?;
        let _ = shell.take_pty_actions();
        let _ = shell.resize_active_terminal(100, 30)?;
        let _ = shell.take_pty_actions();
        assert_eq!(shell.cycle_session(1).as_deref(), Some(s2.as_str()));
        let actions = shell.take_pty_actions();
        assert!(
            actions.iter().any(|a| matches!(
                a,
                PtyShellAction::ResizeSession {
                    session_id,
                    cols: 100,
                    rows: 30
                } if *session_id == s2
            )),
            "switching to background session must emit ResizeSession to sync TIOCSWINSZ, got {actions:?}"
        );
    }

    Ok(())
}

#[test]
fn keyup_preserves_held_modifiers_emits_kitty_release_and_modal_blocks_ctrl() -> TestResult {
    let clock = ManualClock::new(100);
    let mut shell = BoringShell::default();
    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(mux_stream)?;

    // Enable Kitty DISAMBIGUATE_ESC_CODES (1) + REPORT_EVENT_TYPES (2) + REPORT_ALL_KEYS_AS_ESC (8) = flags 11.
    shell.terminal_mut().feed_bytes(b"\x1b[>11u");

    // Hold Shift, press + release 'a', verify Shift remains held after KeyUp('a'), then release Shift.
    shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "Shift".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::KeyUp {
                key: "a".into(),
                modifiers: Vec::new(),
            },
        ]),
        &clock,
    )?;
    assert!(
        shell.shift_held(),
        "KeyUp('a') must NOT clear held Shift modifier"
    );
    let wire = String::from_utf8(read_available(&mut peer)?)?;
    assert!(
        wire.contains("\x1b[97;2:3u"),
        "expected Kitty REPORT_EVENT_TYPES Shift+'a' release (\\x1b[97;2:3u), got {wire:?}"
    );
    shell.inject_batch(
        &batch(vec![InjectEvent::KeyUp {
            key: "Shift".into(),
            modifiers: Vec::new(),
        }]),
        &clock,
    )?;
    assert!(!shell.shift_held(), "KeyUp('Shift') must clear held Shift");

    // Open Command Palette overlay via Cmd+K, then send Ctrl+C: must NOT leak 0x03 to the PTY.
    shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::KeyTap {
                key: "c".into(),
                modifiers: vec!["ctrl".into()],
                count: 1,
            },
        ]),
        &clock,
    )?;
    assert_eq!(
        read_available(&mut peer)?,
        Vec::<u8>::new(),
        "Ctrl+C while Command Palette modal is open must NOT leak to PTY"
    );
    Ok(())
}

#[test]
fn synchronized_output_timeout_in_poll_output_marks_dirty() -> TestResult {
    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    let mut term = TerminalSession::new_empty("sync-timeout-test", 40, 6)?;
    term.attach_stream_with_decoder(
        mux_stream,
        owo_mux::terminal_workspace::ReplayFrameDecoder::Live,
    )?;

    peer.write_all(b"\x1b[?2026h\x1b[2J\x1b[HAFTER_TIMEOUT")?;
    assert!(term.poll_output()? > 0);
    assert!(term.with_vt(|vt| vt.is_synchronized_update_active()));
    assert_eq!(term.with_vt(|vt| vt.line_text(0)).as_deref(), Some(""));

    // Wait past the 150ms safety timeout and poll with zero new socket bytes.
    std::thread::sleep(Duration::from_millis(170));
    let dirty_bytes = term.poll_output()?;
    assert!(
        dirty_bytes > 0,
        "expired ?2026h safety flush in poll_output must return >0 so UI repaints"
    );
    assert!(!term.with_vt(|vt| vt.is_synchronized_update_active()));
    assert_eq!(
        term.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("AFTER_TIMEOUT")
    );
    Ok(())
}

#[test]
fn passive_osc_hooks_title_cwd_agent_signal_and_osc8_past_1024_links() -> TestResult {
    let mut screen = TerminalSession::new_empty("vt", 80, 12)?;
    screen.feed_bytes(
        b"\x1b]2;owo-pane-title\x07\x1b]7;file://localhost/tmp/owo-cwd\x07\x1b]21337;status=working\x07",
    );
    assert_eq!(screen.surface().title(), Some("owo-pane-title"));
    assert_eq!(screen.surface().cwd(), Some("/tmp/owo-cwd"));
    assert_eq!(
        screen.with_vt(|vt| vt.osc_agent_signal()),
        Some(AgentActivitySignal::Busy)
    );

    screen.feed_bytes(b"\x1b]7501;state=idle\x07");
    assert_eq!(
        screen.with_vt(|vt| vt.osc_agent_signal()),
        Some(AgentActivitySignal::IdlePrompt)
    );

    // Emit 1,100 distinct OSC-8 hyperlinks (> 1,024 legacy cap) scrolling earlier ones off.
    for i in 0..1_100usize {
        let seq = format!("\x1b]8;;https://example.com/link-{i}\x07L{i}\x1b]8;;\x07\r\n");
        screen.feed_bytes(seq.as_bytes());
    }
    let last_row = screen
        .with_vt(|vt| {
            let cur = vt.cursor();
            (cur.row, cur.col)
        })
        .0
        .saturating_sub(1);
    assert_eq!(
        screen
            .with_vt(|vt| {
                let abs = vt.total_row_count().saturating_sub(usize::from(vt.rows()))
                    + usize::from(last_row);
                vt.hyperlink_at_abs(abs, 0).map(|h| h.uri)
            })
            .as_deref(),
        Some("https://example.com/link-1099"),
        "OSC-8 hyperlink resolution must not saturate after 1,024 historical links"
    );
    Ok(())
}

#[test]
fn wide_char_block_cursor_hidden_wide_and_visible_lines_alignment() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(DEFAULT_BIOME);
    let mut term = TerminalSession::new_empty("wide-cursor", 40, 6)?;
    // Row 0: wide '你' + 'a'; Row 1: hidden wide '你' + visible 'a'; Row 2: "界界x".
    // Put solid block cursor back on (0, 0) over '你'.
    term.feed_bytes("你a\r\n\x1b[8m你\x1b[28ma\r\n界界x\x1b[1;1H".as_bytes());

    let visible = term.with_vt(|vt| vt.visible_lines());
    assert_eq!(
        visible.get(2).map(String::as_str),
        Some("界界x"),
        "visible_lines must not truncate trailing ASCII after wide chars"
    );

    let mut scene = RenderScene::new(
        1_440,
        900,
        1.0,
        theme.tokens.bg,
        theme.skin.clone(),
        theme.chrome_style,
    );
    let mut hits = Vec::new();
    term.append_terminal_scene_with_options(
        Rect::new(304.0, 68.0, 784.0, 820.0),
        &theme,
        owo_mux::terminal_workspace::TerminalRenderOptions {
            viewport_focused: true,
            cursor_blink_visible: true,
            empty_placeholder: None,
        },
        &mut scene,
        &mut hits,
    );

    let row0_wide = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_0_0")
        .ok_or("missing row 0 wide run")?;
    let cell_w = f64::from(
        row0_wide
            .cell_grid_style()
            .ok_or("expected CellGridStyle")?
            .cell_advance(),
    );
    let cursor = scene
        .quads
        .iter()
        .find(|q| q.id == "terminal_cursor")
        .ok_or("missing terminal_cursor quad")?;
    assert!(
        cursor.width >= cell_w * 1.8,
        "block cursor on wide glyph must span 2 cells (cursor.width={}, cell_w={})",
        cursor.width,
        cell_w
    );

    let row0_wide_spans: Vec<_> = row0_wide
        .iter_cell_grid_spans()
        .ok_or("expected VT-authoritative CellGridSpans on wide glyph run")?
        .collect();
    assert_eq!(row0_wide_spans.len(), 1);
    assert_eq!(
        (row0_wide_spans[0].0.col, row0_wide_spans[0].0.width),
        (0, 2)
    );

    let row0_a = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_0_2")
        .ok_or("row 0 trailing 'a' must start at col 2 (term_run_0_2), not shift left")?;
    assert_eq!(row0_a.display_text(), "a");
    assert!(
        (row0_a.x - (row0_wide.x + cell_w * 2.0)).abs() < 0.5,
        "row 0 'a' must align at col 2"
    );

    // Row 1: hidden wide glyph occupies 2 cells, so 'a' aligns at col 2 via authoritative CellGridSpan.
    let row1_run = scene
        .texts
        .iter()
        .find(|t| t.id.starts_with("term_run_1_") && t.display_text().contains('a'))
        .ok_or("missing row 1 run containing 'a'")?;
    let a_offset_cols = if row1_run.id == "term_run_1_0" {
        let span = row1_run
            .iter_cell_grid_spans()
            .ok_or("expected authoritative spans on row 1")?
            .find(|(_, g)| *g == "a")
            .ok_or("missing 'a' span")?;
        f64::from(span.0.col)
    } else {
        (row1_run.x - row0_wide.x) / cell_w
    };
    assert!(
        (a_offset_cols - 2.0).abs() < 0.5,
        "hidden wide glyph on row 1 must reserve 2 cells before 'a' (got {a_offset_cols})"
    );
    Ok(())
}

#[test]
fn feed_replay_bytes_suppresses_queries_and_osc52_while_rendering_text() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(DEFAULT_BIOME);
    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;

    let mut term = TerminalSession::new_empty("replay-silent", 80, 10)?;
    term.with_vt_mut(|vt| vt.set_palette(owo_mux::terminal_vt::vt_palette_from_theme(&theme)));
    term.attach_stream_with_decoder(
        mux_stream,
        owo_mux::terminal_workspace::ReplayFrameDecoder::Live,
    )?;

    // Historical scrollback containing DSR (CSI 6 n / 5 n), DA1 (CSI c), DA2 (CSI > c),
    // Kitty mode query (CSI ? u), OSC 10/11/12/4 color queries, CSI 14/18 t size queries,
    // stale OSC 52 clipboard overwrite, historical BEL, passive OSC 2/7 metadata,
    // visible output, and a truncated ?2026h synchronized update frame.
    let replay_payload = concat!(
        "\x1b]2;restored-title\x07",
        "\x1b]7;file://localhost/tmp/reattached\x07",
        "REPLAY_LINE_1\r\n",
        "\x1b[6n\x1b[5n\x1b[c\x1b[>c\x1b[?u",
        "\x1b]10;?\x07\x1b]11;?\x1b\\\x1b]12;?\x07\x1b]4;1;?\x07",
        "\x1b[14t\x1b[18t",
        "\x1b]52;c;c3RhbGUtY2xpcGJvYXJk\x07",
        "\x07",
        "\x1b[?2026hREPLAY_LINE_2\x1b[6n\x1b]52;c;c3luYy1zdGFsZQ==\x07",
    );
    term.feed_replay_bytes(replay_payload.as_bytes());

    assert!(
        term.take_pending_pty_writes().is_empty(),
        "feed_replay_bytes must discard all DSR/DA/Kitty/OSC/size query replies"
    );
    assert_eq!(
        term.take_pending_clipboard_store(),
        None,
        "feed_replay_bytes must discard stale OSC 52 clipboard writes"
    );
    assert!(
        !term.with_vt(|vt| vt.is_synchronized_update_active()),
        "truncated ?2026h in replay must be flushed so the screen is immediately visible"
    );
    assert_eq!(term.with_vt(|vt| vt.bell_count()), 0);
    assert_eq!(term.surface().title(), Some("restored-title"));
    assert_eq!(term.surface().cwd(), Some("/tmp/reattached"));
    assert_eq!(
        term.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("REPLAY_LINE_1")
    );
    assert_eq!(
        term.with_vt(|vt| vt.line_text(1)).as_deref(),
        Some("REPLAY_LINE_2")
    );

    // Polling the attached live PTY socket must NOT blast any stale replay replies into PTY stdin.
    let _ = term.poll_output()?;
    assert_eq!(
        read_available(&mut peer)?,
        Vec::<u8>::new(),
        "live PTY peer must receive zero bytes from historical scrollback replay"
    );

    // Clear scrollback resets saved history, DECSTBM + DECOM, visible grid, and cursor to (0, 0).
    for i in 0..15 {
        term.feed_bytes(format!("hist-{i}\r\n").as_bytes());
    }
    term.feed_bytes(b"\x1b[2;6r\x1b[?6h");
    assert!(term.with_vt(|vt| vt.scrollback_len()) > 0);
    // In alternate screen, clear_scrollback is a no-op that preserves alt-screen content and primary scrollback.
    term.feed_bytes(b"\x1b[?1049hALT_TUI");
    let alt_row = term
        .with_vt(|vt| {
            let cur = vt.cursor();
            (cur.row, cur.col)
        })
        .0;
    term.surface_mut().clear_scrollback();
    assert_eq!(
        term.with_vt(|vt| vt.line_text(alt_row)).as_deref(),
        Some("ALT_TUI")
    );
    term.feed_bytes(b"\x1b[?1049l");
    assert!(term.with_vt(|vt| vt.scrollback_len()) > 0);

    term.surface_mut().clear_scrollback();
    assert_eq!(term.with_vt(|vt| vt.scrollback_len()), 0);
    assert_eq!(term.with_vt(|vt| vt.scrollback_len()), 0);
    assert_eq!(term.with_vt(|vt| vt.scrollback_bytes()), 0);
    assert_eq!(term.with_vt(|vt| vt.scroll_offset()), 0);
    assert_eq!(term.with_vt(|vt| vt.scroll_region()), (0, 9));
    assert_eq!(
        term.with_vt(|vt| {
            let cur = vt.cursor();
            (cur.row, cur.col)
        }),
        (0, 0)
    );
    assert_eq!(term.with_vt(|vt| vt.line_text(0)).as_deref(), Some(""));
    Ok(())
}

#[test]
fn kitty_csi_3u_suppresses_plain_release_while_flag_8_enables_it() -> TestResult {
    let clock = ManualClock::new(100);
    let mut shell = BoringShell::default();
    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(mux_stream)?;

    // CSI > 3 u enables DISAMBIGUATE_ESC_CODES | REPORT_EVENT_TYPES without REPORT_ALL_KEYS_AS_ESC.
    shell.terminal_mut().feed_bytes(b"\x1b[>3u");
    let csi_3u = shell.terminal().with_vt(|vt| vt.modes());
    let shift = TerminalModifiers {
        shift: true,
        ..Default::default()
    };

    // End-to-end via BoringShell KeyUp: releasing plain 'h', Enter, Tab, Backspace emits zero bytes.
    shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyUp {
                key: "h".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::KeyUp {
                key: "Enter".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::KeyUp {
                key: "Tab".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::KeyUp {
                key: "Backspace".into(),
                modifiers: Vec::new(),
            },
        ]),
        &clock,
    )?;
    assert_eq!(
        read_available(&mut peer)?,
        Vec::<u8>::new(),
        "CSI > 3 u without REPORT_ALL_KEYS_AS_ESC must NOT emit :3 release for plain keys"
    );
    assert_eq!(
        encode_key_event(
            TerminalKey::Tab,
            shift,
            TerminalKeyEventKind::Release,
            csi_3u
        ),
        Some(b"\x1b[9;2:3u".to_vec())
    );

    // Enabling REPORT_ALL_KEYS_AS_ESC (CSI > 11 u) DOES emit :3 release sequences end-to-end.
    shell.terminal_mut().feed_bytes(b"\x1b[>11u");
    shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyUp {
                key: "h".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::KeyUp {
                key: "Enter".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::KeyUp {
                key: "Tab".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::KeyUp {
                key: "Backspace".into(),
                modifiers: Vec::new(),
            },
        ]),
        &clock,
    )?;
    assert_eq!(
        read_available(&mut peer)?,
        b"\x1b[104;1:3u\x1b[13;1:3u\x1b[9;1:3u\x1b[127;1:3u"
    );
    Ok(())
}

#[test]
fn alternate_scroll_enabled_and_same_link_target_helpers() -> TestResult {
    let mut term = TerminalSession::new_empty("alt-scroll-links", 40, 6)?;
    assert!(
        !term.with_vt(|vt| {
            let modes = vt.modes();
            modes.contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
                && !modes.intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
                && modes.contains(owo_mux::terminal_vt::TermModes::ALTERNATE_SCROLL)
        }),
        "primary screen must not enable alternate scroll"
    );

    // Enter alt screen (less/man/git diff) without mouse reporting: alternate_scroll is enabled.
    term.feed_bytes(b"\x1b[?1049h");
    assert!(term.with_vt(|vt| {
        let modes = vt.modes();
        modes.contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
            && !modes.intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
            && modes.contains(owo_mux::terminal_vt::TermModes::ALTERNATE_SCROLL)
    }));
    assert!(term.with_vt(|vt| {
        let modes = vt.modes();
        modes.contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
            && !modes.intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
            && modes.contains(owo_mux::terminal_vt::TermModes::ALTERNATE_SCROLL)
    }));

    // Mouse reporting (?1000/?1002/?1003) disables alternate_scroll so mouse wheel goes to app.
    for (enable, disable) in [
        (b"\x1b[?1000h".as_slice(), b"\x1b[?1000l".as_slice()),
        (b"\x1b[?1002h".as_slice(), b"\x1b[?1002l".as_slice()),
        (b"\x1b[?1003h".as_slice(), b"\x1b[?1003l".as_slice()),
    ] {
        term.feed_bytes(enable);
        assert!(!term.with_vt(|vt| {
            let modes = vt.modes();
            modes.contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
                && !modes.intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
                && modes.contains(owo_mux::terminal_vt::TermModes::ALTERNATE_SCROLL)
        }));
        term.feed_bytes(disable);
        assert!(term.with_vt(|vt| {
            let modes = vt.modes();
            modes.contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
                && !modes.intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
                && modes.contains(owo_mux::terminal_vt::TermModes::ALTERNATE_SCROLL)
        }));
    }

    // Explicit ?1007l disables ALTERNATE_SCROLL and ?1007h re-enables it.
    term.feed_bytes(b"\x1b[?1007l");
    assert!(!term.with_vt(|vt| {
        let modes = vt.modes();
        modes.contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
            && !modes.intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
            && modes.contains(owo_mux::terminal_vt::TermModes::ALTERNATE_SCROLL)
    }));
    term.feed_bytes(b"\x1b[?1007h");
    assert!(term.with_vt(|vt| {
        let modes = vt.modes();
        modes.contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
            && !modes.intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
            && modes.contains(owo_mux::terminal_vt::TermModes::ALTERNATE_SCROLL)
    }));

    // Leaving alt screen returns alternate_scroll_enabled() to false.
    term.feed_bytes(b"\x1b[?1049l");
    assert!(!term.with_vt(|vt| {
        let modes = vt.modes();
        modes.contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
            && !modes.intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
            && modes.contains(owo_mux::terminal_vt::TermModes::ALTERNATE_SCROLL)
    }));

    // Tolerant Cmd+Click link identity checks:
    let mut screen = TerminalSession::new_empty("vt", 20, 7)?;
    screen.feed_bytes(
        concat!(
            "https://a.org/1234567890\r\n",
            "https://b.org https://b.org\r\n",
            "\x1b]8;;https://c.org\x07click\x1b]8;;\x07\x1b]8;;https://c2.org\x07again\x1b]8;;\x07\r\n",
            "https://d.org/🐾 end",
        )
        .as_bytes(),
    );
    // Soft-wrapped URL across rows 0 and 1 resolves as the same target.
    assert!(screen.same_link_target((0, 0), (0, 12)));
    assert!(screen.same_link_target((0, 4), (1, 2)));
    assert!(!screen.same_link_target((0, 4), (1, 10)));

    // Two identical URLs on the same line (row 2..3) are distinct targets.
    assert!(screen.same_link_target((2, 0), (2, 10)));
    assert!(screen.same_link_target((2, 14), (3, 2)));
    assert!(!screen.same_link_target((2, 2), (2, 16)));

    // Same OSC-8 link matches across cells, while immediately-adjacent distinct OSC-8 links
    // do NOT merge (libghostty-vt v1.1.0 exposes hyperlink URI without a separate id= getter).
    assert!(screen.same_link_target((4, 0), (4, 4)));
    assert!(screen.same_link_target((4, 5), (4, 9)));
    assert!(!screen.same_link_target((4, 4), (4, 5)));

    // Clicking the right half (wide continuation cell) of a trailing wide char matches the link.
    assert!(screen.same_link_target((5, 0), (5, 14)));
    assert!(screen.same_link_target((5, 14), (5, 15)));
    assert!(!screen.same_link_target((5, 14), (5, 16)));
    Ok(())
}

#[test]
fn seam1_underline_styles_and_colors_preserved_in_cell_view_and_terminal_cell() -> TestResult {
    let mut screen = TerminalSession::new_empty("vt", 60, 6)?;
    screen.feed_bytes(
        concat!(
            "\x1b[4:1mS\x1b[4:2mD\x1b[4:3mC\x1b[4:4mT\x1b[4:5mH\x1b[4:0mN",
            "\x1b[4:3;58:2::255:128:64mR",
            "\x1b[4:2;58:5:196mI",
            "\x1b[59mZ",
            "\x1b[0m",
            " 你",
        )
        .as_bytes(),
    );

    let mut styles = Vec::new();
    let mut widths = Vec::new();
    let mut colors = Vec::new();
    screen.surface().slot().visit_visible_row(0, &mut |cell| {
        if cell.col < 12 {
            styles.push((cell.col, cell.ch, cell.attrs.underline));
            widths.push((cell.col, cell.width));
            colors.push((cell.col, cell.attrs.underline_color));
        }
    });

    assert_eq!(styles[0], (0, 'S', UnderlineStyle::Single));
    assert_eq!(styles[1], (1, 'D', UnderlineStyle::Double));
    assert_eq!(styles[2], (2, 'C', UnderlineStyle::Curly));
    assert_eq!(styles[3], (3, 'T', UnderlineStyle::Dotted));
    assert_eq!(styles[4], (4, 'H', UnderlineStyle::Dashed));
    assert_eq!(styles[5], (5, 'N', UnderlineStyle::None));
    assert_eq!(styles[6], (6, 'R', UnderlineStyle::Curly));
    assert_eq!(
        colors[6],
        (6, Some(TerminalColor::Rgb(Rgb::new(255, 128, 64))))
    );
    assert_eq!(styles[7], (7, 'I', UnderlineStyle::Double));
    assert_eq!(colors[7], (7, Some(TerminalColor::Indexed(196))));
    assert_eq!(styles[8], (8, 'Z', UnderlineStyle::Double));
    assert_eq!(colors[8], (8, None));
    // Authoritative width: ' ' (col 9) = 1, '你' (col 10) = 2, spacer (col 11) = 0.
    assert_eq!(widths[9], (9, 1));
    assert_eq!(widths[10], (10, 2));
    assert_eq!(widths[11], (11, 0));

    let row0 = screen.viewport_row_cells(0).ok_or("missing row 0")?;
    assert_eq!(row0[2].underline_style, UnderlineStyle::Curly);
    assert!(row0[2].underline);
    assert_eq!(row0[5].underline_style, UnderlineStyle::None);
    assert!(!row0[5].underline);
    assert_eq!(
        row0[6].underline_color,
        Some(TerminalColor::Rgb(Rgb::new(255, 128, 64)))
    );
    assert_eq!(row0[7].underline_color, Some(TerminalColor::Indexed(196)));
    assert_eq!(row0[8].underline_color, None);
    Ok(())
}

#[test]
fn seam1_burst_coalescing_single_generation_bump_damage_and_scrollback_tail() -> TestResult {
    let (mux_stream, mut peer) = UnixStream::pair()?;
    let mut term = TerminalSession::new_empty("burst-coalesce", 80, 24)?;
    term.attach_stream_with_decoder(
        mux_stream,
        owo_mux::terminal_workspace::ReplayFrameDecoder::Live,
    )?;
    let _ = term.with_vt_mut(|vt| vt.take_damage());
    let gen_before = term.with_vt(|vt| vt.generation());

    // Write >256 KiB across a background writer thread so each poll_output drains many 4 KiB
    // chunks (up to 256 KiB) in one coalesced feed_bytes call -> generation bumps strictly once per poll.
    let mut payload = Vec::with_capacity(280 * 1024);
    for i in 0..4_200u32 {
        payload.extend_from_slice(
            format!("BURST-LINE-{i:04}-0123456789abcdef0123456789abcdef0123456789abcdef\r\n")
                .as_bytes(),
        );
    }
    let expected_total = payload.len();
    assert!(expected_total > 256 * 1024);
    let writer = std::thread::spawn(move || -> Result<(), std::io::Error> {
        peer.write_all(&payload)?;
        peer.flush()?;
        Ok(())
    });

    // Give the writer thread a brief head-start so the kernel socket buffer fills with multiple
    // 4 KiB chunks before the first poll_output() call.
    std::thread::sleep(Duration::from_millis(5));

    let mut total_read = 0usize;
    let mut poll_calls_with_data = 0u64;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while total_read < expected_total && std::time::Instant::now() < deadline {
        let n = term.poll_output()?;
        if n > 0 {
            total_read = total_read.saturating_add(n);
            poll_calls_with_data = poll_calls_with_data.saturating_add(1);
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    writer.join().map_err(|_| "writer thread panicked")??;
    assert_eq!(total_read, expected_total);

    // Every poll_output() call that drained bytes (even 16..64 x 4 KiB chunks) MUST bump
    // generation() strictly ONCE — zero 64x per-chunk amplification.
    let gen_delta = term.with_vt(|vt| vt.generation()) - gen_before;
    assert_eq!(
        gen_delta, poll_calls_with_data,
        "expected exactly 1 generation bump per coalesced poll_output (polls={poll_calls_with_data}, gen_delta={gen_delta})"
    );
    assert!(
        gen_delta < (expected_total / 4_096) as u64,
        "burst coalescing must avoid per-4KiB chunk generation amplification"
    );

    // Damage is non-empty after burst, then clears cleanly on the following take_damage().
    let dmg = term.with_vt_mut(|vt| vt.take_damage());
    assert!(
        !matches!(dmg, VtDamage::Partial(ref lines) if lines.is_empty()),
        "expected non-empty damage after burst, got {dmg:?}"
    );
    assert_eq!(
        term.with_vt_mut(|vt| vt.take_damage()),
        VtDamage::Partial(Vec::new())
    );

    // On-demand scrollback tail returns the exact last 8 scrolled lines without maintaining a full mirror.
    let tail = term.with_vt(|vt| vt.recent_scrollback_tail(8));
    assert_eq!(tail.len(), 8);
    assert!(
        tail.last().is_some_and(|l| l.starts_with("BURST-LINE-")),
        "expected recent scrollback tail to carry burst lines, got {tail:?}"
    );
    assert!(term.with_vt(|vt| vt.scrollback_len()) >= 1_000);
    Ok(())
}

#[test]
fn seam1_pty_transport_lossless_wouldblock_coalesced_drain_and_eof() -> TestResult {
    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    let mut transport = PtyTransport::new();
    assert!(!transport.is_attached());
    assert!(transport.send(b"nope").is_err());

    transport.attach(mux_stream)?;
    assert!(transport.is_attached());
    assert!(transport.attached_fd().is_some());
    assert_eq!(transport.link_state(), SessionLinkState::Connected);

    // Lossless outbound queue under WouldBlock.
    let big = vec![b'Z'; 256 * 1024];
    let accepted = transport.send(&big)?;
    assert_eq!(accepted, big.len());
    let mut got = Vec::with_capacity(big.len());
    for _ in 0..2_000 {
        got.extend_from_slice(&read_available(&mut peer)?);
        let _ = transport.flush_outbound()?;
        if got.len() >= big.len() && transport.pending_outbound_len() == 0 {
            break;
        }
    }
    got.extend_from_slice(&read_available(&mut peer)?);
    assert_eq!(got, big);
    assert_eq!(transport.pending_outbound_len(), 0);

    // Coalesced drain of peer bytes followed by EOF disconnect.
    peer.write_all(b"chunk-a")?;
    peer.write_all(b"chunk-b")?;
    drop(peer);
    let mut buf = Vec::new();
    let drained = transport.drain_readable(&mut buf, PTY_MAX_POLL_READ_BYTES)?;
    assert_eq!(drained, 14);
    assert_eq!(buf, b"chunk-achunk-b");
    assert!(!transport.is_attached());
    assert_eq!(transport.link_state(), SessionLinkState::Disconnected);
    Ok(())
}

#[test]
fn seam1_selected_text_scrollback_clear_mid_sync_and_1col_resize_damage() -> TestResult {
    use owo_mux::terminal_workspace::TerminalSelection;

    // 1. Multi-row selection with start_col > end_col must never panic if scrollback clears
    // immediately before ?2026h enters in the same chunk.
    let mut screen = TerminalSession::new_empty("vt", 20, 4)?;
    for i in 0..8 {
        screen.feed_bytes(format!("line-{i:02}-abcdefghij\r\n").as_bytes());
    }
    assert!(screen.with_vt(|vt| vt.scrollback_len()) >= 4);
    screen.surface_mut().set_selection(TerminalSelection {
        anchor: (0, 12),
        focus: (6, 2),
    });
    screen.feed_bytes(b"\x1b[3J\x1b[?2026h");
    assert_eq!(screen.surface().selected_text(), None);

    // 2. Resizing between 1 and 2 columns forces VtDamage::Full even when underlying MIN_COLUMNS clamps.
    let mut narrow = TerminalSession::new_empty("vt", 2, 4)?;
    let _ = narrow.with_vt_mut(|vt| vt.take_damage());
    narrow.resize(1, 4)?;
    assert_eq!(narrow.with_vt_mut(|vt| vt.take_damage()), VtDamage::Full);
    assert_eq!(
        narrow.with_vt_mut(|vt| vt.take_damage()),
        VtDamage::Partial(Vec::new())
    );
    narrow.resize(2, 4)?;
    assert_eq!(narrow.with_vt_mut(|vt| vt.take_damage()), VtDamage::Full);
    Ok(())
}

#[test]
fn seam2_owor_framed_replay_boundary_split_reads_and_invalid_header_fail_closed() -> TestResult {
    use owo_mux::terminal_workspace::{
        PTY_REPLAY_HEADER_MAGIC, PTY_REPLAY_HEADER_VERSION, ReplayFrameDecoder,
    };

    let (client, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    let mut term = TerminalSession::new_empty("framed-1", 40, 8)?;
    term.attach_stream_with_decoder(client, ReplayFrameDecoder::new_framed())?;

    // Historical replay contains DA1, DSR, and stale OSC-52 clipboard write.
    let replay_payload = b"old-line\r\n\x1b[c\x1b[6n\x1b]52;c;c3RhbGU=\x07";
    let mut header = [0u8; 16];
    header[0..4].copy_from_slice(PTY_REPLAY_HEADER_MAGIC);
    header[4..8].copy_from_slice(&PTY_REPLAY_HEADER_VERSION.to_be_bytes());
    header[8..16].copy_from_slice(&(replay_payload.len() as u64).to_be_bytes());

    // Write header split across two reads to verify incremental OWOR framing.
    peer.write_all(&header[..7])?;
    let _ = term.poll_output()?;
    peer.write_all(&header[7..])?;
    peer.write_all(&replay_payload[..12])?;
    let _ = term.poll_output()?;
    peer.write_all(&replay_payload[12..])?;
    let _ = term.poll_output()?;

    assert_eq!(
        term.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("old-line")
    );
    assert_eq!(term.take_pending_clipboard_store(), None);
    assert!(
        read_available(&mut peer)?.is_empty(),
        "OWOR replay prefix must suppress DA1/DSR replies into live PTY"
    );

    // Byte replay_bytes + 1 is live: DSR MUST emit a reply!
    peer.write_all(b"live\x1b[6n")?;
    let _ = term.poll_output()?;
    let live_reply = read_available(&mut peer)?;
    assert!(
        live_reply.starts_with(b"\x1b[") && live_reply.ends_with(b"R"),
        "expected live DSR reply after replay boundary, got {live_reply:?}"
    );

    // Invalid OWOR magic, unsupported version, and oversized replay_bytes all fail closed; 0-byte replay enters Live directly.
    for (label, hdr) in [
        (
            "bad-magic",
            b"NOPE\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x04".to_vec(),
        ),
        (
            "bad-version",
            b"OWOR\x00\x00\x00\x02\x00\x00\x00\x00\x00\x00\x00\x04".to_vec(),
        ),
        (
            "oversized-replay",
            b"OWOR\x00\x00\x00\x01\x00\x00\x00\x00\x02\x00\x00\x00".to_vec(),
        ),
    ] {
        let (bad_client, mut bad_peer) = UnixStream::pair()?;
        let mut bad_term = TerminalSession::new_empty(label, 40, 8)?;
        bad_term.attach_stream_with_decoder(bad_client, ReplayFrameDecoder::new_framed())?;
        bad_peer.write_all(&hdr)?;
        assert!(
            bad_term.poll_output().is_err(),
            "{label} OWOR header must fail closed"
        );
        assert!(!bad_term.is_attached());
    }

    let (zero_client, mut zero_peer) = UnixStream::pair()?;
    zero_peer.set_nonblocking(true)?;
    let mut zero_term = TerminalSession::new_empty("framed-zero", 40, 8)?;
    zero_term.attach_stream_with_decoder(zero_client, ReplayFrameDecoder::new_framed())?;
    zero_peer.write_all(b"OWOR\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x1b[6n")?;
    let _ = zero_term.poll_output()?;
    let zero_reply = read_available(&mut zero_peer)?;
    assert!(
        zero_reply.starts_with(b"\x1b[") && zero_reply.ends_with(b"R"),
        "0-byte OWOR replay must enter Live immediately"
    );
    Ok(())
}

#[test]
fn seam2_pixel_dims_styled_underlines_and_shell_ux_shortcuts() -> TestResult {
    use owo_ctl::Clock;
    use owo_mux::render_target::{ColorRgba, UnderlineStyle as RenderUnderlineStyle};

    // 1. ResizeRequest carries exact pixel dimensions for TIOCSWINSZ.
    let mut term = TerminalSession::new_empty("px-1", 80, 24)?;
    let req = term.resize(100, 30)?;
    let (want_x, want_y) = owo_mux::raster::terminal_pixel_dims_with_metrics(
        100,
        30,
        owo_mux::raster::TerminalCellMetrics::default(),
    );
    assert_eq!((req.xpixel, req.ypixel), (want_x, want_y));
    assert!(req.xpixel > 700 && req.ypixel > 600);

    // 2. Shell Cmd+F search (Cmd+G / Shift+Cmd+G / Esc), Cmd+A select-all, Cmd+Option+K clear,
    //    hover URL underline, cursor_viewport_rect, and inline IME preedit.
    let clock = ManualClock::new(10_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    shell
        .terminal_mut()

        .feed_bytes(
            "\x1b[2J\x1b[H\x1b[4:3;58:2:220:60:90mwarn界\x1b[0m needle\r\nvisit https://owo.dev/mux\r\nneedle two"
                .as_bytes(),
        );

    let (scene0, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let warn_run = scene0
        .texts
        .iter()
        .find(|t| t.id == "term_run_0_0")
        .ok_or("missing styled term_run_0_0")?;
    let cg = warn_run
        .cell_grid_style()
        .ok_or("missing CellGridStyle on term_run_0_0")?;
    assert_eq!(cg.underline_style, RenderUnderlineStyle::Curly);
    assert_eq!(cg.underline_color, Some(ColorRgba::rgb(220, 60, 90)));
    assert!(warn_run.iter_cell_grid_spans().is_some());

    // Hover over URL on row 1 -> emits term_link_hover_1_* underline quad.
    let row1_run = scene0
        .texts
        .iter()
        .find(|t| t.id.starts_with("term_run_1_"))
        .ok_or("missing row 1 URL run")?;
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerMove {
                x: row1_run.x + 8.06 * 8.0,
                y: row1_run.y + 10.0,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let (hover_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        hover_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("term_link_hover_1_")),
        "hovering URL must emit visible underline preview quad"
    );

    // Cmd+F opens search bar, typing finds both matches, Cmd+G cycles, Esc closes.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "f".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::Text {
                    text: "needle".into(),
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(shell.is_terminal_search_open());
    assert_eq!(shell.terminal_search_query(), "needle");
    assert_eq!(shell.terminal_search_match_summary(), (2, 2));

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "g".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(shell.terminal_search_match_summary(), (1, 2));

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "g".into(),
                modifiers: vec!["cmd".into(), "shift".into()],
                count: 1,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(shell.terminal_search_match_summary(), (2, 2));

    let (search_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(search_scene.quads.iter().any(|q| q.id == "term_search_bar"));
    assert!(
        search_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("term_search_active_"))
    );

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "escape".into(),
                modifiers: vec![],
                count: 1,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(!shell.is_terminal_search_open());

    // Tab while search bar is open must NOT switch sessions; opening Command Palette closes search cleanly.
    let sid_before = shell.left_rail().active_session_id().to_owned();
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "f".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "tab".into(),
                    modifiers: vec![],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "backspace".into(),
                    modifiers: vec![],
                    count: 1,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(shell.left_rail().active_session_id(), sid_before);
    assert_eq!(shell.terminal_search_query(), "needl");
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(!shell.is_terminal_search_open());
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "escape".into(),
                modifiers: vec![],
                count: 1,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;

    // clear_hover() clears terminal link hover state and reports true.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerMove {
                x: row1_run.x + 8.06 * 8.0,
                y: row1_run.y + 10.0,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(shell.clear_hover());
    assert!(shell.terminal().surface().hovered_link().is_none());

    // cursor_viewport_rect & inline IME preedit.
    assert!(shell.cursor_viewport_rect().is_some());
    shell.set_ime_preedit(Some("にほん".into()));
    let (ime_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        ime_scene
            .texts
            .iter()
            .any(|t| t.id == "term_ime_preedit_text" && t.text == "にほん")
    );
    shell.set_ime_preedit(None);

    // Cmd+A selects all retained terminal text; Cmd+Option+K clears primary scrollback.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "a".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let all = shell
        .copy_selection()
        .ok_or("Cmd+A must select terminal text")?;
    assert!(all.contains("warn界 needle") && all.contains("needle two"));

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into(), "alt".into()],
                count: 1,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(shell.terminal().with_vt(|vt| vt.scrollback_len()), 0);
    assert_eq!(shell.copy_selection(), None);
    Ok(())
}

#[test]
fn ghostty_vt_mode_2027_zwj_emoji_and_regional_flags_align_authoritatively() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(DEFAULT_BIOME);
    let mut term = TerminalSession::new_empty("mode-2027-graphemes", 40, 6)?;
    assert!(
        term.with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::GRAPHEME_CLUSTER),
        "GhosttyVt must enable Mode 2027 grapheme clustering by default"
    );

    // ZWJ family emoji (7 scalars), ZWJ technologist (3 scalars), US + JP regional flags,
    // combining accent, and trailing ASCII 'Z' to verify exact cell alignment.
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
    let tech = "\u{1F469}\u{200D}\u{1F4BB}";
    let us_flag = "\u{1F1FA}\u{1F1F8}";
    let jp_flag = "\u{1F1EF}\u{1F1F5}";
    let line = format!("{family}{tech}{us_flag}{jp_flag}e\u{0301}Z");
    term.feed_bytes(line.as_bytes());

    let mut cells: Vec<(u16, u8, String)> = Vec::new();
    term.surface().slot().visit_visible_row(0, &mut |cell| {
        if cell.col < 11 {
            let mut g = String::new();
            g.push(cell.ch);
            for &z in cell.zerowidth {
                g.push(z);
            }
            cells.push((cell.col, cell.width, g));
        }
    });

    // Col 0..1: ZWJ family (width 2 + spacer 0)
    assert_eq!(cells[0], (0, 2, family.to_owned()));
    assert_eq!(cells[1].1, 0);
    // Col 2..3: ZWJ technologist (width 2 + spacer 0)
    assert_eq!(cells[2], (2, 2, tech.to_owned()));
    assert_eq!(cells[3].1, 0);
    // Col 4..5: US flag (width 2 + spacer 0)
    assert_eq!(cells[4], (4, 2, us_flag.to_owned()));
    assert_eq!(cells[5].1, 0);
    // Col 6..7: JP flag (width 2 + spacer 0)
    assert_eq!(cells[6], (6, 2, jp_flag.to_owned()));
    assert_eq!(cells[7].1, 0);
    // Col 8: combining e-acute (width 1)
    assert_eq!(cells[8], (8, 1, "e\u{0301}".to_owned()));
    // Col 9: trailing ASCII 'Z' aligns strictly at col 9 (NOT shifted right by split ZWJ/flag scalars!)
    assert_eq!(cells[9], (9, 1, "Z".to_owned()));

    // Verify RenderScene emits VT-authoritative CellGridSpans matching exact column offsets.
    let mut scene = RenderScene::new(
        1_440,
        900,
        1.0,
        theme.tokens.bg,
        theme.skin.clone(),
        theme.chrome_style,
    );
    let mut hits = Vec::new();
    term.append_terminal_scene_with_options(
        Rect::new(304.0, 68.0, 784.0, 820.0),
        &theme,
        owo_mux::terminal_workspace::TerminalRenderOptions {
            viewport_focused: true,
            cursor_blink_visible: true,
            empty_placeholder: None,
        },
        &mut scene,
        &mut hits,
    );
    let run = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_0_0")
        .ok_or("missing Mode 2027 term_run_0_0")?;
    let spans: Vec<(u16, u16, &str)> = run
        .iter_cell_grid_spans()
        .ok_or("Mode 2027 row must emit authoritative CellGridSpans")?
        .map(|(s, text)| (s.col, s.width, text))
        .collect();
    assert_eq!(
        spans,
        vec![
            (0, 2, family),
            (2, 2, tech),
            (4, 2, us_flag),
            (6, 2, jp_flag),
            (8, 1, "e\u{0301}"),
            (9, 1, "Z"),
        ]
    );
    Ok(())
}

#[test]
fn ghostty_vt_dec2026_utf8_emoji_chunk_split_bsu_and_wrapped_word_selection() -> TestResult {
    use owo_mux::terminal_surface::{TERM_CELL_WIDTH, TERM_LINE_HEIGHT, TERM_PAD_X, TERM_PAD_Y};

    // 1. UTF-8 continuation bytes 0x90/0x98/0x9F inside emoji/symbols (`🚀←★”✘`) must NEVER
    //    spoof 8-bit C1 strings or wedge DEC 2026 frames.
    let mut screen = TerminalSession::new_empty("vt", 40, 6)?;
    screen.feed_bytes("BEFORE".as_bytes());
    let gen_before = screen.with_vt(|vt| vt.generation());
    screen.feed_bytes("\x1b[?2026h\x1b[2J\x1b[H🚀←★”✘\x1b[?2026l".as_bytes());
    assert!(
        !screen.with_vt(|vt| vt.is_synchronized_update_active()),
        "DEC 2026 frame containing UTF-8 emoji/symbols must close cleanly on ESU"
    );
    assert_eq!(
        screen.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("🚀←★”✘")
    );
    assert!(screen.with_vt(|vt| vt.generation()) > gen_before);

    // 2. Chunk-split BSU (`\x1b[?202` + `6h`) must keep pre-BSU snapshot frozen and not bump generation.
    let gen_pre_split = screen.with_vt(|vt| vt.generation());
    screen.feed_bytes(b"\x1b[?202");
    assert_eq!(screen.with_vt(|vt| vt.generation()), gen_pre_split);
    screen.feed_bytes(b"6h\x1b[2J\x1b[HSPLIT_PART");
    assert!(screen.with_vt(|vt| vt.is_synchronized_update_active()));
    assert_eq!(
        screen.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("🚀←★”✘")
    );
    assert_eq!(screen.with_vt(|vt| vt.generation()), gen_pre_split);
    screen.feed_bytes(b"_OK\x1b[?202");
    assert!(screen.with_vt(|vt| vt.is_synchronized_update_active()));
    screen.feed_bytes(b"6l");
    assert!(!screen.with_vt(|vt| vt.is_synchronized_update_active()));
    assert_eq!(
        screen.with_vt(|vt| vt.line_text(0)).as_deref(),
        Some("SPLIT_PART_OK")
    );

    // 3. Double-clicking the continuation row of a soft-wrapped word selects through end_col.
    let mut wrapped = TerminalSession::new_empty("vt", 10, 4)?;
    wrapped
        .surface_mut()
        .set_grid_content_rect(Rect::new(0.0, 0.0, 200.0, 140.0));
    wrapped.feed_bytes(b"superlongword tail");
    // Row 0: "superlongw", Row 1: "ord tail" -> click row 1, col 1 ('r').
    let click_pt = (
        TERM_PAD_X + 1.5 * TERM_CELL_WIDTH,
        TERM_PAD_Y + 1.5 * TERM_LINE_HEIGHT,
    );
    assert!(
        wrapped
            .surface_mut()
            .handle_click_count(click_pt, 2, TerminalModifiers::default())
    );
    assert_eq!(wrapped.surface().selected_text().as_deref(), Some("ord"));
    Ok(())
}
