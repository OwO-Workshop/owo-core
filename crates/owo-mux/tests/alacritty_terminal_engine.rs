use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use owo_ctl::agent_profile::AgentActivitySignal;
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::clock::ManualClock;
use owo_mux::palette::{PaletteRegistry, DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME};
use owo_mux::render_target::{Rect, RenderScene};
use owo_mux::shell::{BoringShell, PtyShellAction};
use owo_mux::terminal_input::{
    encode_key_event, TerminalKey, TerminalKeyEventKind, TerminalModifiers,
};
use owo_mux::terminal_pane::{PtyStreamTerminal, TerminalColor, Vt100Screen};
use owo_mux::DisplayMode;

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
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );

    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    let mut term = PtyStreamTerminal::new_empty("query-test", 80, 24)?;
    term.set_theme_colors(&theme);
    term.attach_stream(mux_stream)?;

    // Move cursor to 1-based row 5, col 10 then ask DSR (CSI 6 n), DSR status (CSI 5 n),
    // DA1 (CSI c), DA2 (CSI > c), Kitty keyboard query (CSI ? u), and OSC 10/11 color queries.
    peer.write_all(
        b"\x1b[5;10H\x1b[6n\x1b[5n\x1b[c\x1b[>c\x1b[?u\x1b]10;?\x07\x1b]11;?\x1b\\",
    )?;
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
        replies.contains("\x1b[?6c"),
        "expected DA1 reply \\x1b[?6c, got {replies:?}"
    );
    assert!(
        replies.contains("\x1b[>0;"),
        "expected DA2 reply \\x1b[>0;..., got {replies:?}"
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
    let mut screen = Vt100Screen::new(40, 6)?;
    screen.feed_bytes(b"BEFORE");
    assert_eq!(screen.line_text(0).as_deref(), Some("BEFORE"));

    // Begin Synchronized Update (?2026h): partial frame must NOT mutate visible grid yet.
    screen.feed_bytes(b"\x1b[?2026h\x1b[2J\x1b[HPARTIAL");
    assert!(screen.is_synchronized_update_active());
    assert_eq!(
        screen.line_text(0).as_deref(),
        Some("BEFORE"),
        "grid must hold pre-BSU atomic snapshot while ?2026h is active"
    );

    // End Synchronized Update (?2026l): entire update commits atomically.
    screen.feed_bytes(b"_DONE\x1b[?2026l");
    assert!(!screen.is_synchronized_update_active());
    assert_eq!(screen.line_text(0).as_deref(), Some("PARTIAL_DONE"));

    // Misbehaving app leaves ?2026h open: safety timeout unfreezes the grid.
    screen.feed_bytes(b"\x1b[?2026h\x1b[2J\x1b[HSTUCK");
    assert!(screen.is_synchronized_update_active());
    assert_eq!(screen.line_text(0).as_deref(), Some("PARTIAL_DONE"));
    std::thread::sleep(Duration::from_millis(170));
    assert!(screen.flush_expired_sync_update());
    assert!(!screen.is_synchronized_update_active());
    assert_eq!(screen.line_text(0).as_deref(), Some("STUCK"));
    Ok(())
}

#[test]
fn vt_features_charset_bce_colon_sgr_dim_strikethrough_cursor_shapes_and_reflow() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );
    let mut term = PtyStreamTerminal::new_empty("vt-features", 40, 8)?;

    // ESC ( B charset designation, DCS, and APC must NEVER leak literal text onto the grid.
    term.screen_mut()
        .feed_bytes(b"\x1b(Bhello\x1bP1+q544e\x1b\\\x1b_Gignored\x1b\\ world");
    assert_eq!(term.screen().line_text(0).as_deref(), Some("hello world"));

    // BCE (Background Color Erase): red bg (41) + clear line (CSI K) fills erased cells with red bg.
    term.screen_mut().feed_bytes(b"\r\n\x1b[41mA\x1b[K\x1b[0m");
    let row1 = term
        .screen()
        .viewport_row(1)
        .ok_or("missing row 1")?;
    assert_eq!(row1[0].ch, 'A');
    assert_eq!(row1[0].bg, Some(TerminalColor::Indexed(1)));
    assert_eq!(
        row1[5].bg,
        Some(TerminalColor::Indexed(1)),
        "BCE must fill erased cells with active background color"
    );

    // Colon SGR truecolor (38:2::R:G:B), dim (SGR 2), italic (SGR 3), strikethrough (SGR 9),
    // and DECSCUSR beam cursor (CSI 6 SP q).
    term.screen_mut()
        .feed_bytes(b"\r\n\x1b[2;3;9;38:2::12:34:56mstyled\x1b[0m\x1b[6 q");
    let row2 = term.screen().viewport_row(2).ok_or("missing row 2")?;
    assert_eq!(row2[0].fg, Some(TerminalColor::Rgb(12, 34, 56)));
    assert!(row2[0].dim);
    assert!(row2[0].italic);
    assert!(row2[0].strikethrough);

    let mut scene = RenderScene::new(
        1_440,
        900,
        1.0,
        theme.tokens.bg,
        theme.skin.clone(),
        theme.mode,
    );
    let mut hits = Vec::new();
    term.append_terminal_scene_with_focus(
        Rect::new(304.0, 68.0, 784.0, 820.0),
        &theme,
        true,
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
    let mut reflow = Vt100Screen::new(15, 6)?;
    reflow.feed_bytes(b"0123456789abcdefghij0123456789");
    assert_eq!(reflow.line_text(0).as_deref(), Some("0123456789abcde"));
    assert_eq!(reflow.line_text(1).as_deref(), Some("fghij0123456789"));
    reflow.resize(40, 6)?;
    assert_eq!(
        reflow.line_text(0).as_deref(),
        Some("0123456789abcdefghij0123456789")
    );
    Ok(())
}

