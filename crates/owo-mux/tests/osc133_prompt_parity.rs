//! Regression and reflow tests for OSC 133 semantic prompt jumping and command-output selection
//! (`OwO-Workshop/owo-core#353`).

use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::clock::ManualClock;
use owo_mux::render_target::Rect;
use owo_mux::runtime_bridge::build_mux_ability_manifest;
use owo_mux::shell::BoringShell;
use owo_mux::terminal_surface::OwOMetalSurface;
use owo_mux::terminal_vt::{FeedMode, GhosttyVt, PromptJumpDirection, RowSemanticPrompt};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Builds a multi-command OSC 133 transcript with long output lines that wrap on narrow resizes.
fn osc133_transcript() -> Vec<u8> {
    let mut out = String::new();
    for i in 1..=4 {
        out.push_str("\x1b]133;A\x07");
        out.push_str(&format!("$ \x1b]133;B\x07cmd-{i}\r\n"));
        out.push_str("\x1b]133;C\x07");
        out.push_str(&format!(
            "output-{i}-alpha-long-segment-for-reflow-verification-0123456789\r\n"
        ));
        out.push_str(&format!("output-{i}-beta\r\n"));
        out.push_str(&format!("output-{i}-gamma\r\n"));
        out.push_str("\x1b]133;D;0\x07");
    }
    out.push_str("\x1b]133;A\x07$ \x1b]133;B\x07");
    out.into_bytes()
}

#[test]
fn osc133_prompt_jump_and_output_selection_survive_resize_reflow() -> TestResult {
    let mut surface = OwOMetalSurface::new(GhosttyVt::new(80, 6)?);
    surface.set_grid_content_rect(Rect::new(0.0, 0.0, 680.0, 160.0));
    let mut events = Vec::new();
    surface.feed_bytes(&osc133_transcript(), FeedMode::Live, &mut events);

    // Every prompt row is tagged natively in libghostty-vt's reflow-safe grid.
    let prompt_rows_wide: Vec<usize> = surface.with_vt(|vt| {
        (0..vt.total_row_count())
            .filter(|&r| vt.row_semantic_prompt_at_abs(r) == RowSemanticPrompt::Prompt)
            .collect()
    });
    assert_eq!(
        prompt_rows_wide.len(),
        5,
        "expected 4 completed + 1 live prompt"
    );
    assert_eq!(surface.with_vt(GhosttyVt::scroll_offset), 0);

    // Jump backward twice, then forward once.
    let j1 = surface.prompt_jump(PromptJumpDirection::Prev);
    assert!(
        j1.jumped,
        "first prev jump must move into scrollback: {j1:?}"
    );
    assert!(j1.scroll_offset > 0);
    let p1 = j1.prompt_row.ok_or("expected prompt_row on first jump")?;
    assert_eq!(
        surface.with_vt(|vt| vt.row_semantic_prompt_at_abs(p1)),
        RowSemanticPrompt::Prompt
    );

    let j2 = surface.prompt_jump(PromptJumpDirection::Prev);
    assert!(
        j2.jumped,
        "second prev jump must reach an older prompt: {j2:?}"
    );
    assert!(j2.scroll_offset > j1.scroll_offset);
    let p2 = j2.prompt_row.ok_or("expected prompt_row on second jump")?;
    assert!(p2 < p1);

    let j_next = surface.prompt_jump(PromptJumpDirection::Next);
    assert!(
        j_next.jumped,
        "next jump must move forward toward newer prompt: {j_next:?}"
    );
    assert!(j_next.scroll_offset < j2.scroll_offset);

    // Resize narrow (32 cols) to force heavy soft-wrap reflow of every long output line,
    // then verify both prompt jumping and command-output selection still work accurately.
    surface.with_vt_mut(GhosttyVt::scroll_to_bottom);
    surface.with_vt_mut(|vt| vt.resize(32, 6))?;
    let prompt_rows_narrow: Vec<usize> = surface.with_vt(|vt| {
        (0..vt.total_row_count())
            .filter(|&r| vt.row_semantic_prompt_at_abs(r) == RowSemanticPrompt::Prompt)
            .collect()
    });
    assert_eq!(
        prompt_rows_narrow.len(),
        5,
        "all 5 OSC 133 prompt marks must survive narrow reflow"
    );
    assert!(
        prompt_rows_narrow[4] > prompt_rows_wide[4],
        "narrow reflow must shift prompt row indices cleanly"
    );

    // Select latest command output after narrow reflow: wrapped line must unwrap cleanly.
    let latest_narrow = surface
        .select_command_output(None)
        .ok_or("expected latest command output after narrow reflow")?;
    assert!(
        latest_narrow.contains("output-4-alpha-long-segment-for-reflow-verification-0123456789")
            && latest_narrow.contains("output-4-beta")
            && latest_narrow.contains("output-4-gamma"),
        "unexpected narrow-reflow latest output: {latest_narrow:?}"
    );
    assert!(
        !latest_narrow.contains("cmd-4"),
        "command-output selection must exclude the prompt/input line: {latest_narrow:?}"
    );
    assert_eq!(
        surface.selected_text().as_deref(),
        Some(latest_narrow.as_str())
    );

    // Jump to an older prompt after reflow, then select that visible command's output by row.
    let jumped_narrow = surface.prompt_jump(PromptJumpDirection::Prev);
    assert!(
        jumped_narrow.jumped,
        "prev jump must work after narrow reflow"
    );
    let jumped_row = jumped_narrow
        .prompt_row
        .ok_or("expected prompt_row after narrow jump")?;
    assert_eq!(
        surface.with_vt(|vt| vt.row_semantic_prompt_at_abs(jumped_row)),
        RowSemanticPrompt::Prompt
    );
    let top_abs = surface
        .with_vt(|vt| vt.visible_row_to_abs(0))
        .ok_or("expected visible row 0")?;
    assert_eq!(top_abs, jumped_row);

    // Row 1 below the jumped prompt is the start of that command's output.
    let row_output = surface
        .select_command_output(Some(1))
        .ok_or("expected row-targeted output selection after reflow")?;
    assert!(
        row_output.contains("-alpha-long-segment-for-reflow-verification-0123456789")
            && row_output.contains("-gamma"),
        "unexpected row-targeted output after reflow: {row_output:?}"
    );
    assert_eq!(
        surface.selected_text().as_deref(),
        Some(row_output.as_str())
    );

    // Widen back to 80 cols and confirm marks + selection remain intact.
    surface.with_vt_mut(GhosttyVt::scroll_to_bottom);
    surface.with_vt_mut(|vt| vt.resize(80, 6))?;
    let latest_rewidened = surface
        .select_command_output(None)
        .ok_or("expected latest output after widening back")?;
    assert_eq!(latest_rewidened, latest_narrow);
    Ok(())
}

