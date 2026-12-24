//! Bit-for-bit render parity & incremental rebuild verification for `take_damage()` +
//! `CachedRowDrawList` row caching in `OwOMetalSurface` (`#463`).

use owo_mux::palette::{PaletteRegistry, DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME};
use owo_mux::raster::{SceneRasterTarget, TerminalCellMetrics};
use owo_mux::render_target::{Rect, RenderScene};
use owo_mux::shell::BoringShell;
use owo_mux::terminal_pane::TerminalSelection;
use owo_mux::terminal_surface::{
    OwOMetalSurface, SelectionMode, TerminalRenderOptions, TerminalSurface, TERM_CELL_WIDTH,
    TERM_LINE_HEIGHT, TERM_PAD_X, TERM_PAD_Y,
};
use owo_mux::terminal_vt::{FeedMode, GhosttyVt, TerminalVt};
use owo_mux::DisplayMode;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn assert_cached_matches_full_bit_for_bit(
    surface: &mut OwOMetalSurface<GhosttyVt>,
    rect: Rect,
    opts: TerminalRenderOptions<'_>,
    theme: &owo_mux::palette::ResolvedTheme,
    raster: &mut SceneRasterTarget,
    label: &str,
) -> TestResult {
    let w = rect.width.ceil().max(1.0) as u32;
    let h = rect.height.ceil().max(1.0) as u32;

    let mut cached_scene =
        RenderScene::new(w, h, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut cached_hits = Vec::new();
    surface.append_surface_scene_in_rect_with_options_cached(
        rect,
        opts,
        theme,
        &mut cached_scene,
        &mut cached_hits,
    );

    let mut full_scene = RenderScene::new(w, h, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut full_hits = Vec::new();
    surface.append_surface_scene_in_rect_with_options(
        rect,
        opts,
        theme,
        &mut full_scene,
        &mut full_hits,
    );

    assert_eq!(
        cached_scene.quads, full_scene.quads,
        "[{label}] cached quads drifted from full-grid render"
    );
    assert_eq!(
        cached_scene.texts, full_scene.texts,
        "[{label}] cached texts drifted from full-grid render"
    );
    assert_eq!(
        cached_scene.sprites, full_scene.sprites,
        "[{label}] cached sprites drifted from full-grid render"
    );
    assert_eq!(
        cached_hits, full_hits,
        "[{label}] cached hit_rects drifted from full-grid render"
    );

    let mut cached_rgba = Vec::new();
    let _ = raster.render_frame_into(&cached_scene, &mut cached_rgba)?;
    let mut full_rgba = Vec::new();
    let _ = raster.render_frame_into(&full_scene, &mut full_rgba)?;
    assert_eq!(
        cached_rgba, full_rgba,
        "[{label}] rasterized RGBA8 pixels drifted between cached and full-grid render"
    );
    Ok(())
}

#[test]
fn partial_row_cached_renders_match_full_grid_bit_for_bit_across_all_states() -> TestResult {
    let mut surface = OwOMetalSurface::new(GhosttyVt::new(90, 32)?);
    let rect = Rect::new(0.0, 0.0, 760.0, 720.0);
    surface.set_grid_content_rect(rect);

    let registry = PaletteRegistry::new();
    let boring_theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );
    let alt_theme = registry.resolve(
        DisplayMode::Boring,
        "graphite",
        DEFAULT_FUN_BIOME,
        false,
    );
    let mut raster = SceneRasterTarget::new()?;

    let default_opts = TerminalRenderOptions {
        viewport_focused: true,
        cursor_blink_visible: true,
        empty_placeholder: Some("$ waiting for shell..."),
    };

    // 1. Empty initial screen matches full render bit-for-bit.
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "empty-initial",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 32);

    // 2. Clean re-render with zero changes rebuilds 0 rows and matches bit-for-bit.
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "empty-clean-reframe",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 0);

    // 3. Populate 30 rich rows (truecolor, 256-color, inverse, curly colored underline,
    //    OSC-8 hyperlink, wide CJK, ZWJ emoji, combining mark, ligature punctuation).
    let mut events = Vec::new();
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
    for r in 0..28 {
        surface.feed_bytes(
            format!(
                "row-{r:02} \x1b[38;2;200;120;40;48;5;236mstyled\x1b[0m \x1b[7minv\x1b[0m\r\n"
            )
            .as_bytes(),
            FeedMode::Live,
            &mut events,
        );
    }
    surface.feed_bytes(
        format!(
            "\x1b[4:3;58:2:255:80:120m\x1b]8;;https://owo.dev/v2\x07link界\x1b]8;;\x07\x1b[0m \
             e\u{0301} {family} a -> b !== c\x1b[5D"
        )
        .as_bytes(),
        FeedMode::Live,
        &mut events,
    );
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "populated-initial",
    )?;

    // 4. Clean frame after populated render rebuilds strictly 0 rows.
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "populated-clean",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 0);

    // 5. Single-row cursor-addressed edit: must rebuild ONLY dirty + old/new cursor rows (<= 2 of 32).
    surface.feed_bytes(b"\x1b[6;1H\x1b[32mPATCHED_ROW_5\x1b[0m", FeedMode::Live, &mut events);
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "single-row-edit",
    )?;
    assert!(
        surface.last_row_cache_rebuilds() <= 2,
        "single-row edit must rebuild <= 2 rows (dirty + old/new cursor), got {}",
        surface.last_row_cache_rebuilds()
    );

    // 6. Cursor movement across rows without text edits: rebuilds only old + new cursor rows (<= 2).
    surface.feed_bytes(b"\x1b[15;12H", FeedMode::Live, &mut events);
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "cursor-move-only",
    )?;
    assert!(
        surface.last_row_cache_rebuilds() <= 2,
        "cursor move must rebuild <= 2 rows, got {}",
        surface.last_row_cache_rebuilds()
    );

    // 7. Cursor blink off/on and focus off/on rebuild ONLY cursor row (1 row) and match bit-for-bit.
    let blink_off = TerminalRenderOptions {
        viewport_focused: true,
        cursor_blink_visible: false,
        empty_placeholder: None,
    };
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        blink_off,
        &boring_theme,
        &mut raster,
        "cursor-blink-off",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 1);

    let unfocused = TerminalRenderOptions {
        viewport_focused: false,
        cursor_blink_visible: true,
        empty_placeholder: None,
    };
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        unfocused,
        &boring_theme,
        &mut raster,
        "viewport-unfocused",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 1);

    // 8. Cursor enters ligature span on row 28 (`a -> b !== c`), then changes DECSCUSR shape.
    surface.feed_bytes(b"\x1b[29;22H\x1b[5 q", FeedMode::Live, &mut events);
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "cursor-ligature-and-beam",
    )?;
    assert!(surface.last_row_cache_rebuilds() <= 2);

    // 9. Selection (Normal & Block), Cmd+F search, hover link, and IME preedit parity.
    surface.set_selection_with_mode(
        TerminalSelection {
            anchor: (2, 3),
            focus: (7, 14),
        },
        SelectionMode::Normal,
    );
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "selection-normal",
    )?;

    surface.set_selection_with_mode(
        TerminalSelection {
            anchor: (1, 4),
            focus: (6, 12),
        },
        SelectionMode::Block,
    );
    surface.open_search();
    surface.set_search_query("styled".into());
    let hover_pt = (
        TERM_PAD_X + 2.5 * TERM_CELL_WIDTH,
        TERM_PAD_Y + 28.5 * TERM_LINE_HEIGHT,
    );
    let _ = surface.handle_hover(hover_pt);
    surface.set_ime_preedit(Some("かな".into()));
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "selection-block-search-hover-ime",
    )?;
    surface.set_ime_preedit(None);
    surface.clear_hover();
    surface.close_search();
    surface.clear_selection();

    // 10. Scrollback history + scroll_offset > 0 + scroll back to bottom.
    for i in 0..40 {
        surface.feed_bytes(
            format!("scroll-line-{i:02}\r\n").as_bytes(),
            FeedMode::Live,
            &mut events,
        );
    }
    surface.vt_mut().scroll_lines(12);
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "scrollback-offset-12",
    )?;
    surface.vt_mut().scroll_to_bottom();
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "scrollback-bottom",
    )?;

    // 11. DEC 2026 synchronized update hold + ESU.
    surface.feed_bytes(b"\x1b[?2026h\x1b[3;1HHELD_TEXT", FeedMode::Live, &mut events);
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "dec-2026-hold",
    )?;
    surface.feed_bytes(b"\x1b[?2026l", FeedMode::Live, &mut events);
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "dec-2026-esu",
    )?;

    // 12. Alt-screen enter & exit.
    surface.feed_bytes(b"\x1b[?1049h\x1b[1;1HALT_VIEW", FeedMode::Live, &mut events);
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "alt-screen-enter",
    )?;
    surface.feed_bytes(b"\x1b[?1049l", FeedMode::Live, &mut events);
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &boring_theme,
        &mut raster,
        "alt-screen-exit",
    )?;

    // 13. Theme change, metrics change, and resize invalidate cleanly and match bit-for-bit.
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &alt_theme,
        &mut raster,
        "theme-swap",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 32);

    surface.set_cell_metrics(TerminalCellMetrics {
        font_size: 14.0,
        cell_width: 9.0,
        line_height: 22.0,
        scale: 1.0,
    });
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &alt_theme,
        &mut raster,
        "metrics-change",
    )?;

    surface.resize(70, 20)?;
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &alt_theme,
        &mut raster,
        "after-resize",
    )?;
    // 14. Wide char directly under cursor (solid block, hollow/unfocused, beam, blink toggle).
    surface.feed_bytes(
        b"\x1b[2J\x1b[1;1Hrow0\r\nwide \xE7\x95\x8C end\x1b[2;6H\x1b[2 q",
        FeedMode::Live,
        &mut events,
    );
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &alt_theme,
        &mut raster,
        "wide-char-solid-block-cursor",
    )?;
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        TerminalRenderOptions {
            viewport_focused: true,
            cursor_blink_visible: false,
            empty_placeholder: None,
        },
        &alt_theme,
        &mut raster,
        "wide-char-blink-off",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 1);
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        TerminalRenderOptions {
            viewport_focused: false,
            cursor_blink_visible: true,
            empty_placeholder: None,
        },
        &alt_theme,
        &mut raster,
        "wide-char-unfocused-hollow",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 1);

    // 15. Pure overlay toggles (IME preedit & search bar without scroll jump) rebuild 0 cached rows.
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &alt_theme,
        &mut raster,
        "restore-focus-before-overlay",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 1);
    surface.set_ime_preedit(Some("漢".into()));
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &alt_theme,
        &mut raster,
        "pure-overlay-ime-preedit",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 0);
    surface.open_search();
    surface.set_search_query("wide".into());
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &alt_theme,
        &mut raster,
        "pure-overlay-search-query",
    )?;
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &alt_theme,
        &mut raster,
        "pure-overlay-steady",
    )?;
    assert_eq!(surface.last_row_cache_rebuilds(), 0);
    surface.set_ime_preedit(None);
    surface.close_search();

    // 16. Inner DEC 2026 hold (>32-byte CSI overflows SyncFrameGate into GhosttyTerminal) +
    //     cursor blink/focus toggle must NOT leak uncommitted post-BSU cells onto cursor row.
    surface.feed_bytes(
        b"\x1b[?00000000000000000000000000000002026h\x1b[2;1HUNCOMMITTED_TORN_ROW",
        FeedMode::Live,
        &mut events,
    );
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        TerminalRenderOptions {
            viewport_focused: false,
            cursor_blink_visible: false,
            empty_placeholder: None,
        },
        &alt_theme,
        &mut raster,
        "inner-dec-2026-hold-blink-focus-toggle",
    )?;
    surface.feed_bytes(b"\x1b[?2026l", FeedMode::Live, &mut events);
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &alt_theme,
        &mut raster,
        "inner-dec-2026-esu-commit",
    )?;

    // 17. Clear back to empty (\x1b[3J\x1b[2J\x1b[H) restores welcome placeholder bit-for-bit.
    surface.clear_scrollback();
    assert_cached_matches_full_bit_for_bit(
        &mut surface,
        rect,
        default_opts,
        &alt_theme,
        &mut raster,
        "cleared-back-to-empty",
    )?;
    Ok(())
}

