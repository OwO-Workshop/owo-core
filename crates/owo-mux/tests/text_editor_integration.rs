//! Integration tests for reusable `TextEditor`, word-wrap layout, click-to-jump,
//! selection/clipboard editing, and native macOS file drag-and-drop routing
//! (`OwO-Workshop/owo-core-v2#104`).

use std::error::Error;
use std::io::Read;
use std::os::unix::net::UnixStream;

use owo_ctl::{Clock, InjectBatchParams, InjectEvent, LayoutRect};
use owo_mux::clock::ManualClock;
use owo_mux::palette::{PaletteRegistry, DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME};
use owo_mux::render_target::{Rect, RenderScene};
use owo_mux::shell::{compute_v16_layout, BoringShell};
use owo_mux::terminal_pane::{
    composer_geometry_for_pane, PtyStreamTerminal, COMPOSER_CELL_WIDTH, COMPOSER_LINE_HEIGHT,
};
use owo_mux::text_editor::{format_dropped_file_paths, DroppedPayload, TextEditor};
use owo_mux::DisplayMode;
use serde_json::Map;

type TestResult = Result<(), Box<dyn Error>>;

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: Map::new(),
    }
}

fn key_tap(key: &str, mods: &[&str], count: u8) -> InjectEvent {
    InjectEvent::KeyTap {
        key: key.to_owned(),
        modifiers: mods.iter().map(|m| (*m).to_owned()).collect(),
        count,
    }
}

fn find_rect<'a>(rects: &'a [LayoutRect], id: &str) -> Option<&'a LayoutRect> {
    rects.iter().find(|r| r.id == id)
}

#[test]
fn word_wrap_zero_horizontal_overflow_newlines_unicode_and_long_word_fallback() -> TestResult {
    let text = "cargo test --workspace --locked\nsupercalifragilisticexpialidocious\nemoji 🚀✓⌘ wrap test here";
    let ed = TextEditor::with_text(text);
    let max_cols = 14;
    let layout = ed.layout(max_cols);

    assert!(
        layout.line_count() >= 6,
        "expected multi-line wrap, got {} lines",
        layout.line_count()
    );
    for line in layout.lines() {
        assert!(
            line.visual_cols <= max_cols,
            "wrapped line '{}' ({} cols) overflowed max_cols {max_cols}",
            line.display,
            line.visual_cols
        );
        assert!(text.is_char_boundary(line.byte_start));
        assert!(text.is_char_boundary(line.byte_end));
        assert!(text.is_char_boundary(line.next_byte_start));
    }

    // Space-boundary wrap keeps words intact before falling back on long tokens.
    let first_lines: Vec<&str> = layout
        .lines()
        .iter()
        .take(3)
        .map(|l| l.display.as_str())
        .collect();
    assert_eq!(first_lines, vec!["cargo test", "--workspace", "--locked"]);

    // Oversized single token falls back cleanly to exact 14-char chunks without splitting UTF-8.
    let long_word_lines: Vec<&str> = layout
        .lines()
        .iter()
        .skip(3)
        .take(3)
        .map(|l| l.display.as_str())
        .collect();
    assert_eq!(
        long_word_lines,
        vec!["supercalifragi", "listicexpialid", "ocious"]
    );

    // Verify rendered SceneText inside PtyStreamTerminal never exceeds composer max_cols
    // and auto-grows composer height when a single paragraph wraps across lines.
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );
    let mut term = PtyStreamTerminal::new("wrap-sess", 80, 24)?;
    let pane = Rect::new(0.0, 0.0, 320.0, 480.0);
    let mut scene_empty = RenderScene::new(320, 480, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut hits_empty = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        320.0,
        480.0,
        &theme,
        &mut scene_empty,
        &mut hits_empty,
    );
    let base_h = find_rect(&hits_empty, "terminal_composer")
        .ok_or("missing empty composer rect")?
        .height;

    term.set_composer_focused(true);
    term.push_composer_text(
        "the quick brown fox jumps over the lazy dog and wraps cleanly without overflowing right",
    );
    let (geom, wrapped) = composer_geometry_for_pane(pane, term.composer());
    assert!(
        wrapped.line_count() >= 3,
        "narrow pane must wrap long single paragraph into >= 3 lines"
    );

    let mut scene_wrapped =
        RenderScene::new(320, 480, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut hits_wrapped = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        320.0,
        480.0,
        &theme,
        &mut scene_wrapped,
        &mut hits_wrapped,
    );
    let wrapped_h = find_rect(&hits_wrapped, "terminal_composer")
        .ok_or("missing wrapped composer rect")?
        .height;
    assert!(
        wrapped_h > base_h,
        "soft-wrapped lines must auto-grow composer height ({wrapped_h} > {base_h})"
    );
    for text_item in scene_wrapped
        .texts
        .iter()
        .filter(|t| t.id.starts_with("terminal_composer_text"))
    {
        assert!(
            text_item.text.chars().count() <= geom.max_cols,
            "rendered composer line '{}' exceeded max_cols {}",
            text_item.text,
            geom.max_cols
        );
    }

    Ok(())
}