#[test]
fn large_bracketed_paste_never_truncates_under_wouldblock() -> TestResult {
    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    let mut term = PtyStreamTerminal::new_empty("large-paste", 80, 24)?;
    term.attach_stream(mux_stream)?;
    term.screen_mut().feed_bytes(b"\x1b[?2004h");
    assert!(term.bracketed_paste());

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
    shell
        .terminal_mut()
        .screen_mut()
        .feed_bytes(b"\x1b[?1h\x1b[?1049h");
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
    shell.terminal_mut().screen_mut().feed_bytes(b"\x1b[>1u");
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
    shell.terminal_mut().screen_mut().feed_bytes(b"\x1b[?1004h");
    let _ = shell.on_window_blur();
    assert_eq!(read_available(&mut peer)?, b"\x1b[O");
    let _ = shell.on_window_focus();
    assert_eq!(read_available(&mut peer)?, b"\x1b[I");

    // 5. Mouse reporting (?1002h drag + ?1003h hover + ?1006h SGR + right/middle buttons + Ctrl mod).
    shell
        .terminal_mut()
        .screen_mut()
        .feed_bytes(b"\x1b[?1003;1006h");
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
    shell.terminal_mut().screen_mut().feed_bytes(b"\x1b[>11u");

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
    let mut term = PtyStreamTerminal::new_empty("sync-timeout-test", 40, 6)?;
    term.attach_stream(mux_stream)?;

    peer.write_all(b"\x1b[?2026h\x1b[2J\x1b[HAFTER_TIMEOUT")?;
    assert!(term.poll_output()? > 0);
    assert!(term.screen().is_synchronized_update_active());
    assert_eq!(term.screen().line_text(0).as_deref(), Some(""));

    // Wait past the 150ms safety timeout and poll with zero new socket bytes.
    std::thread::sleep(Duration::from_millis(170));
    let dirty_bytes = term.poll_output()?;
    assert!(
        dirty_bytes > 0,
        "expired ?2026h safety flush in poll_output must return >0 so UI repaints"
    );
    assert!(!term.screen().is_synchronized_update_active());
    assert_eq!(term.screen().line_text(0).as_deref(), Some("AFTER_TIMEOUT"));
    Ok(())
}

#[test]
fn passive_osc_hooks_title_cwd_agent_signal_and_osc8_past_1024_links() -> TestResult {
    let mut screen = Vt100Screen::new(80, 12)?;
    screen.feed_bytes(
        b"\x1b]2;owo-pane-title\x07\x1b]7;file://localhost/tmp/owo-cwd\x07\x1b]21337;status=working\x07",
    );
    assert_eq!(screen.title(), Some("owo-pane-title"));
    assert_eq!(screen.cwd(), Some("/tmp/owo-cwd"));
    assert_eq!(screen.osc_agent_signal(), Some(AgentActivitySignal::Busy));

    screen.feed_bytes(b"\x1b]7501;state=idle\x07");
    assert_eq!(
        screen.osc_agent_signal(),
        Some(AgentActivitySignal::IdlePrompt)
    );

    // Emit 1,100 distinct OSC-8 hyperlinks (> 1,024 legacy cap) scrolling earlier ones off.
    for i in 0..1_100usize {
        let seq = format!("\x1b]8;;https://example.com/link-{i}\x07L{i}\x1b]8;;\x07\r\n");
        screen.feed_bytes(seq.as_bytes());
    }
    let last_row = screen.cursor().0.saturating_sub(1);
    assert_eq!(
        screen.cell_hyperlink(last_row, 0),
        Some("https://example.com/link-1099"),
        "OSC-8 hyperlink resolution must not saturate after 1,024 historical links"
    );
    Ok(())
}

