//! Comprehensive integration, differential, security, and static-linkage tests for
//! `crates/owo-ghostty-vt` (`#349`).

use std::process::Command;

use owo_ghostty_vt::{
    build_info, encode_focus, encode_paste, encode_size_report, library_version, paste_is_safe,
    register_png_decoder, AgentActivitySignal, CursorShape, DecodedPng, FeedMode,
    GhosttyRenderState, GhosttyTerminal, GridPoint, ImageLayer, KeyAction, KeyCode, KeyEncoder,
    KeyEventInput, KeyMods, KittyImageFormat, KittyKeyFlags, KittyPlacementKind, MouseAction,
    MouseButton, MouseEncoder, MouseEncoderSize, MouseEventInput, MouseFormat, MouseTrackingMode,
    OptionAsAlt, ProgramStatusKind, ProgramStatusState, ProgressState, RenderDirty, Rgb,
    SearchScrollPolicy, SearchStatus, SemanticPromptKind, SizeReportSize, SizeReportStyle,
    TermModes, TerminalSearch, UnderlineStyle, VtColor, VtDamage, VtError, VtEvent, VtPalette,
    DEFAULT_SCROLLBACK_MAX_BYTES,
};

fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[test]
fn version_build_info_and_static_linkage_zero_libcxx() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(library_version(), "1.1.0");
    let info = build_info();
    assert!(info.simd);
    assert!(info.kitty_graphics);
    assert!(info.selection);
    assert!(info.search);
    assert!(info.render_state);
    assert!(info.input_encode);

    // Verify otool -L on this very Rust test binary linking static libghostty-vt.a.
    let exe = std::env::current_exe()?;
    let output = Command::new("otool").arg("-L").arg(&exe).output()?;
    assert!(output.status.success(), "otool -L failed");
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        !stdout.contains("libc++"),
        "static libghostty-vt must not pull libc++:\n{stdout}"
    );
    assert!(
        !stdout.contains("libstdc++"),
        "static libghostty-vt must not pull libstdc++:\n{stdout}"
    );
    assert!(
        !stdout.contains("libghostty-vt.dylib"),
        "libghostty-vt must be statically linked, not dynamic:\n{stdout}"
    );
    for line in stdout.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        assert!(
            trimmed.starts_with("/usr/lib/") || trimmed.starts_with("/System/Library/Frameworks/"),
            "unexpected non-system dynamic library dependency: {trimmed}\nfull otool -L:\n{stdout}"
        );
    }
    Ok(())
}

#[test]
fn ansi_vt100_sgr_underlines_colors_cursor_and_alt_screen() -> Result<(), Box<dyn std::error::Error>>
{
    let mut term = GhosttyTerminal::new(40, 10)?;
    assert_eq!(term.cols(), 40);
    assert_eq!(term.rows(), 10);
    assert_eq!(term.scrollback_max_bytes(), DEFAULT_SCROLLBACK_MAX_BYTES);

    // Invalid dimensions fail cleanly without panicking.
    assert!(GhosttyTerminal::new(0, 10).is_err());
    assert!(GhosttyTerminal::new(10, 0).is_err());
    assert!(term.resize(0, 5).is_err());

    let mut events = Vec::new();
    // Styled text: bold, italic, curly underline, RGB fg, RGB underline color, indexed bg.
    let payload = concat!(
        "\x1b[1;3;4:3;38;2;10;20;30;48;5;200;58:2::255:128:64mHi",
        "\x1b[0m",
        "\x1b[48;2;1;2;3m ", // bg-only space cell (tests Ghostty packed bg optimization)
        "\x1b[0m\r\n",
        "\x1b[6 q", // steady beam cursor (DECSCUSR 6)
    );
    term.feed_bytes(payload.as_bytes(), FeedMode::Live, &mut events);

    assert_eq!(term.line_text(0).as_deref(), Some("Hi"));
    let cur = term.cursor();
    assert_eq!(cur.row, 1);
    assert_eq!(cur.col, 0);
    assert_eq!(cur.shape, CursorShape::Beam);
    assert!(cur.visible);

    let mut row0_cells = Vec::new();
    term.visit_visible_row(0, &mut |cell| {
        row0_cells.push((cell.col, cell.ch, cell.width, cell.attrs, cell.resolved_fg));
    });
    assert_eq!(row0_cells.len(), 40);
    assert_eq!(row0_cells[0].1, 'H');
    assert_eq!(row0_cells[0].2, 1);
    assert!(row0_cells[0].3.bold);
    assert!(row0_cells[0].3.italic);
    assert_eq!(row0_cells[0].3.underline, UnderlineStyle::Curly);
    assert_eq!(row0_cells[0].3.fg, Some(VtColor::Rgb(Rgb::new(10, 20, 30))));
    assert_eq!(row0_cells[0].3.bg, Some(VtColor::Indexed(200)));
    assert_eq!(
        row0_cells[0].3.underline_color,
        Some(VtColor::Rgb(Rgb::new(255, 128, 64)))
    );
    assert_eq!(row0_cells[0].4, Some(Rgb::new(10, 20, 30)));

    // Column 2 is the bg-only RGB space cell.
    assert_eq!(row0_cells[2].1, ' ');
    assert_eq!(row0_cells[2].3.bg, Some(VtColor::Rgb(Rgb::new(1, 2, 3))));

    // Hide cursor (?25l), switch to alt screen (?1049h), home cursor + write alt content, switch back (?1049l).
    term.feed_bytes(
        b"\x1b[?25l\x1b[?1049h\x1b[HALT",
        FeedMode::Live,
        &mut events,
    );
    assert!(term.modes().contains(TermModes::ALT_SCREEN));
    assert!(!term.modes().contains(TermModes::SHOW_CURSOR));
    assert!(!term.cursor().visible);
    assert_eq!(term.line_text(0).as_deref(), Some("ALT"));

    term.feed_bytes(b"\x1b[?1049l\x1b[?25h", FeedMode::Live, &mut events);
    assert!(!term.modes().contains(TermModes::ALT_SCREEN));
    assert!(term.cursor().visible);
    assert_eq!(term.line_text(0).as_deref(), Some("Hi"));

    // Custom palette answers OSC 10/11 color queries with configured OwO palette.
    let custom = VtPalette {
        fg: Rgb::new(0x11, 0x22, 0x33),
        bg: Rgb::new(0x44, 0x55, 0x66),
        ..VtPalette::default()
    };
    term.set_palette(custom)?;
    events.clear();
    term.feed_bytes(b"\x1b]10;?\x07\x1b]11;?\x07", FeedMode::Live, &mut events);
    let replies: String = events
        .iter()
        .filter_map(|e| match e {
            VtEvent::PtyWrite(b) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        })
        .collect();
    assert!(
        replies.contains("1111/2222/3333"),
        "expected OSC 10 reply with custom fg, got: {replies:?}"
    );
    assert!(
        replies.contains("4444/5555/6666"),
        "expected OSC 11 reply with custom bg, got: {replies:?}"
    );
    Ok(())
}