#[test]
fn bidirectional_visual_mapping_and_shell_click_to_jump_across_wrapped_lines() -> TestResult {
    let clock = ManualClock::new(1_000);
    let mut shell = BoringShell::new();
    let width = 960u32;
    let height = 720u32;

    // Type a sentence long enough to wrap onto at least 2 lines inside the center column.
    let draft = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron";
    shell.terminal_mut().set_composer_focused(true);
    shell.terminal_mut().set_composer_draft(draft);

    let layout_v16 = compute_v16_layout(width, height, shell.right_panel().is_open);
    let [cx, cy, cw, ch] = layout_v16.terminal;
    let pane = Rect::new(cx, cy, cw, ch);
    let (geom, wrapped) = composer_geometry_for_pane(pane, shell.terminal().composer());
    assert!(
        wrapped.line_count() >= 2,
        "expected wrapped lines in 960x720 with right panel open, got {}",
        wrapped.line_count()
    );

    // Every char boundary on line 1 roundtrips cleanly via byte_to_visual <-> visual_to_byte.
    let line1 = wrapped.lines().get(1).ok_or("missing wrapped line 1")?;
    let target_col = 3.min(line1.visual_cols);
    let expected_byte = wrapped.visual_to_byte(1, target_col);
    assert_eq!(wrapped.byte_to_visual(expected_byte), (1, target_col));

    // Clicking pixel coordinates of (row=1, col=target_col) inside terminal_composer jumps caret there!
    let click_x = geom.text_x + (target_col as f64) * COMPOSER_CELL_WIDTH;
    let click_y = geom.text_y + 1.0 * COMPOSER_LINE_HEIGHT + 4.0;
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: click_x,
            y: click_y,
            button: Some("left".into()),
            count: 1,
            target_id: None,
        }]),
        &clock,
        width,
        height,
    )?;
    assert!(shell.terminal().composer_focused());
    assert_eq!(shell.terminal().composer_cursor(), expected_byte);

    // Insert marker at jumped position to prove typing goes exactly where clicked.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::Text { text: "!".into() }]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(
        shell
            .terminal()
            .composer_draft()
            .get(expected_byte..expected_byte + 1),
        Some("!")
    );

    Ok(())
}