#[test]
fn boring_shell_build_scene_rebuilds_only_dirty_rows_on_partial_update() -> TestResult {
    let mut shell = BoringShell::with_v16_live_workspace(
        Some(std::path::PathBuf::from("/tmp")),
        Some("test-host".into()),
    );
    shell.terminal_mut().resize(80, 24)?;
    for r in 0..20 {
        shell
            .terminal_mut()
            .screen_mut()
            .feed_bytes(format!("shell-row-{r:02}\r\n").as_bytes());
    }

    // Prime cache with first build_scene.
    let _ = shell.build_scene(1440, 900, 1.0, 1_000)?;
    assert_eq!(shell.terminal().surface().last_row_cache_rebuilds(), 24);

    // Identical second build_scene rebuilds 0 rows.
    let _ = shell.build_scene(1440, 900, 1.0, 1_016)?;
    assert_eq!(shell.terminal().surface().last_row_cache_rebuilds(), 0);

    // Edit a single row in place -> build_scene rebuilds <= 2 rows (dirty + old/new cursor).
    shell
        .terminal_mut()
        .screen_mut()
        .feed_bytes(b"\x1b[4;1HUPDATED_IN_PLACE");
    let _ = shell.build_scene(1440, 900, 1.0, 1_032)?;
    assert!(
        shell.terminal().surface().last_row_cache_rebuilds() <= 2,
        "BoringShell::build_scene must rebuild <= 2 rows on single-row edit, got {}",
        shell.terminal().surface().last_row_cache_rebuilds()
    );
    Ok(())
}