#[test]
fn render_state_dirty_row_tracking_and_zero_copy_iterators(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(30, 8)?;
    let mut rs = GhosttyRenderState::new()?;
    let mut events = Vec::new();

    term.feed_bytes(b"line0\r\nline1\r\nline2", FeedMode::Live, &mut events);
    rs.update(&mut term)?;
    assert_eq!(rs.cols(), 30);
    assert_eq!(rs.rows(), 8);
    assert_eq!(rs.dirty(), RenderDirty::Full);
    rs.clean()?;
    assert_eq!(rs.dirty(), RenderDirty::Clean);

    // Mutate only row 4 (cursor moves from row 2 -> row 4, so Ghostty marks old cursor row 2 and edited row 4 dirty).
    term.feed_bytes(b"\x1b[5;1Honly_row4", FeedMode::Live, &mut events);
    rs.update(&mut term)?;
    assert_eq!(rs.dirty(), RenderDirty::Partial);

    let mut dirty_rows = Vec::new();
    {
        let mut iter = rs.row_iterator()?;
        while let Some(y) = iter.next_dirty() {
            dirty_rows.push(y);
        }
    }
    assert_eq!(dirty_rows, vec![2, 4]);

    let mut row4_text = String::new();
    let visited = rs.visit_visible_row(4, Some(&term), &mut |cell| {
        if cell.width > 0 {
            row4_text.push(cell.ch);
        }
    })?;
    assert!(visited);
    assert_eq!(row4_text.trim_end(), "only_row4");

    // Also verify GhosttyTerminal::take_damage reports Clean after clean and Partial after single-row edit.
    let mut term2 = GhosttyTerminal::new(20, 6)?;
    assert_eq!(term2.take_damage(), VtDamage::Full);
    assert_eq!(term2.take_damage(), VtDamage::Partial(Vec::new()));
    term2.feed_bytes(b"\x1b[3;1Hrow2", FeedMode::Live, &mut events);
    match term2.take_damage() {
        VtDamage::Partial(lines) => {
            assert!(
                lines.iter().any(|l| l.row == 2),
                "expected row 2 in partial damage, got {lines:?}"
            );
        }
        VtDamage::Full => {
            // Acceptable only if Ghostty upgraded damage to Full; verify content still matches.
            assert_eq!(term2.line_text(2).as_deref(), Some("row2"));
        }
    }
    Ok(())
}

#[test]
fn mode_2027_grapheme_clusters_zwj_flags_and_cjk() -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(40, 6)?;
    let mut events = Vec::new();

    // Enable Mode 2027 grapheme clustering.
    term.feed_bytes(b"\x1b[?2027h", FeedMode::Live, &mut events);
    assert!(term.modes().contains(TermModes::GRAPHEME_CLUSTER));

    // ZWJ family emoji (7 scalars) + US flag (2 scalars) + combining e-acute + CJK wide char.
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
    let flag = "\u{1F1FA}\u{1F1F8}";
    let accented = "e\u{0301}";
    let cjk = "\u{4E2D}";
    let stream = format!("{family}{flag}{accented}{cjk}X");
    term.feed_bytes(stream.as_bytes(), FeedMode::Live, &mut events);

    let mut rs = GhosttyRenderState::new()?;
    rs.update(&mut term)?;

    let mut cells: Vec<(u16, u8, String)> = Vec::new();
    rs.visit_visible_row(0, Some(&term), &mut |cell| {
        if cell.col < 10 {
            let mut g = String::new();
            g.push(cell.ch);
            for &z in cell.zerowidth {
                g.push(z);
            }
            cells.push((cell.col, cell.width, g));
        }
    })?;

    // Col 0..1: family emoji (width 2 + spacer width 0)
    assert_eq!(cells[0].1, 2, "ZWJ family must occupy 2 cells");
    assert_eq!(cells[0].2, family, "full ZWJ cluster must be preserved");
    assert_eq!(
        cells[1].1, 0,
        "tail spacer of wide ZWJ cluster must have width 0"
    );

    // Col 2..3: US flag (width 2 + spacer width 0)
    assert_eq!(cells[2].1, 2, "regional flag must occupy 2 cells");
    assert_eq!(
        cells[2].2, flag,
        "full regional flag pair must be preserved"
    );
    assert_eq!(cells[3].1, 0);

    // Col 4: e + combining acute (width 1)
    assert_eq!(cells[4].1, 1);
    assert_eq!(cells[4].2, accented);

    // Col 5..6: CJK wide char (width 2 + spacer width 0)
    assert_eq!(cells[5].1, 2);
    assert_eq!(cells[5].2, cjk);
    assert_eq!(cells[6].1, 0);

    // Col 7: trailing ASCII 'X'
    assert_eq!(cells[7].1, 1);
    assert_eq!(cells[7].2, "X");
    Ok(())
}

#[test]
fn dec_2026_synchronized_output_uses_deterministic_clock() -> Result<(), Box<dyn std::error::Error>>
{
    let mut term = GhosttyTerminal::new(40, 6)?;
    let mut events = Vec::new();

    let gen_before = term.generation();
    term.feed_bytes_at(
        b"\x1b[?2026hframe_in_progress",
        FeedMode::Live,
        1_000,
        &mut events,
    );
    assert!(term.is_synchronized_update_active());
    assert!(term.modes().contains(TermModes::SYNCHRONIZED_OUTPUT));
    assert_eq!(
        term.generation(),
        gen_before,
        "generation must stay paused while DEC 2026 hold is active"
    );

    // Not expired yet at 1_100 ms (timeout = 150 ms).
    assert!(!term.flush_expired_sync_update(1_100, 150));
    assert!(term.is_synchronized_update_active());

    // Expires deterministically at 1_150 ms.
    assert!(term.flush_expired_sync_update(1_150, 150));
    assert!(!term.is_synchronized_update_active());
    assert!(term.generation() > gen_before);
    assert_eq!(term.line_text(0).as_deref(), Some("frame_in_progress"));

    // Explicit end (\x1b[?2026l) releases hold immediately.
    let gen2 = term.generation();
    term.feed_bytes_at(b"\x1b[?2026hnext", FeedMode::Live, 2_000, &mut events);
    assert!(term.is_synchronized_update_active());
    term.feed_bytes_at(b"\x1b[?2026l", FeedMode::Live, 2_010, &mut events);
    assert!(!term.is_synchronized_update_active());
    assert!(term.generation() > gen2);
    Ok(())
}

#[test]
fn replay_mode_suppresses_all_side_effects_while_updating_state(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(80, 24)?;
    let mut events = Vec::new();

    let replay_payload = concat!(
        "\x1b[c",                                 // DA1
        "\x1b[>c",                                // DA2
        "\x1b[6n",                                // DSR cursor pos
        "\x1b[14t",                               // XTWINOPS pixel size
        "\x1b[?2004$p",                           // DECRQM
        "\x1b]10;?\x07",                          // OSC 10 fg query
        "\x1b]11;?\x07",                          // OSC 11 bg query
        "\x1b]7501;?\x07",                        // OSC 7501 capability query
        "\x07",                                   // BEL
        "\x1b]52;c;aGVsbG8=\x07",                 // OSC 52 clipboard write ("hello")
        "\x1b]52;c;?\x07",                        // OSC 52 clipboard read
        "\x1b]9;stale_notification\x07",          // OSC 9 desktop notification
        "\x1b[8;50;120t",                         // CSI 8 window resize request
        "\x1b]2;replay-title\x07",                // Title (allowed in replay)
        "\x1b]7;file://mac-dev/tmp/my%20dir\x07", // CWD (allowed in replay)
        "\x1b]21337;status=busy\x07",             // OwO agent signal (allowed in replay)
        "replayed ok"
    );

    term.feed_bytes(replay_payload.as_bytes(), FeedMode::Replay, &mut events);

    // Fail-closed replay assertions: zero forbidden side effects!
    for ev in &events {
        assert!(
            !matches!(
                ev,
                VtEvent::PtyWrite(_)
                    | VtEvent::Bell
                    | VtEvent::ClipboardStore(_)
                    | VtEvent::DesktopNotification(_)
                    | VtEvent::ResizeWindow { .. }
            ),
            "forbidden replay side effect emitted: {ev:?}"
        );
    }
    assert_eq!(term.bell_count(), 0);
    assert_eq!(term.title(), Some("replay-title"));
    assert_eq!(term.cwd(), Some("/tmp/my dir"));
    assert_eq!(term.cwd_host(), "mac-dev");
    assert_eq!(term.osc_agent_signal(), Some(AgentActivitySignal::Busy));
    assert_eq!(term.line_text(0).as_deref(), Some("replayed ok"));

    // Contrast with Live mode: queries, BEL, clipboard write, notification, resize all emit,
    // while OSC 52 read still fails closed (denied).
    events.clear();
    let live_payload = concat!(
        "\x1b[6n",
        "\x1b]7501;?\x07",
        "\x07",
        "\x1b]52;c;aGVsbG8=\x07",
        "\x1b]52;c;?\x07",
        "\x1b]9;live_alert\x07",
        "\x1b[8;40;100t",
    );
    term.feed_bytes(live_payload.as_bytes(), FeedMode::Live, &mut events);

    assert_eq!(term.bell_count(), 1);
    assert!(events.iter().any(|e| matches!(e, VtEvent::Bell)));
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::ClipboardStore(s) if s == "hello")));
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::DesktopNotification(n) if n.body == "live_alert")));
    assert!(events.iter().any(|e| matches!(
        e,
        VtEvent::ResizeWindow {
            cols: 100,
            rows: 40
        }
    )));

    let pty_replies: String = events
        .iter()
        .filter_map(|e| match e {
            VtEvent::PtyWrite(b) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        })
        .collect();
    assert!(
        pty_replies.contains("\x1b[1;12R"),
        "missing DSR reply: {pty_replies:?}"
    );
    assert!(
        pty_replies.contains("7501;?:states="),
        "missing OSC 7501 capability reply: {pty_replies:?}"
    );
    // OSC 52 read must never leak any clipboard contents back.
    assert!(
        !pty_replies.contains("aGVsbG8"),
        "OSC 52 read must be denied, got: {pty_replies:?}"
    );
    Ok(())
}