#[test]
fn selection_mouse_drag_double_triple_click_keyboard_chords_and_highlight_quads() -> TestResult {
    let clock = ManualClock::new(2_000);
    let mut shell = BoringShell::new();
    let width = 1_440u32;
    let height = 900u32;

    shell.terminal_mut().set_composer_focused(true);
    shell
        .terminal_mut()
        .set_composer_draft("cargo test workspace\nsecond line here");

    let [cx, cy, cw, ch] = compute_v16_layout(width, height, shell.right_panel().is_open).terminal;
    let pane = Rect::new(cx, cy, cw, ch);
    let (geom, _) = composer_geometry_for_pane(pane, shell.terminal().composer());

    // 1. Click-drag from col 0 to col 5 on row 0 selects "cargo".
    let y0 = geom.text_y + 4.0;
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            InjectEvent::PointerDown {
                x: geom.text_x,
                y: y0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: geom.text_x + 5.0 * COMPOSER_CELL_WIDTH,
                y: y0,
            },
            InjectEvent::PointerUp {
                x: geom.text_x + 5.0 * COMPOSER_CELL_WIDTH,
                y: y0,
                button: Some("left".into()),
            },
        ]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(
        shell.terminal().composer_copy_selection().as_deref(),
        Some("cargo")
    );

    // Scene renders crisp selection highlight quad behind selected run & keeps Boring/Fun layout invariant!
    let (boring_scene, boring_rects) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    assert!(
        boring_scene
            .quads
            .iter()
            .any(|q| q.id == "terminal_composer_sel_0" && q.width > 0.0),
        "active composer selection must render terminal_composer_sel_0 highlight quad"
    );
    shell.set_buddy_installed(true);
    shell.set_display_mode(DisplayMode::Fun);
    let (_, fun_rects) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    assert_eq!(
        boring_rects, fun_rects,
        "§3.4 layout invariance must hold with active composer selection"
    );
    shell.set_display_mode(DisplayMode::Boring);

    // 2. Typing replaces active selection cleanly.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::Text {
            text: "rust".into(),
        }]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(
        shell.terminal().composer_draft(),
        "rust test workspace\nsecond line here"
    );
    assert!(!shell.terminal().composer().has_selection());

    // 3. Double-click selects word ("test"), triple-click selects visual line.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: geom.text_x + 6.0 * COMPOSER_CELL_WIDTH,
            y: y0,
            button: Some("left".into()),
            count: 2,
            target_id: None,
        }]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(
        shell.terminal().composer_copy_selection().as_deref(),
        Some("test")
    );

    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: geom.text_x + 6.0 * COMPOSER_CELL_WIDTH,
            y: y0,
            button: Some("left".into()),
            count: 3,
            target_id: None,
        }]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(
        shell.terminal().composer_copy_selection().as_deref(),
        Some("rust test workspace")
    );

    // 4. Keyboard selection & editing chords: Cmd+A, Cmd+X cut, paste/type, Option+Shift+Left,
    // Cmd+Shift+Left, Option+Backspace, Cmd+Backspace.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![key_tap("a", &["cmd"], 1)]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(
        shell.composer_copy_selection().as_deref(),
        Some("rust test workspace\nsecond line here")
    );
    let cut = shell.composer_cut_selection();
    assert_eq!(
        cut.as_deref(),
        Some("rust test workspace\nsecond line here")
    );
    assert!(shell.terminal().composer_draft().is_empty());

    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            InjectEvent::Text {
                text: "one two three four".into(),
            },
            key_tap("arrowleft", &["alt", "shift"], 1),
        ]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(shell.composer_copy_selection().as_deref(), Some("four"));

    // Backspace deletes selection; Option+Backspace deletes previous word; Cmd+Backspace clears line.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            key_tap("backspace", &[], 1),
            key_tap("backspace", &["alt"], 1),
        ]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(shell.terminal().composer_draft(), "one two ");

    let _ = shell.inject_batch_in_viewport(
        &batch(vec![key_tap("arrowleft", &["cmd", "shift"], 1)]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(shell.composer_copy_selection().as_deref(), Some("one two "));

    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            key_tap("escape", &[], 1),
            key_tap("arrowright", &["cmd"], 1),
            key_tap("backspace", &["cmd"], 1),
        ]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(shell.terminal().composer_draft(), "");

    // Clicking terminal_viewport unfocuses composer cleanly.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("terminal_viewport".into()),
        }]),
        &clock,
        width,
        height,
    )?;
    assert!(!shell.terminal().composer_focused());

    Ok(())
}

#[test]
fn format_dropped_file_paths_handles_spaces_quotes_parens_metachars_and_multi_file() {
    assert_eq!(format_dropped_file_paths(&[]), "");
    assert_eq!(
        format_dropped_file_paths(&["/var/owo/src/main.rs".into()]),
        "/var/owo/src/main.rs"
    );
    assert_eq!(
        format_dropped_file_paths(&[
            "/tmp/hello world.txt".into(),
            "/tmp/report (final).pdf".into(),
            "/tmp/bob's$file;ls.sh".into(),
            "/tmp/clean_path-1.2@host:80+v2".into(),
        ]),
        "'/tmp/hello world.txt' '/tmp/report (final).pdf' '/tmp/bob'\\''s$file;ls.sh' /tmp/clean_path-1.2@host:80+v2"
    );
    assert_eq!(format_dropped_file_paths(&[String::new()]), "''");
}