#[test]
fn wide_char_block_cursor_hidden_wide_and_visible_lines_alignment() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );
    let mut term = PtyStreamTerminal::new_empty("wide-cursor", 40, 6)?;
    // Row 0: wide '你' + 'a'; Row 1: hidden wide '你' + visible 'a'; Row 2: "界界x".
    // Put solid block cursor back on (0, 0) over '你'.
    term.screen_mut()
        .feed_bytes("你a\r\n\x1b[8m你\x1b[28ma\r\n界界x\x1b[1;1H".as_bytes());

    let visible = term.screen().visible_lines();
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
        theme.mode,
    );
    let mut hits = Vec::new();
    term.append_terminal_scene_with_focus(
        Rect::new(304.0, 68.0, 784.0, 820.0),
        &theme,
        true,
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

    let row0_a = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_0_2")
        .ok_or("row 0 trailing 'a' must start at col 2 (term_run_0_2), not shift left")?;
    assert_eq!(row0_a.text, "a");
    assert!(
        (row0_a.x - (row0_wide.x + cell_w * 2.0)).abs() < 0.5,
        "row 0 'a' must align at col 2"
    );

    // Row 1: hidden wide glyph occupies 2 cells, so 'a' aligns at col 2.
    let row1_run = scene
        .texts
        .iter()
        .find(|t| t.id.starts_with("term_run_1_") && t.text.contains('a'))
        .ok_or("missing row 1 run containing 'a'")?;
    let a_offset_cols = if row1_run.id == "term_run_1_0" {
        row1_run.text.find('a').ok_or("missing 'a'")? as f64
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
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );
    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;

    let mut term = PtyStreamTerminal::new_empty("replay-silent", 80, 10)?;
    term.set_theme_colors(&theme);
    term.attach_stream(mux_stream)?;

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
        !term.screen().has_pending_pty_writes(),
        "feed_replay_bytes must discard all DSR/DA/Kitty/OSC/size query replies"
    );
    assert!(term.screen_mut().take_pending_pty_writes().is_empty());
    assert_eq!(
        term.take_pending_clipboard_store(),
        None,
        "feed_replay_bytes must discard stale OSC 52 clipboard writes"
    );
    assert!(
        !term.screen().is_synchronized_update_active(),
        "truncated ?2026h in replay must be flushed so the screen is immediately visible"
    );
    assert_eq!(term.screen().bell_count(), 0);
    assert_eq!(term.screen().title(), Some("restored-title"));
    assert_eq!(term.screen().cwd(), Some("/tmp/reattached"));
    assert_eq!(term.screen().line_text(0).as_deref(), Some("REPLAY_LINE_1"));
    assert_eq!(term.screen().line_text(1).as_deref(), Some("REPLAY_LINE_2"));

    // Polling the attached live PTY socket must NOT blast any stale replay replies into PTY stdin.
    let _ = term.poll_output()?;
    assert_eq!(
        read_available(&mut peer)?,
        Vec::<u8>::new(),
        "live PTY peer must receive zero bytes from historical scrollback replay"
    );

    // Clear scrollback resets saved history + visible grid + cursor to (0, 0).
    for i in 0..15 {
        term.screen_mut()
            .feed_bytes(format!("hist-{i}\r\n").as_bytes());
    }
    assert!(term.screen().scrollback_len() > 0);
    term.clear_scrollback();
    assert_eq!(term.screen().scrollback_len(), 0);
    assert!(term.screen().scrollback().is_empty());
    assert_eq!(term.screen().scrollback_bytes(), 0);
    assert_eq!(term.screen().scroll_offset(), 0);
    assert_eq!(term.screen().cursor(), (0, 0));
    assert_eq!(term.screen().line_text(0).as_deref(), Some(""));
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
    shell.terminal_mut().screen_mut().feed_bytes(b"\x1b[>3u");
    let csi_3u = shell.terminal().screen().term_mode();
    let none = TerminalModifiers::default();
    let shift = TerminalModifiers {
        shift: true,
        ..Default::default()
    };
    let h_key = TerminalKey::Char {
        base: 'h',
        shifted: Some('H'),
        text: Some('h'),
    };

    assert_eq!(
        encode_key_event(h_key, none, TerminalKeyEventKind::Release, csi_3u),
        None
    );
    assert_eq!(
        encode_key_event(TerminalKey::Enter, none, TerminalKeyEventKind::Release, csi_3u),
        None
    );
    assert_eq!(
        encode_key_event(TerminalKey::Tab, none, TerminalKeyEventKind::Release, csi_3u),
        None
    );
    assert_eq!(
        encode_key_event(
            TerminalKey::Backspace,
            none,
            TerminalKeyEventKind::Release,
            csi_3u,
        ),
        None
    );
    assert_eq!(
        encode_key_event(TerminalKey::Enter, shift, TerminalKeyEventKind::Release, csi_3u),
        Some(b"\x1b[13;2:3u".to_vec())
    );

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

    // Enabling REPORT_ALL_KEYS_AS_ESC (CSI > 11 u) DOES emit :3 release sequences.
    shell.terminal_mut().screen_mut().feed_bytes(b"\x1b[>11u");
    let csi_11u = shell.terminal().screen().term_mode();
    assert_eq!(
        encode_key_event(h_key, none, TerminalKeyEventKind::Release, csi_11u),
        Some(b"\x1b[104;1:3u".to_vec())
    );
    assert_eq!(
        encode_key_event(TerminalKey::Enter, none, TerminalKeyEventKind::Release, csi_11u),
        Some(b"\x1b[13;1:3u".to_vec())
    );
    assert_eq!(
        encode_key_event(TerminalKey::Tab, none, TerminalKeyEventKind::Release, csi_11u),
        Some(b"\x1b[9;1:3u".to_vec())
    );
    assert_eq!(
        encode_key_event(
            TerminalKey::Backspace,
            none,
            TerminalKeyEventKind::Release,
            csi_11u,
        ),
        Some(b"\x1b[127;1:3u".to_vec())
    );
    shell.inject_batch(
        &batch(vec![InjectEvent::KeyUp {
            key: "h".into(),
            modifiers: Vec::new(),
        }]),
        &clock,
    )?;
    assert_eq!(read_available(&mut peer)?, b"\x1b[104;1:3u");
    Ok(())
}