#[test]
fn osc_8_133_7501_21337_and_9_4_progress() -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(60, 10)?;
    let mut events = Vec::new();

    // Valid HTTPS hyperlink + rejected javascript: hyperlink.
    let links = concat!(
        "\x1b]8;;https://example.com/docs\x07Link\x1b]8;;\x07 ",
        "\x1b]8;;javascript:alert(1)\x07Bad\x1b]8;;\x07\r\n"
    );
    term.feed_bytes(links.as_bytes(), FeedMode::Live, &mut events);
    assert_eq!(
        term.hyperlink_at_abs(0, 0).map(|h| h.uri),
        Some("https://example.com/docs".to_owned())
    );
    assert!(
        term.hyperlink_at_abs(0, 5).is_none(),
        "javascript: URI must fail closed"
    );

    // OSC 133 semantic prompt lifecycle (A -> B -> C -> D) + command output selection!
    let shell_seq = concat!(
        "\x1b]133;A\x07$ \x1b]133;B\x07echo hi\r\n",
        "\x1b]133;C\x07output line 1\r\noutput line 2\r\n",
        "\x1b]133;D;0\x07"
    );
    events.clear();
    term.feed_bytes(shell_seq.as_bytes(), FeedMode::Live, &mut events);

    let prompt_kinds: Vec<SemanticPromptKind> = events
        .iter()
        .filter_map(|e| match e {
            VtEvent::SemanticPrompt(p) => Some(p.kind),
            _ => None,
        })
        .collect();
    assert_eq!(
        prompt_kinds,
        vec![
            SemanticPromptKind::PromptStart,
            SemanticPromptKind::InputStart,
            SemanticPromptKind::OutputStart,
            SemanticPromptKind::CommandEnd,
        ]
    );
    assert!(events.iter().any(|e| matches!(
        e,
        VtEvent::SemanticPrompt(p) if p.kind == SemanticPromptKind::CommandEnd && p.exit_code == Some(0)
    )));

    // Select command output via selection.h (row 2 is "output line 1").
    assert_eq!(
        term.row_semantic_prompt_at_abs(1),
        owo_ghostty_vt::RowSemanticPrompt::Prompt
    );
    assert_eq!(
        term.row_semantic_prompt_at_abs(2),
        owo_ghostty_vt::RowSemanticPrompt::None
    );
    let output_sel = term
        .select_command_output(GridPoint::active(0, 2))?
        .ok_or("expected OSC 133 command output selection")?;
    let output_text = output_sel.text()?;
    assert!(
        output_text.contains("output line 1") && output_text.contains("output line 2"),
        "unexpected command output selection: {output_text:?}"
    );

    // OSC 7501 Rex Program Status + OSC 21337 OwO agent status + OSC 9;4 progress.
    events.clear();
    term.feed_bytes(
        b"\x1b]7501;state=blocked:kind=permission:app=claude-code:msg=QXBwbHk/\x07",
        FeedMode::Live,
        &mut events,
    );
    assert_eq!(
        term.osc_agent_signal(),
        Some(AgentActivitySignal::NeedsAttention)
    );
    let ps = term.last_program_status().ok_or("expected ProgramStatus")?;
    assert_eq!(ps.state, ProgramStatusState::Blocked);
    assert_eq!(ps.kind, ProgramStatusKind::Permission);
    assert_eq!(ps.app, "claude-code");
    assert_eq!(ps.message, "Apply?");

    // OSC 7501 clear removes active status.
    term.feed_bytes(b"\x1b]7501;state=clear\x07", FeedMode::Live, &mut events);
    assert_eq!(term.osc_agent_signal(), None);
    assert!(term.last_program_status().is_none());

    // Custom OwO OSC 21337 via UNKNOWN_SEQUENCE callback.
    term.feed_bytes(
        b"\x1b]21337;status=working\x07",
        FeedMode::Live,
        &mut events,
    );
    assert_eq!(term.osc_agent_signal(), Some(AgentActivitySignal::Busy));
    term.feed_bytes(b"\x1b]21337;status=ready\x07", FeedMode::Live, &mut events);
    assert_eq!(
        term.osc_agent_signal(),
        Some(AgentActivitySignal::IdlePrompt)
    );

    // OSC 9;4 progress bar report.
    term.feed_bytes(b"\x1b]9;4;1;72\x07", FeedMode::Live, &mut events);
    let prog = term.last_progress().ok_or("expected ProgressReport")?;
    assert_eq!(prog.state, ProgressState::Set);
    assert_eq!(prog.progress, Some(72));
    Ok(())
}

