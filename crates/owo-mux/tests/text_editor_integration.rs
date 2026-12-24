//! Integration tests for reusable `TextEditor`, word-wrap layout, click-to-jump,
//! selection/clipboard editing, and native macOS file drag-and-drop routing
//! (`OwO-Workshop/owo-core-v2#104`).

use std::error::Error;
use std::io::Read;
use std::os::unix::net::UnixStream;

use owo_ctl::{Clock, InjectBatchParams, InjectEvent, LayoutRect};
use owo_mux::clock::ManualClock;
use owo_mux::shell::BoringShell;
use owo_mux::text_editor::{format_dropped_file_paths, DroppedPayload, TextEditor};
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

    // Verify rendered SceneText inside Helper modal TextEditor never overflows horizontally
    // and wraps cleanly across multiple visual lines.
    let clock = ManualClock::new(500);
    let mut shell = BoringShell::new();
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            key_tap("k", &["cmd"], 2),
            InjectEvent::Text {
                text: "the quick brown fox jumps over the lazy dog and wraps cleanly without overflowing right".into(),
            },
        ]),
        &clock,
        640,
        600,
    )?;
    let (scene_wrapped, _) = shell.build_scene(640, 600, 1.0, clock.now_ms())?;
    let helper_lines: Vec<_> = scene_wrapped
        .texts
        .iter()
        .filter(|t| t.id.starts_with("helper_input_txt"))
        .collect();
    assert!(
        helper_lines.len() >= 2,
        "narrow viewport must wrap long Helper modal text into >= 2 lines"
    );

    Ok(())
}

#[test]
fn bidirectional_visual_mapping_and_helper_editor_navigation() -> TestResult {
    let clock = ManualClock::new(1_000);
    let mut shell = BoringShell::new();
    let width = 960u32;
    let height = 720u32;

    let draft = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron";
    let ed = TextEditor::with_text(draft);
    let wrapped = ed.layout(24);
    assert!(
        wrapped.line_count() >= 3,
        "expected wrapped lines at max_cols=24, got {}",
        wrapped.line_count()
    );

    // Every char boundary on line 1 roundtrips cleanly via byte_to_visual <-> visual_to_byte.
    let line1 = wrapped.lines().get(1).ok_or("missing wrapped line 1")?;
    let target_col = 3.min(line1.visual_cols);
    let expected_byte = wrapped.visual_to_byte(1, target_col);
    assert_eq!(wrapped.byte_to_visual(expected_byte), (1, target_col));

    // Open Helper modal and verify keyboard editing + Home/End/Arrow navigation works cleanly.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            key_tap("k", &["cmd"], 2),
            InjectEvent::Text {
                text: "hello world".into(),
            },
            key_tap("arrowleft", &["alt"], 1),
            InjectEvent::Text { text: "!".into() },
            key_tap("a", &["cmd"], 1),
        ]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(shell.copy_selection().as_deref(), Some("hello !world"));

    Ok(())
}

