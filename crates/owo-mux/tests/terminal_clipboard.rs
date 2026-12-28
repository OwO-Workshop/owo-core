use owo_ctl::{agent_profile::builtin_agent_profiles, InjectBatchParams, InjectEvent};
use owo_mux::{
    clock::ManualClock,
    shell::BoringShell,
    terminal_workspace::{TerminalSelection, TerminalSession},
};
use std::io::{ErrorKind, Read};
use std::os::unix::net::UnixStream;

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        events,
        surface: Some("mux".into()),
        extra: Default::default(),
    }
}
fn quiet(peer: &mut UnixStream) -> Result {
    let mut b = [0; 128];
    match peer.read(&mut b) {
        Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(()),
        other => Err(format!("unexpected PTY bytes {other:?}: {b:?}").into()),
    }
}

#[test]
fn selection_joins_soft_wraps_but_keeps_explicit_newlines() -> Result {
    let mut screen = TerminalSession::new_empty("vt", 8, 4)?;
    screen.feed_bytes("abcdefghij\r\n漢字".as_bytes());
    screen.surface_mut().set_selection(TerminalSelection {
        anchor: (0, 0),
        focus: (2, 3),
    });
    assert_eq!(
        screen.surface().selected_text().as_deref(),
        Some("abcdefghij\n漢字")
    );
    Ok(())
}

#[test]
fn raw_multiline_pastes_directly_to_pty_when_unbracketed() -> Result {
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (mux, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(mux)?;
    let text = "one\ntwo\n";
    assert_eq!(shell.paste_clipboard(text)?, "paste:pty_stream");
    let mut buf = vec![0; text.len()];
    peer.read_exact(&mut buf)?;
    assert_eq!(buf, text.as_bytes());
    quiet(&mut peer)?;
    shell.paste_clipboard("end")?;
    let mut tail = [0; 3];
    peer.read_exact(&mut tail)?;
    assert_eq!(&tail, b"end");
    quiet(&mut peer)
}

#[test]
fn shift_drag_overrides_tui_mouse_and_cmd_paste_stays_single_across_profiles() -> Result {
    let clock = ManualClock::new(100);
    assert_eq!(builtin_agent_profiles().len(), 9);
    for adapter in builtin_agent_profiles() {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let id = shell.left_rail().active_session_id().to_owned();
        shell.set_session_agent_profile(&id, adapter.id());
        let (mux, mut peer) = UnixStream::pair()?;
        peer.set_nonblocking(true)?;
        shell.attach_active_pty_stream(mux)?;
        shell
            .terminal_mut()
            .feed_bytes("\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?2004hhello漢".as_bytes());
        let (scene, _) = shell.build_scene(1440, 900, 1., 0)?;
        let row = scene
            .texts
            .iter()
            .find(|t| t.id == "term_run_0_0")
            .ok_or("row")?;
        let (x, y) = (row.x + 3., row.y + 10.);
        let end = x + 8.06 * 6.;
        shell.inject_batch(
            &batch(vec![
                InjectEvent::KeyDown {
                    key: "shift".into(),
                    modifiers: vec![],
                },
                InjectEvent::PointerDown {
                    x,
                    y,
                    button: None,
                    target_id: None,
                },
                InjectEvent::PointerClick {
                    x,
                    y,
                    button: None,
                    target_id: None,
                    count: 1,
                    meta: false,
                },
                InjectEvent::PointerMove { x: end, y },
                InjectEvent::KeyUp {
                    key: "shift".into(),
                    modifiers: vec![],
                },
                InjectEvent::PointerUp {
                    x: end,
                    y,
                    button: None,
                },
            ]),
            &clock,
        )?;
        assert_eq!(
            shell.copy_selection().as_deref(),
            Some("hello漢"),
            "{}",
            adapter.id()
        );
        quiet(&mut peer)?;
        let value = "hello漢\nline two";
        assert_eq!(shell.paste_clipboard(value)?, "paste:pty_stream");
        let bytes = format!("\x1b[200~{value}\x1b[201~");
        let mut buf = vec![0; bytes.len()];
        peer.read_exact(&mut buf)?;
        assert_eq!(bytes.as_bytes(), buf);
        quiet(&mut peer)?;
        shell.inject_batch(
            &batch(vec![InjectEvent::KeyTap {
                key: "c".into(),
                modifiers: vec!["ctrl".into()],
                count: 1,
            }]),
            &clock,
        )?;
        let mut ctrl = [0];
        peer.read_exact(&mut ctrl)?;
        assert_eq!(ctrl, [3]);
        quiet(&mut peer)?;
    }
    Ok(())
}

#[test]
fn thousand_reversed_and_forward_scrollback_selections_preserve_wraps() -> Result {
    for n in 0..1000 {
        let cols = 8 + n % 29;
        let mut screen = TerminalSession::new_empty("vt", cols, 3)?;
        let source = format!("{}界", "a".repeat(usize::from(cols) + 2));
        screen.feed_bytes(format!("{source}\r\nthird\r\nfourth").as_bytes());
        let offset = n % cols;
        let first = (0, offset);
        let last = (1, 3);
        let (anchor, focus) = if n % 2 == 0 {
            (first, last)
        } else {
            (last, first)
        };
        screen
            .surface_mut()
            .set_selection(TerminalSelection { anchor, focus });
        assert_eq!(
            screen.surface().selected_text().as_deref(),
            Some(&source[usize::from(offset)..])
        );
    }
    Ok(())
}

#[test]
fn selecting_trailing_half_of_wide_glyph_includes_whole_character() -> Result {
    let mut screen = TerminalSession::new_empty("vt", 8, 3)?;
    screen.feed_bytes("字text".as_bytes());
    screen.surface_mut().set_selection(TerminalSelection {
        anchor: (0, 1),
        focus: (0, 3),
    });
    assert_eq!(screen.surface().selected_text().as_deref(), Some("字te"));
    Ok(())
}

#[test]
fn window_blur_and_focus_change_cancel_pending_paste() -> Result {
    let clock = ManualClock::new(250);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let viewport = shell.paste_destination().ok_or("viewport")?;
    shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "ArrowLeft".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }]),
        &clock,
    )?;
    assert_ne!(shell.paste_destination().as_ref(), Some(&viewport));
    shell.on_window_blur();
    assert!(shell.paste_destination().is_none());
    shell.on_window_focus();
    let focused = shell.paste_destination().ok_or("focused")?;
    shell.cycle_session(1).ok_or("session")?;
    assert_ne!(shell.paste_destination().as_ref(), Some(&focused));
    Ok(())
}