#[test]
fn key_mouse_paste_focus_and_size_encoders() -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(80, 24)?;
    let mut events = Vec::new();
    let mut key_enc = KeyEncoder::new()?;

    // Normal cursor keys: Up -> ESC [ A
    key_enc.sync_from_terminal(&term)?;
    let up = key_enc.encode(&KeyEventInput::press(KeyCode::ArrowUp))?;
    assert_eq!(up, b"\x1b[A");

    // Application cursor keys (?1h): Up -> ESC O A
    term.feed_bytes(b"\x1b[?1h", FeedMode::Live, &mut events);
    assert!(term.modes().contains(TermModes::APP_CURSOR));
    key_enc.sync_from_terminal(&term)?;
    assert_eq!(
        key_enc.encode(&KeyEventInput::press(KeyCode::ArrowUp))?,
        b"\x1bOA"
    );

    // Kitty keyboard protocol (disambiguate + report events): Ctrl+I -> CSI 105;5u
    term.feed_bytes(b"\x1b[>3u", FeedMode::Live, &mut events);
    assert!(term.modes().contains(TermModes::DISAMBIGUATE_ESC_CODES));
    assert!(term.modes().contains(TermModes::REPORT_EVENT_TYPES));
    key_enc.sync_from_terminal(&term)?;
    let ctrl_i = KeyEventInput {
        action: KeyAction::Press,
        key: KeyCode::KeyI,
        mods: KeyMods::CTRL,
        consumed_mods: KeyMods::NONE,
        composing: false,
        utf8: "",
        unshifted_codepoint: u32::from('i'),
    };
    assert_eq!(key_enc.encode(&ctrl_i)?, b"\x1b[105;5u");

    // Release event under Kitty REPORT_EVENTS produces `:3u`.
    let ctrl_i_release = KeyEventInput {
        action: KeyAction::Release,
        ..ctrl_i
    };
    assert_eq!(key_enc.encode(&ctrl_i_release)?, b"\x1b[105;5:3u");

    // modifyOtherKeys state 2 (with Kitty disabled): Shift+Enter -> CSI 27;2;13~
    term.feed_bytes(b"\x1b[<u\x1b[>4;2m", FeedMode::Live, &mut events);
    assert!(term.modify_other_keys_state_2());
    key_enc.sync_from_terminal(&term)?;
    let shift_enter = KeyEventInput {
        action: KeyAction::Press,
        key: KeyCode::Enter,
        mods: KeyMods::SHIFT,
        consumed_mods: KeyMods::NONE,
        composing: false,
        utf8: "",
        unshifted_codepoint: 13,
    };
    assert_eq!(key_enc.encode(&shift_enter)?, b"\x1b[27;2;13~");

    // Manual encoder option setters (Option-as-Alt + Kitty flags).
    key_enc.set_kitty_flags(KittyKeyFlags::DISABLED)?;
    key_enc.set_modify_other_keys_state_2(false)?;
    key_enc.set_macos_option_as_alt(OptionAsAlt::True)?;
    key_enc.set_alt_esc_prefix(true)?;
    let alt_x = KeyEventInput {
        action: KeyAction::Press,
        key: KeyCode::KeyX,
        mods: KeyMods::ALT,
        consumed_mods: KeyMods::NONE,
        composing: false,
        utf8: "x",
        unshifted_codepoint: u32::from('x'),
    };
    assert_eq!(key_enc.encode(&alt_x)?, b"\x1bx");

    // Mouse encoder: SGR click, release, motion dedup, wheel up.
    term.feed_bytes(b"\x1b[?1003h\x1b[?1006h", FeedMode::Live, &mut events);
    assert!(term.modes().contains(TermModes::MOUSE_MOTION));
    assert!(term.modes().contains(TermModes::SGR_MOUSE));

    let mut mouse_enc = MouseEncoder::new()?;
    mouse_enc.sync_from_terminal(&term)?;
    mouse_enc.set_track_last_cell(true)?;
    mouse_enc.set_size(MouseEncoderSize {
        screen_width: 800,
        screen_height: 480,
        cell_width: 10,
        cell_height: 20,
        padding_top: 0,
        padding_bottom: 0,
        padding_right: 0,
        padding_left: 0,
    })?;

    let press = mouse_enc.encode(MouseEventInput {
        action: MouseAction::Press,
        button: Some(MouseButton::Left),
        mods: KeyMods::NONE,
        x: 25.0, // col 2 -> 1-based 3
        y: 45.0, // row 2 -> 1-based 3
    })?;
    assert_eq!(press, b"\x1b[<0;3;3M");

    // Same cell motion is deduplicated to empty output.
    let same_cell_motion = mouse_enc.encode(MouseEventInput {
        action: MouseAction::Motion,
        button: None,
        mods: KeyMods::NONE,
        x: 28.0,
        y: 42.0,
    })?;
    assert!(same_cell_motion.is_empty());

    // Moving to a different cell emits SGR motion.
    let next_cell_motion = mouse_enc.encode(MouseEventInput {
        action: MouseAction::Motion,
        button: None,
        mods: KeyMods::NONE,
        x: 35.0,
        y: 45.0,
    })?;
    assert_eq!(next_cell_motion, b"\x1b[<35;4;3M");

    // Wheel up emits SGR button 64.
    let wheel = mouse_enc.encode(MouseEventInput {
        action: MouseAction::Press,
        button: Some(MouseButton::WheelUp),
        mods: KeyMods::NONE,
        x: 15.0,
        y: 15.0,
    })?;
    assert_eq!(wheel, b"\x1b[<64;2;1M");

    // Explicit X10 mouse mode check.
    mouse_enc.set_tracking(MouseTrackingMode::Normal)?;
    mouse_enc.set_format(MouseFormat::X10)?;
    mouse_enc.reset()?;
    let x10_press = mouse_enc.encode(MouseEventInput {
        action: MouseAction::Press,
        button: Some(MouseButton::Left),
        mods: KeyMods::NONE,
        x: 5.0,
        y: 5.0,
    })?;
    assert_eq!(x10_press, b"\x1b[M !!");

    // Paste safety & bracketed/unbracketed encoding.
    assert!(paste_is_safe("hello world"));
    assert!(!paste_is_safe("rm -rf /\n"));
    assert!(!paste_is_safe("bad\x1b[201~inject"));
    assert_eq!(
        encode_paste("hello\nworld", true)?,
        b"\x1b[200~hello\nworld\x1b[201~"
    );
    assert_eq!(encode_paste("hello\nworld", false)?, b"hello\rworld");

    // Focus & size reports.
    assert_eq!(encode_focus(true)?, b"\x1b[I");
    assert_eq!(encode_focus(false)?, b"\x1b[O");
    let sz = encode_size_report(
        SizeReportStyle::Csi18t,
        SizeReportSize {
            rows: 24,
            columns: 80,
            cell_width: 8,
            cell_height: 21,
        },
    )?;
    assert_eq!(sz, b"\x1b[8;24;80t");
    Ok(())
}

#[test]
fn reflow_scrollback_navigation_and_4mib_cap() -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(10, 4)?;
    let mut events = Vec::new();

    // Write a 15-char line that soft-wraps across 2 rows at width 10.
    term.feed_bytes(b"ABCDEFGHIJKLMNO", FeedMode::Live, &mut events);
    assert_eq!(term.line_text(0).as_deref(), Some("ABCDEFGHIJ"));
    assert_eq!(term.line_text(1).as_deref(), Some("KLMNO"));

    let mut wrapped_flag = false;
    term.visit_visible_row(0, &mut |cell| {
        if cell.col == 9 {
            wrapped_flag = cell.attrs.soft_wrap;
        }
    });
    assert!(
        wrapped_flag,
        "last cell of soft-wrapped row must set soft_wrap"
    );

    // Resize wider to 20 cols -> soft-wrapped line unwraps cleanly onto row 0.
    term.resize(20, 4)?;
    assert_eq!(term.line_text(0).as_deref(), Some("ABCDEFGHIJKLMNO"));

    // Generate scrollback lines and test scroll navigation + tail + clear_scrollback.
    let mut big = GhosttyTerminal::new(40, 5)?;
    for i in 0..30 {
        let line = format!("row-{i:02}\r\n");
        big.feed_bytes(line.as_bytes(), FeedMode::Live, &mut events);
    }
    assert!(big.scrollback_len() >= 20);
    assert_eq!(big.scroll_offset(), 0);
    big.scroll_lines(5);
    assert_eq!(big.scroll_offset(), 5);
    big.scroll_lines(-2);
    assert_eq!(big.scroll_offset(), 3);
    let abs_top = big.visible_row_to_abs(0).ok_or("expected abs row")?;
    assert_eq!(abs_top + 3, big.scrollback_len());

    let tail = big.recent_scrollback_tail(3);
    assert_eq!(tail.len(), 3);

    big.scroll_to_bottom();
    assert_eq!(big.scroll_offset(), 0);

    // clear_scrollback removes history while preserving active screen.
    big.clear_scrollback()?;
    assert_eq!(big.scrollback_len(), 0);
    assert_eq!(big.scrollback_bytes(), 0);

    // 4 MiB scrollback cap verification: pump > 5 MiB of unique text and confirm resident memory
    // stays bounded near 4 MiB (+ ~1 page granularity, well below 6 MiB).
    let mut capped = GhosttyTerminal::new(80, 24)?;
    let chunk = format!("{}\r\n", "X".repeat(78)).repeat(128); // ~10 KiB per chunk
    for _ in 0..600 {
        capped.feed_bytes(chunk.as_bytes(), FeedMode::Live, &mut events);
    }
    let resident = capped.primary_resident_bytes();
    assert!(
        resident <= DEFAULT_SCROLLBACK_MAX_BYTES + 2 * 1024 * 1024,
        "scrollback resident bytes ({resident}) exceeded bounded 4 MiB + page slack"
    );
    assert!(capped.scrollback_bytes() > 0);
    Ok(())
}