#[test]
fn osc133_no_prompts_and_alt_screen_fail_closed_without_mutation() -> TestResult {
    let mut surface = OwOMetalSurface::new(GhosttyVt::new(60, 6)?);
    let mut events = Vec::new();
    for i in 0..12 {
        surface.feed_bytes(
            format!("plain line {i}\r\n").as_bytes(),
            FeedMode::Live,
            &mut events,
        );
    }
    surface.select_all();
    let existing = surface.selected_text();
    assert!(existing.is_some());

    // Zero OSC 133 marks: prompt_jump is a no-op and select_command_output preserves selection.
    let jump = surface.prompt_jump(PromptJumpDirection::Prev);
    assert!(!jump.jumped);
    assert_eq!(jump.scroll_offset, 0);
    assert_eq!(jump.prompt_row, None);

    assert_eq!(surface.select_command_output(Some(1)), None);
    assert_eq!(surface.select_command_output(None), None);
    assert_eq!(
        surface.selected_text(),
        existing,
        "failed select_command_output must never clobber existing selection"
    );

    // Alt-screen with prior primary OSC 133 marks must also be a safe no-op.
    surface.feed_bytes(&osc133_transcript(), FeedMode::Live, &mut events);
    surface.feed_bytes(
        b"\x1b[?1049hALT SCREEN CONTENT\r\n",
        FeedMode::Live,
        &mut events,
    );
    let alt_jump = surface.prompt_jump(PromptJumpDirection::Prev);
    assert!(!alt_jump.jumped);
    assert_eq!(alt_jump.scroll_offset, 0);
    assert_eq!(alt_jump.prompt_row, None);
    assert_eq!(surface.select_command_output(Some(0)), None);
    assert_eq!(surface.select_command_output(None), None);
    Ok(())
}