#[test]
fn shell_file_drop_routes_to_composer_or_pty_and_toggles_drop_zone_highlight() -> TestResult {
    let clock = ManualClock::new(3_000);
    let mut shell = BoringShell::new();
    let width = 1_440u32;
    let height = 900u32;

    // Attach a local AF_UNIX socketpair to capture bytes routed directly to the active PTY.
    let (client_stream, mut pty_peer) = UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    let (_, rects) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    let comp_rect = find_rect(&rects, "terminal_composer").ok_or("missing terminal_composer")?;
    let view_rect = find_rect(&rects, "terminal_viewport").ok_or("missing terminal_viewport")?;
    let comp_pt = (
        comp_rect.x + comp_rect.width * 0.5,
        comp_rect.y + comp_rect.height * 0.5,
    );
    let view_pt = (
        view_rect.x + view_rect.width * 0.5,
        view_rect.y + view_rect.height * 0.5,
    );

    // 1. Hover over composer toggles file_drop_highlight quad; exit clears it.
    assert!(shell.set_file_drag_hover(true, Some(comp_pt), width, height));
    assert!(shell.file_drag_hover());
    assert!(shell.file_drag_over_composer());
    let (hover_scene, _) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    assert!(
        hover_scene
            .quads
            .iter()
            .any(|q| q.id == "file_drop_highlight"),
        "file drag hover must render file_drop_highlight quad"
    );
    assert!(shell.set_file_drag_hover(false, None, width, height));
    let (clear_scene, _) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    assert!(
        !clear_scene
            .quads
            .iter()
            .any(|q| q.id == "file_drop_highlight"),
        "clearing file drag hover must remove file_drop_highlight quad"
    );

    // 2. Drop over terminal_viewport while composer is unfocused sends shell-quoted paths directly to PTY!
    shell.terminal_mut().set_composer_focused(false);
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::DropFiles {
            x: view_pt.0,
            y: view_pt.1,
            paths: vec!["/tmp/my file (1).txt".into(), "/tmp/simple.rs".into()],
            target_id: None,
        }]),
        &clock,
        width,
        height,
    )?;
    let mut pty_buf = vec![0u8; 256];
    let n = pty_peer.read(&mut pty_buf)?;
    let pty_received = std::str::from_utf8(&pty_buf[..n])?;
    assert_eq!(pty_received, "'/tmp/my file (1).txt' /tmp/simple.rs");
    assert!(shell.terminal().composer_draft().is_empty());

    // 3. Drop over terminal_composer inserts shell-quoted path into composer and focuses it!
    assert!(shell.set_file_drag_hover(true, Some(comp_pt), width, height));
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::DropFiles {
            x: comp_pt.0,
            y: comp_pt.1,
            paths: vec!["/tmp/a b.png".into()],
            target_id: None,
        }]),
        &clock,
        width,
        height,
    )?;
    assert!(
        !shell.file_drag_hover(),
        "drop must clear drag hover highlight"
    );
    assert!(shell.terminal().composer_focused());
    assert_eq!(shell.terminal().composer_draft(), "'/tmp/a b.png'");

    // 4. Drop anywhere when composer is already focused appends with a space separator (or replaces selection).
    let _ = shell.handle_dropped_files(&["/tmp/next.log".into()], view_pt, width, height);
    assert_eq!(
        shell.terminal().composer_draft(),
        "'/tmp/a b.png' /tmp/next.log"
    );

    // Select all and drop replaces selection cleanly.
    shell.terminal_mut().composer_mut().select_all();
    let _ = shell.handle_dropped_files(&["/tmp/it's replaced.md".into()], comp_pt, width, height);
    assert_eq!(
        shell.terminal().composer_draft(),
        "'/tmp/it'\\''s replaced.md'"
    );

    Ok(())
}