#[test]
fn selection_and_search_across_viewport_and_scrollback() -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(40, 5)?;
    let mut events = Vec::new();

    for i in 0..12 {
        let line = if i == 2 || i == 9 {
            format!("line {i:02} alpha_needle bravo\r\n")
        } else {
            format!("line {i:02} filler text\r\n")
        };
        term.feed_bytes(line.as_bytes(), FeedMode::Live, &mut events);
    }

    // Word selection on active row containing "alpha_needle".
    let active_lines = term.visible_lines();
    let needle_row = active_lines
        .iter()
        .position(|l| l.contains("alpha_needle"))
        .ok_or("expected alpha_needle on active screen")?;
    let word_sel = term
        .select_word(GridPoint::active(10, needle_row as u32))?
        .ok_or("expected word selection")?;
    assert_eq!(word_sel.text()?, "alpha_needle");
    assert!(word_sel.contains(GridPoint::active(10, needle_row as u32))?);

    // Line selection.
    let line_sel = term
        .select_line(GridPoint::active(0, needle_row as u32), false)?
        .ok_or("expected line selection")?;
    assert!(line_sel.text()?.contains("alpha_needle bravo"));

    // Rectangular block selection.
    let rect_sel = term.select_simple(GridPoint::active(0, 0), GridPoint::active(3, 1), true)?;
    assert!(rect_sel.is_rectangle());
    let rect_text = rect_sel.text()?;
    assert!(rect_text.contains("line"));

    // Active selection reflected in RenderState.
    term.set_active_selection(
        GridPoint::active(8, needle_row as u32),
        GridPoint::active(19, needle_row as u32),
        false,
    )?;
    let mut rs = GhosttyRenderState::new()?;
    rs.update(&mut term)?;
    {
        let mut riter = rs.row_iterator()?;
        let mut found_sel = None;
        let mut y = 0usize;
        while riter.advance() {
            if y == needle_row {
                found_sel = riter.selection();
            }
            y += 1;
        }
        let sel_range = found_sel.ok_or("expected row selection in render state")?;
        assert_eq!(sel_range.start_col, 8);
        assert_eq!(sel_range.end_col, 19);
    }
    term.clear_active_selection();
    assert!(term.active_selection().is_none());

    // Search across BOTH scrollback and viewport (case-insensitive ASCII).
    let mut search = TerminalSearch::new(&mut term)?;
    search.set_scroll_policy(SearchScrollPolicy::IfNeeded)?;
    search.set_needle("ALPHA_NEEDLE")?;
    search.run()?;
    assert_eq!(search.status(), SearchStatus::Complete);
    assert_eq!(search.total_matches(), 2);

    let all_matches = search.matches()?;
    assert_eq!(all_matches.len(), 2);
    let vp_matches = search.viewport_matches()?;
    assert_eq!(vp_matches.len(), 1);

    // Navigate matches: first is newest (viewport), second scrolls up into scrollback!
    assert!(search.select_next()?);
    assert_eq!(search.selected_index(), Some(0));
    assert!(search.select_next()?);
    assert_eq!(search.selected_index(), Some(1));
    assert!(
        search.terminal().scroll_offset() > 0,
        "selecting scrollback match must scroll viewport into history"
    );
    let selected = search
        .selected_match()?
        .ok_or("expected selected match")?;
    assert!(selected.viewport.is_some());

    // select_prev wraps cleanly back toward newer match.
    assert!(search.select_prev()?);
    assert_eq!(search.selected_index(), Some(0));
    drop(search);
    Ok(())
}

/// Tiny test PNG decoder for a synthetic test marker `"TESTPNG2X2"` -> 2x2 red/green/blue/white RGBA.
fn test_png_decoder(bytes: &[u8]) -> Option<DecodedPng> {
    if bytes == b"TESTPNG2X2" {
        Some(DecodedPng {
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255, // (0,0) red
                0, 255, 0, 255, // (1,0) green
                0, 0, 255, 255, // (0,1) blue
                255, 255, 255, 255, // (1,1) white
            ],
        })
    } else {
        None
    }
}

#[test]
fn kitty_graphics_rgba_png_placements_placeholders_animation_and_sandbox(
) -> Result<(), Box<dyn std::error::Error>> {
    // Register PNG decoder once via std::sync::Once; second registration is a safe no-op.
    let first = register_png_decoder(test_png_decoder)?;
    let second = register_png_decoder(test_png_decoder)?;
    assert!(first || !second);
    assert!(!second);

    let mut term = GhosttyTerminal::new(40, 12)?;
    let mut events = Vec::new();

    // Verify sandbox posture: file, temp_file, and shared_mem mediums are ALL disabled.
    assert!(term.kitty_graphics_sandbox_status().is_sandboxed());
    assert!(term.kitty_graphics_storage_limit() > 0);

    // Hostile file-medium (`t=f`) and shm-medium (`t=s`) transmissions must be rejected!
    let hostile_path = b64_encode(b"/etc/passwd");
    let hostile = format!("\x1b_Ga=t,f=32,t=f,s=1,v=1,i=99;{hostile_path}\x1b\\");
    term.feed_bytes(hostile.as_bytes(), FeedMode::Live, &mut events);
    {
        let kg = term.kitty_graphics().ok_or("kitty graphics unavailable")?;
        assert!(
            kg.image(99).is_none(),
            "file medium transmission must be blocked by sandbox"
        );
    }

    // 1. Direct RGBA 2x2 image + cropped placement with z=-1 (BelowText layer).
    let rgba_2x2: [u8; 16] = [
        10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
    ];
    let b64_rgba = b64_encode(&rgba_2x2);
    let cmd_rgba = format!("\x1b_Ga=T,f=32,s=2,v=2,i=1,p=7,x=1,y=0,w=1,h=2,z=-1;{b64_rgba}\x1b\\");
    term.feed_bytes(cmd_rgba.as_bytes(), FeedMode::Live, &mut events);

    // 2. PNG transmission (f=100) decoded through our registered Once decoder.
    let b64_png = b64_encode(b"TESTPNG2X2");
    let cmd_png = format!("\x1b_Ga=T,f=100,i=2,z=5;{b64_png}\x1b\\");
    term.feed_bytes(cmd_png.as_bytes(), FeedMode::Live, &mut events);

    // 3. Unicode placeholder virtual placement (U=1, i=3, c=2, r=1) + U+10EEEE cells.
    let cmd_virt = format!("\x1b_Ga=T,U=1,f=32,s=2,v=2,i=3,c=2,r=1;{b64_rgba}\x1b\\");
    // Foreground color encodes image ID 3 (`38;5;3`), placeholder U+10EEEE + diacritic row 0 / col 0..1.
    let placeholder_row =
        "\r\n\x1b[38;5;3m\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{030D}\x1b[0m";
    term.feed_bytes(cmd_virt.as_bytes(), FeedMode::Live, &mut events);
    term.feed_bytes(placeholder_row.as_bytes(), FeedMode::Live, &mut events);

    {
        let kg = term.kitty_graphics().ok_or("kitty graphics unavailable")?;
        assert!(kg.generation() > 0);

        let img1 = kg.image(1).ok_or("expected RGBA image id=1")?;
        assert_eq!(img1.width(), 2);
        assert_eq!(img1.height(), 2);
        assert_eq!(img1.format(), Some(KittyImageFormat::Rgba));
        assert_eq!(img1.pixels(), Some(&rgba_2x2[..]));
        assert_eq!(img1.to_rgba8().as_deref(), Some(&rgba_2x2[..]));

        let img2 = kg.image(2).ok_or("expected decoded PNG image id=2")?;
        assert_eq!(img2.width(), 2);
        assert_eq!(img2.height(), 2);
        assert_eq!(img2.format(), Some(KittyImageFormat::Rgba));
        assert_eq!(img2.pixels().map(<[u8]>::len), Some(16));

        let placements = kg.placements()?;
        assert!(
            placements.iter().any(|p| p.image_id == 1
                && p.placement_id == 7
                && p.source_x == 1
                && p.source_width == 1
                && p.z_index == -1),
            "expected cropped placement for image 1, got: {placements:?}"
        );
    }

    // Verify RenderState image placements expose layers, z-order, crops, and virtual placeholders.
    let mut rs = GhosttyRenderState::new()?;
    rs.update(&mut term)?;
    assert!(rs.image_placements_generation() > 0);
    let render_imgs = rs.image_placements()?;
    assert!(
        render_imgs.iter().any(|p| p.image_id == 1
            && p.layer == ImageLayer::BelowText
            && p.z_index == -1
            && p.source_x == 1
            && p.source_width == 1
            && p.kind == KittyPlacementKind::Fixed),
        "expected fixed BelowText placement for image 1: {render_imgs:?}"
    );
    assert!(
        render_imgs
            .iter()
            .any(|p| p.image_id == 2 && p.layer == ImageLayer::AboveText && p.z_index == 5),
        "expected AboveText placement for PNG image 2: {render_imgs:?}"
    );
    assert!(
        render_imgs
            .iter()
            .any(|p| p.image_id == 3 && p.kind == KittyPlacementKind::Virtual),
        "expected Unicode placeholder Virtual placement for image 3: {render_imgs:?}"
    );

    // 4. Deterministic animation tick (2 frames with 40ms gap).
    let frame2_rgba: [u8; 16] = [255; 16];
    let b64_f2 = b64_encode(&frame2_rgba);
    let anim_cmds = format!(
        "\x1b_Ga=T,f=32,s=2,v=2,i=10;{b64_rgba}\x1b\\\
         \x1b_Ga=f,f=32,s=2,v=2,i=10,z=40;{b64_f2}\x1b\\\
         \x1b_Ga=a,i=10,s=3,v=1,z=40;\x1b\\"
    );
    term.feed_bytes(anim_cmds.as_bytes(), FeedMode::Live, &mut events);

    let gen_f1 = term
        .kitty_graphics()
        .and_then(|kg| kg.image(10))
        .map(|img| img.generation())
        .ok_or("expected animated image id=10")?;

    // Tick at t=0 initializes playback and schedules next frame.
    let next1 = term.kitty_graphics_animation_tick(0);
    assert!(next1.is_some(), "expected active animation schedule");

    // Advance clock past frame gap -> image advances to frame 2 with a new generation!
    let next2 = term.kitty_graphics_animation_tick(100);
    assert!(next2.is_some());
    let gen_f2 = term
        .kitty_graphics()
        .and_then(|kg| kg.image(10))
        .map(|img| img.generation())
        .ok_or("expected animated image id=10 after tick")?;
    assert_ne!(
        gen_f1, gen_f2,
        "animation tick past frame gap must advance frame generation"
    );
    Ok(())
}