#[test]
fn shell_gestures_do_not_collide_with_session_switch_or_links() -> TestResult {
    let mut shell = BoringShell::new();
    let clock = ManualClock::new(1_000);
    shell.terminal_mut().resize(80, 6)?;
    shell.terminal_mut().feed_bytes(&osc133_transcript());

    let initial_session = shell.left_rail().active_session_id().to_owned();
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);

    // Shift+Cmd+Up jumps to previous prompt WITHOUT switching left-rail session.
    let shift_cmd_up = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "up".into(),
            modifiers: vec!["shift".into(), "cmd".into()],
            count: 1,
        }],
        extra: Default::default(),
    };
    let out = shell.inject_batch(&shift_cmd_up, &clock)?;
    assert_eq!(
        shell.left_rail().active_session_id(),
        initial_session,
        "Shift+Cmd+Up must never switch sessions: {out:?}"
    );
    let jumped_offset = shell.terminal().with_vt(|vt| vt.scroll_offset());
    assert!(
        jumped_offset > 0,
        "Shift+Cmd+Up must scroll to previous prompt"
    );

    // Shift+Cmd+Down jumps forward WITHOUT switching left-rail session.
    let shift_cmd_down = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "down".into(),
            modifiers: vec!["shift".into(), "cmd".into()],
            count: 1,
        }],
        extra: Default::default(),
    };
    let _ = shell.inject_batch(&shift_cmd_down, &clock)?;
    assert_eq!(shell.left_rail().active_session_id(), initial_session);
    assert!(shell.terminal().with_vt(|vt| vt.scroll_offset()) < jumped_offset);

    // Shift+Cmd+A selects the latest command output (not all scrollback).
    let shift_cmd_a = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "a".into(),
            modifiers: vec!["shift".into(), "cmd".into()],
            count: 1,
        }],
        extra: Default::default(),
    };
    let _ = shell.inject_batch(&shift_cmd_a, &clock)?;
    let selected = shell
        .terminal_copy_selection()
        .ok_or("Shift+Cmd+A must select latest command output")?;
    assert!(selected.contains("output-4-alpha") && selected.contains("output-4-gamma"));
    assert!(!selected.contains("output-1-alpha"));

    // Plain Cmd+Up still switches left-rail sessions as before.
    let cmd_up = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "up".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }],
        extra: Default::default(),
    };
    let _ = shell.inject_batch(&cmd_up, &clock)?;
    assert_ne!(
        shell.left_rail().active_session_id(),
        initial_session,
        "plain Cmd+Up must keep session-rail switching intact"
    );
    Ok(())
}

#[test]
fn shift_cmd_click_selects_output_without_opening_link_or_clobbering_on_prompt_row() -> TestResult {
    let mut shell = BoringShell::new();
    let clock = ManualClock::new(1_000);
    shell.terminal_mut().resize(80, 10)?;
    shell.terminal_mut().feed_bytes(
        concat!(
            "\x1b[2J\x1b[H\x1b[?1000h\x1b[?1006h",
            "\x1b]133;A\x07$ \x1b]133;B\x07echo link\r\n",
            "\x1b]133;C\x07https://example.org/output-link\r\n",
            "  indented-output-line\r\n",
            "\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07"
        )
        .as_bytes(),
    );
    let (scene, _) = shell.build_scene(1440, 900, 1.0, 0)?;
    let prompt_row = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_0_0")
        .ok_or("missing prompt row")?;
    let link_row = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_1_0")
        .ok_or("missing output link row")?;
    let (lx, ly) = (link_row.x + 24.0, link_row.y + 10.0);

    // Shift+Cmd+Click directly on a URL inside command output selects the whole output block
    // without triggering link activation (even with PTY mouse reporting enabled).
    let click_output = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::KeyDown {
                key: "cmd".into(),
                modifiers: vec![],
            },
            InjectEvent::KeyDown {
                key: "shift".into(),
                modifiers: vec!["cmd".into()],
            },
            InjectEvent::PointerDown {
                x: lx,
                y: ly,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerClick {
                x: lx,
                y: ly,
                button: Some("left".into()),
                count: 1,
                target_id: None,
                meta: false,
            },
            InjectEvent::PointerUp {
                x: lx,
                y: ly,
                button: Some("left".into()),
            },
            InjectEvent::KeyUp {
                key: "shift".into(),
                modifiers: vec!["cmd".into()],
            },
            InjectEvent::KeyUp {
                key: "cmd".into(),
                modifiers: vec![],
            },
        ],
        extra: Default::default(),
    };
    let _ = shell.inject_batch(&click_output, &clock)?;
    assert_eq!(
        shell.take_pending_hyperlink_open(),
        None,
        "Shift+Cmd+Click must never open a link"
    );
    let selected = shell
        .terminal_copy_selection()
        .ok_or("Shift+Cmd+Click must select command output block")?;
    assert!(
        selected.contains("https://example.org/output-link")
            && selected.contains("indented-output-line"),
        "unexpected Shift+Cmd+Click output selection: {selected:?}"
    );

    // Shift+Cmd+Click on the prompt row (row 0) must be a no-op preserving existing selection.
    let (px, py) = (prompt_row.x + 12.0, prompt_row.y + 10.0);
    let click_prompt = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::KeyDown {
                key: "cmd".into(),
                modifiers: vec![],
            },
            InjectEvent::KeyDown {
                key: "shift".into(),
                modifiers: vec!["cmd".into()],
            },
            InjectEvent::PointerDown {
                x: px,
                y: py,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerUp {
                x: px,
                y: py,
                button: Some("left".into()),
            },
            InjectEvent::KeyUp {
                key: "shift".into(),
                modifiers: vec!["cmd".into()],
            },
            InjectEvent::KeyUp {
                key: "cmd".into(),
                modifiers: vec![],
            },
        ],
        extra: Default::default(),
    };
    let _ = shell.inject_batch(&click_prompt, &clock)?;
    assert_eq!(
        shell.terminal_copy_selection().as_deref(),
        Some(selected.as_str()),
        "Shift+Cmd+Click on prompt row must preserve existing selection"
    );
    Ok(())
}