#[test]
fn clicking_terminal_viewport_clears_panel_and_inline_edit_routes_all_keys_to_pty_and_shows_focus_cue(
) -> TestResult {
    let clock = ManualClock::new(4_000);
    let mut shell = BoringShell::new();
    let width = 1_440u32;
    let height = 900u32;

    let (client_stream, mut pty_peer) = UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    // Put composer draft in place, focus composer, then move focus to LeftRail and start an inline rename.
    shell.terminal_mut().set_composer_draft("pending draft");
    shell.terminal_mut().set_composer_focused(true);
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            key_tap("arrowleft", &["cmd"], 1),
            key_tap("arrowleft", &["cmd"], 1),
        ]),
        &clock,
        width,
        height,
    )?;
    assert!(shell.focused_panel().is_some());
    let active_sid = shell.left_rail().active_session_id().to_owned();
    assert!(shell.left_rail_mut().start_rename_session(&active_sid));
    assert!(shell.left_rail().inline_edit().is_some());

    // While composer + sidebar panel are active, terminal cursor must be hollow (not solid fill)
    // and no terminal_viewport_focus_border should be shown.
    let (unfocused_scene, _) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    let hollow_cursor = unfocused_scene
        .quads
        .iter()
        .find(|q| q.id == "terminal_cursor")
        .ok_or("missing terminal_cursor when unfocused")?;
    assert_eq!(
        hollow_cursor.color.a, 0,
        "terminal_cursor must be hollow when terminal_viewport does not have focus"
    );
    assert!(
        hollow_cursor.border_color.is_some() && hollow_cursor.border_width > 0.0,
        "hollow terminal_cursor must have a crisp accent border"
    );
    assert!(
        !unfocused_scene
            .quads
            .iter()
            .any(|q| q.id == "terminal_viewport_focus_border"),
        "terminal_viewport_focus_border must not render while terminal_viewport is unfocused"
    );

    // Click terminal_viewport: clears focused_panel, cancels inline edit, unfocuses composer,
    // focuses terminal_viewport.
    let click_outcome = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("terminal_viewport".into()),
        }]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(shell.focused_panel(), None);
    assert!(
        shell.left_rail().inline_edit().is_none(),
        "clicking terminal_viewport must cancel active inline edit"
    );
    assert!(!shell.terminal().composer_focused());
    assert_eq!(
        click_outcome.focused_id.as_deref(),
        Some("terminal_viewport")
    );

    // Visual focus cue: solid cursor + subtle active border, and NO composer caret despite non-empty draft.
    let (focused_scene, _) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    let solid_cursor = focused_scene
        .quads
        .iter()
        .find(|q| q.id == "terminal_cursor")
        .ok_or("missing terminal_cursor when focused")?;
    assert_eq!(
        solid_cursor.color.a, 255,
        "terminal_cursor must be solid when terminal_viewport has focus"
    );
    assert!(
        focused_scene
            .quads
            .iter()
            .any(|q| q.id == "terminal_viewport_focus_border"),
        "terminal_viewport_focus_border must render when terminal_viewport has focus"
    );
    assert!(
        !focused_scene
            .quads
            .iter()
            .any(|q| q.id == "terminal_composer_caret"),
        "composer caret must stay hidden when composer is unfocused (even with non-empty draft)"
    );

    // Route Enter (even with non-empty composer draft!), Escape, Arrows, Delete, Home, End, and text to PTY!
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            key_tap("enter", &[], 1),
            key_tap("escape", &[], 1),
            key_tap("arrowup", &[], 1),
            key_tap("arrowdown", &[], 1),
            key_tap("arrowright", &[], 1),
            key_tap("arrowleft", &[], 1),
            key_tap("delete", &[], 1),
            key_tap("home", &[], 1),
            key_tap("end", &[], 1),
            InjectEvent::Text { text: "ls".into() },
        ]),
        &clock,
        width,
        height,
    )?;

    let mut pty_buf = vec![0u8; 256];
    let n = pty_peer.read(&mut pty_buf)?;
    assert_eq!(
        &pty_buf[..n],
        b"\r\x1b\x1b[A\x1b[B\x1b[C\x1b[D\x1b[3~\x1b[H\x1b[Fls"
    );
    assert_eq!(
        shell.terminal().composer_draft(),
        "pending draft",
        "Enter in focused terminal_viewport must NOT submit or clear non-empty composer draft"
    );

    // Clicking terminal_composer restores composer focus: hollow cursor, caret visible,
    // and Enter submits the composer draft to the PTY.
    let comp_click = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("terminal_composer".into()),
        }]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(comp_click.focused_id.as_deref(), Some("terminal_composer"));
    assert!(shell.terminal().composer_focused());
    let (comp_scene, comp_hits_boring) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    assert!(
        comp_scene
            .quads
            .iter()
            .any(|q| q.id == "terminal_composer_caret"),
        "composer caret must appear when composer is focused"
    );
    assert!(
        !comp_scene
            .quads
            .iter()
            .any(|q| q.id == "terminal_viewport_focus_border"),
        "terminal_viewport_focus_border must hide when composer is focused"
    );
    let comp_cursor = comp_scene
        .quads
        .iter()
        .find(|q| q.id == "terminal_cursor")
        .ok_or("missing terminal_cursor when composer focused")?;
    assert_eq!(comp_cursor.color.a, 0);

    // §3.4 Strict Layout Invariance holds across Boring and Fun with focus cues active.
    shell.set_display_mode(DisplayMode::Fun);
    let (_, comp_hits_fun) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    assert_eq!(comp_hits_boring, comp_hits_fun);
    shell.set_display_mode(DisplayMode::Boring);

    // Enter inside focused composer submits draft + CR to PTY.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![key_tap("enter", &[], 1)]),
        &clock,
        width,
        height,
    )?;
    let n2 = pty_peer.read(&mut pty_buf)?;
    assert_eq!(&pty_buf[..n2], b"pending draft\r");
    assert!(shell.terminal().composer_draft().is_empty());

    // Clicking terminal_pane also normalizes focus to terminal_viewport.
    let pane_click = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("terminal_pane".into()),
        }]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(pane_click.focused_id.as_deref(), Some("terminal_viewport"));
    assert!(!shell.terminal().composer_focused());

    Ok(())
}