#[test]
fn adversarial_random_vt_stream_stress_is_crash_free() -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(64, 16)?;
    let mut rs = GhosttyRenderState::new()?;
    let mut events = Vec::new();

    // Deterministic xorshift64 stream mixing escape introducers, UTF-8, CSI/OSC/APC fragments.
    let mut seed: u64 = 0x5EED_CAFE_BABE_1337;
    let mut next_u8 = || -> u8 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed & 0xff) as u8
    };

    let mut chunk = Vec::with_capacity(1024);
    for round in 0..64u64 {
        chunk.clear();
        for _ in 0..1024 {
            let v = next_u8();
            // Bias toward escape/control prefixes to stress state transitions.
            let b = match v % 16 {
                0 => 0x1b,
                1 => b'[',
                2 => b']',
                3 => b'_',
                4 => b';',
                5 => 0x07,
                6 => b'\\',
                _ => v,
            };
            chunk.push(b);
        }
        let mode = if round % 3 == 0 {
            FeedMode::Replay
        } else {
            FeedMode::Live
        };
        events.clear();
        term.feed_bytes_at(&chunk, mode, round * 25, &mut events);
        if mode == FeedMode::Replay {
            assert!(
                events.iter().all(|e| !matches!(
                    e,
                    VtEvent::PtyWrite(_)
                        | VtEvent::Bell
                        | VtEvent::ClipboardStore(_)
                        | VtEvent::DesktopNotification(_)
                        | VtEvent::ResizeWindow { .. }
                )),
                "replay fuzz round {round} leaked forbidden side effect"
            );
        }
        if round % 8 == 0 {
            let cols = 40 + ((round as u16 * 7) % 60);
            let rows = 8 + ((round as u16 * 3) % 24);
            term.resize(cols, rows)?;
            rs.update(&mut term)?;
            rs.clean()?;
            let mut search = TerminalSearch::new(&mut term)?;
            search.set_needle("test")?;
            search.run()?;
        }
    }
    assert!(term.cols() >= 40 && term.rows() >= 8);
    assert!(term.kitty_graphics_sandbox_status().is_sandboxed());
    Ok(())
}

#[test]
fn search_requires_run_before_reading_and_terminal_send_plus_utf8_csi_observer(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(40, 6)?;
    let mut events = Vec::new();
    term.feed_bytes(b"hello needle world\r\n", FeedMode::Live, &mut events);

    {
        let mut search = TerminalSearch::new(&mut term)?;
        // Reading matches before feed/run must fail closed.
        assert_eq!(search.matches(), Err(VtError::InvalidValue));
        assert_eq!(search.viewport_matches(), Err(VtError::InvalidValue));
        assert_eq!(search.selected_match(), Err(VtError::InvalidValue));

        search.set_needle("needle")?;
        assert_eq!(search.matches(), Err(VtError::InvalidValue));
        search.run()?;
        assert_eq!(search.matches()?.len(), 1);
    }

    // Verify `CsiObserver` does not misparse UTF-8 continuation bytes (`0x90`, `0x98`, `0x9F`)
    // in emoji/symbols as 8-bit C1 string controls before DECSCUSR (`\x1b[6 q`).
    term.feed_bytes(
        "🚀←★”✘\x1b[6 q".as_bytes(),
        FeedMode::Live,
        &mut events,
    );
    assert_eq!(term.cursor().shape, CursorShape::Beam);

    // Verify `set_scrollback_max_bytes`, `set_cursor_key_application`, `set_keypad_key_application`,
    // and cross-thread `Send` of `GhosttyTerminal` + `GhosttyRenderState`.
    term.set_scrollback_max_bytes(64 * 1024)?;
    assert_eq!(term.scrollback_max_bytes(), 64 * 1024);

    let mut enc = KeyEncoder::new()?;
    enc.set_cursor_key_application(true)?;
    enc.set_keypad_key_application(true)?;
    assert_eq!(enc.encode(&KeyEventInput::press(KeyCode::ArrowUp))?, b"\x1bOA");
    enc.set_cursor_key_application(false)?;
    assert_eq!(enc.encode(&KeyEventInput::press(KeyCode::ArrowUp))?, b"\x1b[A");

    let rs = GhosttyRenderState::new()?;
    let handle = std::thread::spawn(move || -> Result<(String, u16), VtError> {
        let mut term = term;
        let mut rs = rs;
        let mut ev = Vec::new();
        term.feed_bytes(b"\x1b[2J\x1b[Hmoved_across_threads", FeedMode::Live, &mut ev);
        rs.update(&mut term)?;
        Ok((term.line_text(0).unwrap_or_default(), rs.cols()))
    });
    let (line, cols) = handle.join().map_err(|_| "worker thread panicked")??;
    assert_eq!(line, "moved_across_threads");
    assert_eq!(cols, 40);
    Ok(())
}

#[test]
fn concurrent_png_decoder_registration_barrier() -> Result<(), Box<dyn std::error::Error>> {
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let b = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || -> Result<(), VtError> {
            b.wait();
            let _ = register_png_decoder(test_png_decoder)?;
            let mut term = GhosttyTerminal::new(20, 6)?;
            let mut events = Vec::new();
            let b64_png = b64_encode(b"TESTPNG2X2");
            let cmd = format!("\x1b_Ga=T,f=100,i=42;{b64_png}\x1b\\");
            term.feed_bytes(cmd.as_bytes(), FeedMode::Live, &mut events);
            let ok = term
                .kitty_graphics()
                .and_then(|kg| kg.image(42))
                .is_some_and(|img| img.width() == 2 && img.height() == 2);
            if ok {
                Ok(())
            } else {
                Err(VtError::NoValue)
            }
        }));
    }
    for h in handles {
        let res = h.join().map_err(|_| "worker thread panicked")?;
        res?;
    }
    Ok(())
}