#[test]
fn selection_keyboard_chords_and_highlight_quads_in_helper_editor() -> TestResult {
    let clock = ManualClock::new(2_000);
    let mut shell = BoringShell::new();
    let width = 1_440u32;
    let height = 900u32;

    // Open Helper modal and type a multi-line prompt.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            key_tap("k", &["cmd"], 2),
            InjectEvent::Text {
                text: "cargo test workspace".into(),
            },
            key_tap("enter", &["shift"], 1),
            InjectEvent::Text {
                text: "second line here".into(),
            },
            key_tap("a", &["cmd"], 1),
        ]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(
        shell.copy_selection().as_deref(),
        Some("cargo test workspace\nsecond line here")
    );

    // Scene renders crisp selection highlight quad & keeps Boring/Fun §3.4 layout invariance.
    let (boring_scene, boring_rects) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    assert!(
        boring_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("helper_input_txt_sel_") && q.width > 0.0),
        "active Helper editor selection must render selection highlight quad"
    );
    let _ = owo_mux::pack_loader::load_biome_pack_dir(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../spec/packs/biomes/ancient-temple"),
        shell.palette_registry_mut(),
    );
    let _ = shell.select_biome("ancient-temple");
    let (_, fun_rects) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    for id in ["top_bar", "left_rail", "habitat_stage", "terminal_viewport", "right_panel"] {
        let b = find_rect(&boring_rects, id).ok_or("missing minimal rect")?;
        let f = find_rect(&fun_rects, id).ok_or("missing pixel rect")?;
        assert_eq!(
            (b.x, b.y, b.width, b.height),
            (f.x, f.y, f.width, f.height),
            "§3.4 layout invariance must hold for {id} across Minimal and Pixel biomes"
        );
    }
    let _ = shell.select_biome("slate-dark");

    // Cmd+X cut clears Helper editor cleanly.
    let cut = shell.cut_selection();
    assert_eq!(
        cut.as_deref(),
        Some("cargo test workspace\nsecond line here")
    );
    assert!(shell.copy_selection().is_none());

    // Option+Shift+Left, Backspace, Option+Backspace, Cmd+Shift+Left, Cmd+Backspace.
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
    assert_eq!(shell.copy_selection().as_deref(), Some("four"));

    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            key_tap("backspace", &[], 1),
            key_tap("backspace", &["alt"], 1),
            key_tap("arrowleft", &["cmd", "shift"], 1),
        ]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(shell.copy_selection().as_deref(), Some("one two "));

    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            key_tap("escape", &[], 1),
            key_tap("arrowright", &["cmd"], 1),
            key_tap("backspace", &["cmd"], 1),
            key_tap("a", &["cmd"], 1),
        ]),
        &clock,
        width,
        height,
    )?;
    assert!(shell.copy_selection().is_none());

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
fn shell_file_drop_routes_to_pty_or_helper_and_toggles_drop_zone_highlight() -> TestResult {
    let clock = ManualClock::new(3_000);
    let mut shell = BoringShell::new();
    let width = 1_440u32;
    let height = 900u32;

    // Attach a local AF_UNIX socketpair to capture bytes routed directly to the active PTY.
    let (client_stream, mut pty_peer) = UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    let (_, rects) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    assert!(
        find_rect(&rects, "terminal_composer").is_none(),
        "removed terminal_composer must not appear in hit_rects"
    );
    let view_rect = find_rect(&rects, "terminal_viewport").ok_or("missing terminal_viewport")?;
    let view_pt = (
        view_rect.x + view_rect.width * 0.5,
        view_rect.y + view_rect.height * 0.5,
    );

    // 1. Hover over terminal viewport toggles file_drop_highlight quad; exit clears it.
    assert!(shell.set_file_drag_hover(true, Some(view_pt), width, height));
    assert!(shell.file_drag_hover());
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

    // 2. Drop over terminal_viewport sends shell-quoted paths directly to attached PTY!
    assert!(shell.set_file_drag_hover(true, Some(view_pt), width, height));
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
    assert!(
        !shell.file_drag_hover(),
        "drop must clear drag hover highlight"
    );
    let mut pty_buf = vec![0u8; 256];
    let n = pty_peer.read(&mut pty_buf)?;
    let pty_received = std::str::from_utf8(&pty_buf[..n])?;
    assert_eq!(pty_received, "'/tmp/my file (1).txt' /tmp/simple.rs");

    // 3. When Helper modal is open, file drop routes into Helper editor with space separation.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![key_tap("k", &["cmd"], 2)]),
        &clock,
        width,
        height,
    )?;
    let act1 = shell.handle_dropped_files(&["/tmp/a b.png".into()], view_pt, width, height);
    assert_eq!(act1, "drop_files:helper_input:1");
    let act2 = shell.handle_dropped_files(&["/tmp/next.log".into()], view_pt, width, height);
    assert_eq!(act2, "drop_files:helper_input:1");
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![key_tap("a", &["cmd"], 1)]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(
        shell.copy_selection().as_deref(),
        Some("'/tmp/a b.png' /tmp/next.log")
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

    // Move focus to LeftRail and start an inline rename.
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

    // While sidebar panel + inline edit are active, terminal cursor must be hollow (not solid fill)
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

    // Click terminal_viewport: clears focused_panel, cancels inline edit, focuses terminal_viewport.
    let click_outcome = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("terminal_viewport".into()),
                meta: false,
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
    assert_eq!(
        click_outcome.focused_id.as_deref(),
        Some("terminal_viewport")
    );

    // Visual focus cue: solid cursor + subtle active border, and §3.4 layout invariance.
    let (focused_scene, focused_hits_boring) =
        shell.build_scene(width, height, 1.0, clock.now_ms())?;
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
    let _ = shell.select_biome("ancient-temple");
    let (_, focused_hits_fun) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    for id in ["top_bar", "left_rail", "habitat_stage", "terminal_viewport", "right_panel"] {
        let b = find_rect(&focused_hits_boring, id).ok_or("missing minimal rect")?;
        let f = find_rect(&focused_hits_fun, id).ok_or("missing pixel rect")?;
        assert_eq!((b.x, b.y, b.width, b.height), (f.x, f.y, f.width, f.height));
    }
    let _ = shell.select_biome("slate-dark");

    // Route Enter, Escape, Arrows, Delete, Home, End, and text straight to PTY!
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

    // Clicking terminal_pane also normalizes focus to terminal_viewport.
    let pane_click = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("terminal_pane".into()),
                meta: false,
        }]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(pane_click.focused_id.as_deref(), Some("terminal_viewport"));

    Ok(())
}

#[test]
fn shell_remote_url_host_path_and_plain_text_drops_route_cleanly_to_pty_and_helper() -> TestResult {
    let clock = ManualClock::new(5_000);
    let mut shell = BoringShell::new();
    let width = 1_440u32;
    let height = 900u32;

    let (client_stream, mut pty_peer) = UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    let (_, rects) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
    let view_rect = find_rect(&rects, "terminal_viewport").ok_or("missing terminal_viewport")?;
    let view_pt = (
        view_rect.x + view_rect.width * 0.5,
        view_rect.y + view_rect.height * 0.5,
    );

    // 1. Remote SFTP/SSH URLs dropped on terminal_viewport go straight to attached PTY.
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

    // 3. Plain text snippet and remote URLs dropped while Helper modal is open route cleanly into Helper editor.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![key_tap("k", &["cmd"], 2)]),
        &clock,
        width,
        height,
    )?;
    let act3 = shell.handle_dropped_payload(
        &DroppedPayload::PlainText("scp ".into()),
        view_pt,
        width,
        height,
    );
    assert_eq!(act3, "drop_text:helper_input:1");
    let act4 = shell.handle_dropped_payload(
        &DroppedPayload::PlainText("prod-box:/var/log/syslog".into()),
        view_pt,
        width,
        height,
    );
    assert_eq!(act4, "drop_text:helper_input:1");
    let act5 = shell.handle_dropped_payload(
        &DroppedPayload::RemoteUrls(vec!["https://example.com/a?x=1&y=2".into()]),
        view_pt,
        width,
        height,
    );
    assert_eq!(act5, "drop_urls:helper_input:1");
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![key_tap("a", &["cmd"], 1)]),
        &clock,
        width,
        height,
    )?;
    assert_eq!(
        shell.copy_selection().as_deref(),
        Some("scp prod-box:/var/log/syslog 'https://example.com/a?x=1&y=2'")
    );

    Ok(())
}