#[test]
fn shell_remote_url_host_path_and_plain_text_drops_route_cleanly_to_pty_and_composer() -> TestResult
{
    let clock = ManualClock::new(5_000);
    let mut shell = BoringShell::new();
    let width = 1_440u32;
    let height = 900u32;

    let (client_stream, mut pty_peer) = UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    let (_, rects) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    let comp_rect = find_rect(&rects, "terminal_composer").ok_or("missing terminal_composer")?;
    let view_rect = find_rect(&rects, "terminal_viewport").ok_or("missing terminal_viewport")?;
    let comp_pt = (
        comp_rect.x + comp_rect.width * 0.5,
        comp_rect.y + comp_rect.height * 0.5,
    );
    let view_pt = (
        view_rect.x + view_rect.width * 0.5,
        view_rect.y + view_rect.height * 0.5,
    );

    // 1. Remote SFTP/SSH URLs dropped on terminal_viewport go straight to attached PTY.
    shell.terminal_mut().set_composer_focused(false);
    let act1 = shell.handle_dropped_payload(
        &DroppedPayload::RemoteUrls(vec![
            "sftp://deploy@prod/var/log/app.log".into(),
            "ssh://dev@box/srv/my repo".into(),
        ]),
        view_pt,
        width,
        height,
    );
    assert_eq!(act1, "drop_urls:pty:2");
    let mut pty_buf = vec![0u8; 512];
    let n1 = pty_peer.read(&mut pty_buf)?;
    assert_eq!(
        std::str::from_utf8(&pty_buf[..n1])?,
        "sftp://deploy@prod/var/log/app.log 'ssh://dev@box/srv/my repo'"
    );

    // 2. Remote host:/path plain text dropped on terminal_viewport goes straight to PTY.
    let act2 = shell.handle_dropped_payload(
        &DroppedPayload::PlainText("ubuntu@10.0.0.5:/srv/my report.pdf\n".into()),
        view_pt,
        width,
        height,
    );
    assert_eq!(act2, "drop_text:pty:1");
    let n2 = pty_peer.read(&mut pty_buf)?;
    assert_eq!(
        std::str::from_utf8(&pty_buf[..n2])?,
        "'ubuntu@10.0.0.5:/srv/my report.pdf'"
    );

    // 3. Plain text snippet dropped on terminal_composer inserts unquoted and focuses composer;
    //    subsequent remote URL appends with a space separator.
    let act3 = shell.handle_dropped_payload(
        &DroppedPayload::PlainText("scp ".into()),
        comp_pt,
        width,
        height,
    );
    assert_eq!(act3, "drop_text:composer:1");
    assert!(shell.terminal().composer_focused());
    assert_eq!(shell.terminal().composer_draft(), "scp ");

    let act4 = shell.handle_dropped_payload(
        &DroppedPayload::PlainText("prod-box:/var/log/syslog".into()),
        comp_pt,
        width,
        height,
    );
    assert_eq!(act4, "drop_text:composer:1");
    assert_eq!(
        shell.terminal().composer_draft(),
        "scp prod-box:/var/log/syslog"
    );

    let act5 = shell.handle_dropped_payload(
        &DroppedPayload::RemoteUrls(vec!["https://example.com/a?x=1&y=2".into()]),
        view_pt,
        width,
        height,
    );
    assert_eq!(act5, "drop_urls:composer:1");
    assert_eq!(
        shell.terminal().composer_draft(),
        "scp prod-box:/var/log/syslog 'https://example.com/a?x=1&y=2'"
    );

    Ok(())
}