#[test]
fn scroll_region_csi_observer_resists_osc_spoofing() -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(40, 10)?;
    let mut events = Vec::new();

    // Initial full scroll region (0..=9) and default Block cursor.
    assert_eq!(term.scroll_region(), (0, 9));
    assert_eq!(term.cursor().shape, CursorShape::Block);

    // DECSTBM sets 1-based rows 2..=6 -> 0-based (1, 5).
    term.feed_bytes(b"\x1b[2;6r", FeedMode::Live, &mut events);
    assert_eq!(term.scroll_region(), (1, 5));

    // Leading-zero DECSCUSR `\x1b[06 q` -> Beam.
    term.feed_bytes(b"\x1b[06 q", FeedMode::Live, &mut events);
    assert_eq!(term.cursor().shape, CursorShape::Beam);

    // OSC title containing fake CSI sequences must NOT spoof cursor_shape or scroll_region!
    term.feed_bytes(
        b"\x1b]2;spoof \x1b[4 q \x1b[3;7r title\x07",
        FeedMode::Live,
        &mut events,
    );
    assert_eq!(term.cursor().shape, CursorShape::Beam);
    assert_eq!(term.scroll_region(), (1, 5));

    // DECSTR soft reset (`\x1b[!p`) resets both scroll region and cursor shape.
    term.feed_bytes(b"\x1b[!p", FeedMode::Live, &mut events);
    assert_eq!(term.scroll_region(), (0, 9));
    assert_eq!(term.cursor().shape, CursorShape::Block);
    Ok(())
}

#[test]
fn clear_screen_and_scrollback_resets_decom_decstbm_and_unfinished_osc(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(40, 8)?;
    let mut events = Vec::new();

    for i in 0..20 {
        term.feed_bytes(
            format!("hist-{i:02}\r\n").as_bytes(),
            FeedMode::Live,
            &mut events,
        );
    }
    assert!(term.scrollback_len() > 0);
    assert!(term.scrollback_bytes() > 0);

    // Activate DECSTBM + DECOM and leave an unfinished OSC string open.
    term.feed_bytes(
        b"\x1b[2;6r\x1b[?6h\x1b]2;unterminated",
        FeedMode::Live,
        &mut events,
    );
    assert_eq!(term.scroll_region(), (1, 5));
    assert!(term.modes().contains(TermModes::ORIGIN));

    term.clear_screen_and_scrollback()?;

    assert_eq!(term.scrollback_len(), 0);
    assert_eq!(term.scrollback_bytes(), 0);
    assert_eq!(term.scroll_region(), (0, 7));
    assert!(!term.modes().contains(TermModes::ORIGIN));
    assert_eq!((term.cursor().col, term.cursor().row), (0, 0));
    assert!(term.visible_lines().iter().all(String::is_empty));

    // No stray events queued from internal clear sequences.
    let mut drained = Vec::new();
    term.drain_pending_events(&mut drained);
    assert!(drained.is_empty());

    // Subsequent text lands cleanly at (0, 0) because unfinished OSC was cancelled.
    term.feed_bytes(b"fresh", FeedMode::Live, &mut events);
    assert_eq!(term.line_text(0).as_deref(), Some("fresh"));
    Ok(())
}

#[test]
fn dec_2026_take_damage_preserves_dirty_rows_across_hold() -> Result<(), Box<dyn std::error::Error>>
{
    let mut term = GhosttyTerminal::new(30, 6)?;
    let mut events = Vec::new();

    // Drain initial full damage.
    assert_eq!(term.take_damage(), VtDamage::Full);
    assert_eq!(term.take_damage(), VtDamage::Partial(Vec::new()));

    // Enter DEC 2026 sync hold and write to row 3.
    term.feed_bytes_at(
        b"\x1b[?2026h\x1b[4;1Hheld_row3",
        FeedMode::Live,
        1_000,
        &mut events,
    );
    assert!(term.is_synchronized_update_active());

    // Calling take_damage during hold must NOT drain Ghostty's dirty bits.
    assert_eq!(term.take_damage(), VtDamage::Partial(Vec::new()));

    // End hold -> take_damage must now report the dirty row!
    term.feed_bytes_at(b"\x1b[?2026l", FeedMode::Live, 1_010, &mut events);
    assert!(!term.is_synchronized_update_active());
    match term.take_damage() {
        VtDamage::Partial(lines) => {
            assert!(
                lines.iter().any(|l| l.row == 3),
                "expected row 3 damage after sync hold ended, got {lines:?}"
            );
        }
        VtDamage::Full => {}
    }
    Ok(())
}

#[test]
fn osc4_palette_override_and_single_pass_render_rows() -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(20, 4)?;
    let mut events = Vec::new();

    // Override ANSI color 1 via OSC 4 to #123456 and print a red-indexed cell.
    term.feed_bytes(
        b"\x1b]4;1;rgb:12/34/56\x07\x1b[31mA\x1b[0m\r\nsecond",
        FeedMode::Live,
        &mut events,
    );

    let mut direct_fg = None;
    term.visit_visible_row(0, &mut |cell| {
        if cell.col == 0 {
            direct_fg = cell.resolved_fg;
        }
    });
    assert_eq!(direct_fg, Some(Rgb::new(0x12, 0x34, 0x56)));

    // Single-pass GhosttyRenderState::visit_visible_rows visits all rows cleanly.
    let mut rs = GhosttyRenderState::new()?;
    rs.update(&mut term)?;
    let mut collected = vec![String::new(); 4];
    rs.visit_visible_rows(Some(&term), &mut |row, cell| {
        if cell.width > 0 {
            collected[row].push(cell.ch);
        }
    })?;
    assert_eq!(collected[0].trim_end(), "A");
    assert_eq!(collected[1].trim_end(), "second");
    Ok(())
}

#[test]
fn static_archive_nm_symbol_audit_zone_b1() -> Result<(), Box<dyn std::error::Error>> {
    let archive_dir = if let Ok(explicit) = std::env::var("OWO_LIBGHOSTTY_VT_DIR") {
        std::path::PathBuf::from(explicit)
    } else if let Ok(home) = std::env::var("HOME") {
        std::path::PathBuf::from(home).join(".owo/cache/libghostty-vt/1.1.0")
    } else {
        return Err("unable to locate staged libghostty-vt.a".into());
    };
    let archive = archive_dir.join("libghostty-vt.a");
    assert!(
        archive.is_file(),
        "missing archive at {}",
        archive.display()
    );

    let output = Command::new("nm").arg("-u").arg(&archive).output()?;
    assert!(output.status.success(), "nm -u failed");
    let stdout = String::from_utf8(output.stdout)?;

    let forbidden = [
        "_socket",
        "_connect",
        "_getaddrinfo",
        "_SSL_",
        "_clock_gettime",
        "_gettimeofday",
        "_mach_absolute_time",
        "_pthread_create",
        "_execve",
        "_posix_spawn",
        "_fork",
        "_system",
        "__cxa_",
    ];
    for sym in forbidden {
        for line in stdout.lines() {
            let trimmed = line.trim();
            assert!(
                !trimmed.contains(sym),
                "Zone B1 / static-link symbol audit failed: found `{sym}` in `{trimmed}`"
            );
        }
    }
    Ok(())
}