#[test]
fn alternate_scroll_enabled_and_same_link_target_helpers() -> TestResult {
    let mut term = PtyStreamTerminal::new_empty("alt-scroll-links", 40, 6)?;
    assert!(
        !term.alternate_scroll_enabled(),
        "primary screen must not enable alternate scroll"
    );

    // Enter alt screen (less/man/git diff) without mouse reporting: alternate_scroll is enabled.
    term.screen_mut().feed_bytes(b"\x1b[?1049h");
    assert!(term.alternate_scroll_enabled());
    assert!(term.screen().alternate_scroll_enabled());

    // Mouse reporting (?1000/?1002/?1003) disables alternate_scroll so mouse wheel goes to app.
    for (enable, disable) in [
        (b"\x1b[?1000h".as_slice(), b"\x1b[?1000l".as_slice()),
        (b"\x1b[?1002h".as_slice(), b"\x1b[?1002l".as_slice()),
        (b"\x1b[?1003h".as_slice(), b"\x1b[?1003l".as_slice()),
    ] {
        term.screen_mut().feed_bytes(enable);
        assert!(!term.alternate_scroll_enabled());
        term.screen_mut().feed_bytes(disable);
        assert!(term.alternate_scroll_enabled());
    }

    // Explicit ?1007l disables ALTERNATE_SCROLL and ?1007h re-enables it.
    term.screen_mut().feed_bytes(b"\x1b[?1007l");
    assert!(!term.alternate_scroll_enabled());
    term.screen_mut().feed_bytes(b"\x1b[?1007h");
    assert!(term.alternate_scroll_enabled());

    // Leaving alt screen returns alternate_scroll_enabled() to false.
    term.screen_mut().feed_bytes(b"\x1b[?1049l");
    assert!(!term.alternate_scroll_enabled());

    // Tolerant Cmd+Click link identity checks:
    let mut screen = Vt100Screen::new(20, 6)?;
    screen.feed_bytes(
        concat!(
            "https://a.org/1234567890\r\n",
            "https://b.org https://b.org\r\n",
            "\x1b]8;;https://c.org\x07click\x1b]8;;\x07 \x1b]8;;https://c.org\x07again\x1b]8;;\x07",
        )
        .as_bytes(),
    );
    // Soft-wrapped URL across rows 0 and 1 resolves as the same target.
    assert!(screen.same_link_target((0, 0), (0, 12)));
    assert!(screen.same_link_target((0, 4), (1, 2)));
    assert!(!screen.same_link_target((0, 4), (1, 10)));

    // Two identical URLs on the same line (row 2) are distinct targets.
    assert!(screen.same_link_target((2, 0), (2, 10)));
    assert!(screen.same_link_target((2, 14), (2, 19)));
    assert!(!screen.same_link_target((2, 2), (2, 16)));

    // Same OSC-8 link matches across cells, but separate OSC-8 spans with the same URI do not.
    assert!(screen.same_link_target((4, 0), (4, 4)));
    assert!(screen.same_link_target((4, 6), (4, 10)));
    assert!(!screen.same_link_target((4, 1), (4, 7)));
    assert!(!screen.same_link_target((4, 1), (4, 5)));
    Ok(())
}