#[test]
fn mux_ability_manifest_declares_osc133_actions_under_8kb_cap() -> TestResult {
    let manifest = build_mux_ability_manifest();
    let names: Vec<&str> = manifest.commands.iter().map(|c| c.name.as_str()).collect();
    assert!(
        names.contains(&"mux.prompt_jump"),
        "missing mux.prompt_jump"
    );
    assert!(
        names.contains(&"mux.select_output"),
        "missing mux.select_output"
    );
    let encoded = serde_json::to_vec(&manifest)?;
    assert!(
        encoded.len() < 8_192,
        "service.register manifest {} bytes exceeds 8,192 B cap",
        encoded.len()
    );
    Ok(())
}

#[test]
fn large_plain_scrollback_and_search_bar_focus_guards_stay_fast_and_safe() -> TestResult {
    // 1. 2,500 plain non-OSC-133 lines: latest command-output scan must be O(N) (sub-second),
    //    return None, and leave existing selection intact.
    let mut surface = OwOMetalSurface::new(GhosttyVt::new(80, 24)?);
    let mut events = Vec::new();
    let mut plain = String::with_capacity(2_500 * 24);
    for i in 0..2_500 {
        use std::fmt::Write;
        let _ = writeln!(&mut plain, "plain-scrollback-row-{i:05}\r");
    }
    surface.feed_bytes(plain.as_bytes(), FeedMode::Live, &mut events);
    assert!(surface.with_vt(GhosttyVt::scrollback_len) >= 2_000);
    let started = std::time::Instant::now();
    assert_eq!(surface.select_command_output(None), None);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "select_command_output(None) must be linear O(N), took {:?}",
        started.elapsed()
    );

    // 2. Shift+Cmd+Up/Down while Cmd+F search bar is open must NOT fall through to session switch.
    let mut shell = BoringShell::new();
    let clock = ManualClock::new(1_000);
    shell.terminal_mut().resize(80, 6)?;
    shell.terminal_mut().feed_bytes(&osc133_transcript());
    let initial_session = shell.left_rail().active_session_id().to_owned();
    shell.terminal_mut().surface_mut().open_search();
    assert!(shell.is_terminal_search_open());

    let shift_cmd_up = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "up".into(),
            modifiers: vec!["shift".into(), "cmd".into()],
            count: 1,
        }],
        extra: Default::default(),
    };
    let _ = shell.inject_batch(&shift_cmd_up, &clock)?;
    assert_eq!(
        shell.left_rail().active_session_id(),
        initial_session,
        "Shift+Cmd+Up with Cmd+F open must never switch left-rail sessions"
    );
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);

    // 3. Shift+Cmd+A with LeftRail focused must NOT mutate terminal selection.
    shell.terminal_mut().surface_mut().close_search();
    let focus_rail = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "left".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }],
        extra: Default::default(),
    };
    let _ = shell.inject_batch(&focus_rail, &clock)?;
    let shift_cmd_a = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "a".into(),
            modifiers: vec!["shift".into(), "cmd".into()],
            count: 1,
        }],
        extra: Default::default(),
    };
    let _ = shell.inject_batch(&shift_cmd_a, &clock)?;
    assert_eq!(
        shell.terminal_copy_selection(),
        None,
        "Shift+Cmd+A while LeftRail is focused must not mutate terminal selection"
    );
    Ok(())
}