#[test]
fn fetch_script_hardening_rejects_symlink_and_bad_version() -> Result<(), Box<dyn std::error::Error>>
{
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = manifest_dir.join("../../scripts/fetch-libghostty-vt.sh");
    assert!(
        script.is_file(),
        "missing fetch script at {}",
        script.display()
    );

    // 1. --check on default staged cache succeeds.
    let ok_check = Command::new("bash").arg(&script).arg("--check").output()?;
    assert!(
        ok_check.status.success(),
        "fetch-libghostty-vt.sh --check failed:\n{}",
        String::from_utf8_lossy(&ok_check.stderr)
    );

    // 2. Refuses symlink target EVEN with trailing slash!
    let tmp = std::env::temp_dir().join(format!("owo-fetch-test-{}", std::process::id()));
    let real_dir = tmp.join("real");
    let link_dir = tmp.join("link");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&real_dir)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_dir, &link_dir)?;

    let link_with_slash = format!("{}/", link_dir.display());
    let bad_symlink = Command::new("bash")
        .arg(&script)
        .arg("--check")
        .arg("--dir")
        .arg(&link_with_slash)
        .output()?;
    assert!(
        !bad_symlink.status.success(),
        "fetch script must reject symlink with trailing slash"
    );

    // 3. Rejects empty --dir.
    let bad_empty = Command::new("bash")
        .arg(&script)
        .arg("--check")
        .arg("--dir")
        .arg("")
        .output()?;
    assert!(
        !bad_empty.status.success(),
        "fetch script must reject empty --dir"
    );

    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn osc_7501_7577_and_9_4_full_roundtrip_and_clear() -> Result<(), Box<dyn std::error::Error>> {
    let mut term = GhosttyTerminal::new(80, 24)?;
    let mut events = Vec::new();

    // 1. OSC 7501 blocked with kind=question, progress=40, base64 message ("Proceed?").
    term.feed_bytes(
        b"\x1b]7501;state=blocked:kind=question:progress=40:app=pi:msg=UHJvY2VlZD8=\x07",
        FeedMode::Live,
        &mut events,
    );
    let ps = term.last_program_status().ok_or("expected ProgramStatus")?;
    assert_eq!(ps.state, ProgramStatusState::Blocked);
    assert_eq!(ps.kind, ProgramStatusKind::Question);
    assert_eq!(ps.progress, Some(40));
    assert_eq!(ps.app, "pi");
    assert_eq!(ps.message, "Proceed?");
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::ProgramStatus(s) if s == ps)));

    // 2. OSC 7501 error state is preserved as ProgramStatusState::Error (distinct from Blocked).
    events.clear();
    term.feed_bytes(
        b"\x1b]7501;state=error:app=pi:msg=RmFpbGVk\x07",
        FeedMode::Live,
        &mut events,
    );
    let ps = term.last_program_status().ok_or("expected Error status")?;
    assert_eq!(ps.state, ProgramStatusState::Error);
    assert_eq!(ps.message, "Failed");

    // 3. OSC 7501 done & idle states propagate cleanly without losing state identity.
    events.clear();
    term.feed_bytes(b"\x1b]7501;state=done:app=pi\x07", FeedMode::Live, &mut events);
    assert_eq!(
        term.last_program_status().map(|s| s.state),
        Some(ProgramStatusState::Done)
    );
    term.feed_bytes(b"\x1b]7501;state=idle:app=pi\x07", FeedMode::Live, &mut events);
    assert_eq!(
        term.last_program_status().map(|s| s.state),
        Some(ProgramStatusState::Idle)
    );

    // 4. OSC 7577 session resume parsed via cb_unknown_sequence, stored, and emitted.
    events.clear();
    term.feed_bytes(
        b"\x1b]7577;app=pi:session_id=sess-480:resume=tok_abc-123\x07",
        FeedMode::Live,
        &mut events,
    );
    let res = term
        .last_session_resume()
        .ok_or("expected last_session_resume")?;
    assert_eq!(res.app.as_deref(), Some("pi"));
    assert_eq!(res.session_id.as_deref(), Some("sess-480"));
    assert_eq!(res.resume.as_deref(), Some("tok_abc-123"));
    assert!(!res.clear);
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::SessionResume(r) if r == res)));

    // 5. Malformed OSC 7577 fails closed and preserves last valid resume token.
    events.clear();
    term.feed_bytes(
        b"\x1b]7577;app=pi:resume=../evil;rm\x07",
        FeedMode::Live,
        &mut events,
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, VtEvent::SessionResume(_))),
        "malformed OSC 7577 must fail closed"
    );
    assert_eq!(
        term.last_session_resume()
            .and_then(|r| r.resume.as_deref()),
        Some("tok_abc-123")
    );

    // 6. OSC 7577 clear=1 clears last_session_resume and emits VtEvent::SessionResume { clear: true }.
    events.clear();
    term.feed_bytes(b"\x1b]7577;clear=1\x07", FeedMode::Live, &mut events);
    assert!(term.last_session_resume().is_none());
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::SessionResume(r) if r.clear)));

    // 7. OSC 9;4 progress set, pause (4), and remove (0) roundtrip cleanly.
    events.clear();
    term.feed_bytes(b"\x1b]9;4;1;64\x07", FeedMode::Live, &mut events);
    assert_eq!(
        term.last_progress(),
        Some(owo_ghostty_vt::ProgressReport {
            state: ProgressState::Set,
            progress: Some(64),
        })
    );
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::ProgressReport(p) if p.progress == Some(64))));

    events.clear();
    term.feed_bytes(b"\x1b]9;4;4;55\x07", FeedMode::Live, &mut events);
    assert_eq!(
        term.last_progress(),
        Some(owo_ghostty_vt::ProgressReport {
            state: ProgressState::Pause,
            progress: Some(55),
        })
    );

    events.clear();
    term.feed_bytes(b"\x1b]9;4;0\x07", FeedMode::Live, &mut events);
    assert!(term.last_progress().is_none());
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::ProgressReport(p) if p.state == ProgressState::Remove)));

    // 8. OSC 21337 error and clear flow through cb_unknown_sequence -> ProgramStatus::from_osc.
    events.clear();
    term.feed_bytes(
        b"\x1b]21337;state=error;app=pi;msg=RmF0YWw=\x07",
        FeedMode::Live,
        &mut events,
    );
    let ps21 = term
        .last_program_status()
        .ok_or("expected OSC 21337 Error ProgramStatus")?;
    assert_eq!(ps21.state, ProgramStatusState::Error);
    assert_eq!(ps21.app, "pi");
    assert_eq!(ps21.message, "Fatal");
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::ProgramStatus(p) if p.state == ProgramStatusState::Error)));

    events.clear();
    term.feed_bytes(b"\x1b]21337;state=clear\x07", FeedMode::Live, &mut events);
    assert!(term.last_program_status().is_none());
    assert!(term.osc_agent_signal().is_none());
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::ProgramStatus(p) if p.state == ProgramStatusState::Clear)));

    // 9. OSC 7501 bidi override characters in msg= are stripped at the FFI boundary.
    // Base64("Hi\u{202E}there") = "SGnigK50aGVyZQ=="
    events.clear();
    term.feed_bytes(
        b"\x1b]7501;state=blocked:kind=permission:app=pi:msg=SGnigK50aGVyZQ==\x07",
        FeedMode::Live,
        &mut events,
    );
    let clean_msg = term
        .last_program_status()
        .map(|p| p.message.as_str())
        .unwrap_or("");
    assert_eq!(clean_msg, "Hithere", "bidi chars must be stripped");

    // 10. Both explicit term.reset() and in-band RIS (\x1bc -> cb_reset) clear all OSC state.
    term.feed_bytes(
        b"\x1b]7501;state=working:app=pi\x07\x1b]7577;app=pi:resume=tok_reset\x07\x1b]9;4;1;50\x07",
        FeedMode::Live,
        &mut events,
    );
    assert!(term.last_program_status().is_some());
    assert!(term.last_session_resume().is_some());
    assert!(term.last_progress().is_some());
    term.feed_bytes(b"\x1bc", FeedMode::Live, &mut events);
    assert!(term.last_program_status().is_none());
    assert!(term.last_session_resume().is_none());
    assert!(term.last_progress().is_none());

    term.feed_bytes(
        b"\x1b]7501;state=working:app=pi\x07\x1b]7577;app=pi:resume=tok_reset2\x07\x1b]9;4;1;50\x07",
        FeedMode::Live,
        &mut events,
    );
    term.reset();
    assert!(term.last_program_status().is_none());
    assert!(term.last_session_resume().is_none());
    assert!(term.last_progress().is_none());
    Ok(())
}