#[test]
fn tile_command_paste_cannot_leak_into_attached_terminal() -> Result {
    let clock = ManualClock::new(500);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let (mux, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(mux)?;
    let click = |id: &str| InjectEvent::PointerClick {
        x: 0.,
        y: 0.,
        button: Some("left".into()),
        count: 1,
        target_id: Some(id.to_owned()),
        meta: false,
    };
    let key = |key: &str, count| InjectEvent::KeyTap {
        key: key.into(),
        modifiers: vec!["cmd".into()],
        count,
    };
    shell.inject_batch(
        &batch(vec![
            key("n", 2),
            click("session_picker_new_preset"),
            click("session_picker_preset_cmd"),
            key("a", 1),
        ]),
        &clock,
    )?;
    let command = "editor 'two words'";
    assert_eq!(
        shell.paste_clipboard(command)?,
        "paste:session_picker_preset_draft"
    );
    shell.inject_batch(&batch(vec![key("a", 1)]), &clock)?;
    assert_eq!(shell.copy_selection().as_deref(), Some(command));
    quiet(&mut peer)
}

#[test]
fn double_click_triple_click_shift_extend_option_block_and_edge_autoscroll() -> Result {
    let clock = ManualClock::new(800);
    let mut shell = BoringShell::with_v16_demo_workspace();
    shell
        .terminal_mut()
        .feed_bytes(b"\x1b[2J\x1b[Halpha_1 beta gamma\r\n1234567 8901 23456\r\nzzzzzzz yyyy xxxxx");
    let (scene, _) = shell.build_scene(1440, 900, 1.0, 0)?;
    let row0 = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_0_0")
        .ok_or("missing row 0")?;
    let row1 = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_1_0")
        .ok_or("missing row 1")?;
    let row2 = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_2_0")
        .ok_or("missing row 2")?;

    // 1. Double-click selects "alpha_1".
    let w_x = row0.x + 8.06 * 3.5;
    let w_y = row0.y + 10.0;
    shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: w_x,
                y: w_y,
                button: None,
                target_id: None,
            },
            InjectEvent::PointerClick {
                x: w_x,
                y: w_y,
                button: None,
                count: 2,
                target_id: None,
                meta: false,
            },
            InjectEvent::PointerUp {
                x: w_x,
                y: w_y,
                button: None,
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.copy_selection().as_deref(), Some("alpha_1"));

    // 2. Shift+Click extends selection through "beta".
    let ext_x = row0.x + 8.06 * 11.5;
    shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "shift".into(),
                modifiers: vec![],
            },
            InjectEvent::PointerDown {
                x: ext_x,
                y: w_y,
                button: None,
                target_id: None,
            },
            InjectEvent::PointerClick {
                x: ext_x,
                y: w_y,
                button: None,
                count: 1,
                target_id: None,
                meta: false,
            },
            InjectEvent::PointerUp {
                x: ext_x,
                y: w_y,
                button: None,
            },
            InjectEvent::KeyUp {
                key: "shift".into(),
                modifiers: vec![],
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.copy_selection().as_deref(), Some("alpha_1 beta"));

    // 3. Triple-click on row 1 selects the full logical line.
    let l_x = row1.x + 8.06 * 2.5;
    let l_y = row1.y + 10.0;
    shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: l_x,
                y: l_y,
                button: None,
                target_id: None,
            },
            InjectEvent::PointerClick {
                x: l_x,
                y: l_y,
                button: None,
                count: 3,
                target_id: None,
                meta: false,
            },
            InjectEvent::PointerUp {
                x: l_x,
                y: l_y,
                button: None,
            },
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.copy_selection().as_deref(),
        Some("1234567 8901 23456")
    );

    // 4. Option+Drag rectangular block selection over columns 8..=11 across rows 0..=2.
    let b_x0 = row0.x + 8.06 * 8.5;
    let b_y0 = row0.y + 10.0;
    let b_x1 = row2.x + 8.06 * 11.5;
    let b_y1 = row2.y + 10.0;
    shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "alt".into(),
                modifiers: vec![],
            },
            InjectEvent::PointerDown {
                x: b_x0,
                y: b_y0,
                button: None,
                target_id: None,
            },
            InjectEvent::PointerMove { x: b_x1, y: b_y1 },
            InjectEvent::PointerUp {
                x: b_x1,
                y: b_y1,
                button: None,
            },
            InjectEvent::KeyUp {
                key: "alt".into(),
                modifiers: vec![],
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.copy_selection().as_deref(), Some("beta\n8901\nyyyy"));

    // 5. Viewport-edge drag auto-scrolls scrollback through BoringShell::inject_batch.
    for i in 0..45 {
        shell
            .terminal_mut()
            .feed_bytes(format!("edge-row-{i:02}\r\n").as_bytes());
    }
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);
    shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: b_x0,
                y: row1.y + 10.0,
                button: None,
                target_id: None,
            },
            InjectEvent::PointerMove { x: b_x0, y: 0.0 },
            InjectEvent::PointerUp {
                x: b_x0,
                y: 0.0,
                button: None,
            },
        ]),
        &clock,
    )?;
    assert!(
        shell.terminal().with_vt(|vt| vt.scroll_offset()) > 0,
        "dragging past top viewport edge must auto-scroll scrollback in BoringShell"
    );
    Ok(())
}
