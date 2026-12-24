//! Regression & parity tests for #398:
//! - Single-pass `TerminalVt::visit_visible_rows` backed by `GhosttyRenderState::visit_visible_rows`
//! - Dirty-row damage preservation across consecutive feeds, scrollback, resize, palette, and DEC 2026
//! - `append_vt_surface_grid` single-pass call count reduction & full `RenderScene` fidelity

use std::cell::Cell;

use owo_ctl::agent_profile::AgentActivitySignal;
use owo_mux::palette::{PaletteRegistry, DEFAULT_BORING_PALETTE};
use owo_mux::render_target::{Rect, RenderScene, UnderlineStyle};
use owo_mux::terminal_pane::TerminalSelection;
use owo_mux::terminal_surface::{
    OwOMetalSurface, SelectionMode, TerminalRenderOptions, TerminalSurface, TERM_CELL_WIDTH,
    TERM_LINE_HEIGHT, TERM_PAD_X, TERM_PAD_Y,
};
use owo_mux::terminal_vt::{
    CellAttrs, CellView, CommandOutputSpan, CursorShape, CursorState, FeedMode, GhosttyVt,
    HyperlinkTarget, Rgb, RowSemanticPrompt, TermModes, TerminalError, TerminalImagePlacement,
    TerminalVt, VtDamage, VtEvent, VtPaletteRgb,
};
use owo_mux::DisplayMode;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnedCell {
    row: usize,
    col: u16,
    width: u8,
    ch: char,
    zerowidth: Vec<char>,
    attrs: CellAttrs,
    hyperlink_uri: Option<String>,
}

fn collect_via_single_pass(vt: &dyn TerminalVt) -> Vec<OwnedCell> {
    let mut out = Vec::new();
    vt.visit_visible_rows(&mut |row, cell| {
        out.push(OwnedCell {
            row,
            col: cell.col,
            width: cell.width,
            ch: cell.ch,
            zerowidth: cell.zerowidth.to_vec(),
            attrs: cell.attrs,
            hyperlink_uri: cell.hyperlink_uri.map(str::to_owned),
        });
    });
    out
}

fn collect_via_per_row(vt: &dyn TerminalVt) -> Vec<OwnedCell> {
    let mut out = Vec::new();
    for row in 0..usize::from(vt.rows()) {
        vt.visit_visible_row(row, &mut |cell| {
            out.push(OwnedCell {
                row,
                col: cell.col,
                width: cell.width,
                ch: cell.ch,
                zerowidth: cell.zerowidth.to_vec(),
                attrs: cell.attrs,
                hyperlink_uri: cell.hyperlink_uri.map(str::to_owned),
            });
        });
    }
    out
}

#[test]
fn ghostty_vt_visit_visible_rows_matches_per_row_across_styles_scrollback_alt_and_sync(
) -> TestResult {
    let mut vt = GhosttyVt::new(36, 8)?;
    let mut events = Vec::new();

    // Push lines into scrollback first so viewport offset testing has history.
    for i in 0..12 {
        vt.feed_bytes(
            format!("hist-{i:02} \x1b[38;5;{}midx\x1b[0m\r\n", 16 + i).as_bytes(),
            FeedMode::Live,
            &mut events,
        );
    }

    // Rich cell attributes: truecolor, 256-color, ANSI, inverse, bg-only, underline styles/colors,
    // OSC-8 hyperlink, combining mark, wide CJK, ZWJ family emoji, soft wrap.
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
    vt.feed_bytes(
        format!(
            "\x1b[38;2;12;34;56;48;2;78;90;100;1;2;3;9mTC\x1b[0m \
             \x1b[31;48;5;202;7mINV\x1b[0m \
             \x1b[4:3;58:2:255:80:120mCURLY\x1b[0m \
             \x1b[42m   \x1b[0m\r\n\
             \x1b]8;;https://owo.dev/v2\x07docs\x1b]8;;\x07 e\u{0301} \u{4E2D} {family}\r\n\
             012345678901234567890123456789012345wrapped"
        )
        .as_bytes(),
        FeedMode::Live,
        &mut events,
    );

    // 1. Live bottom viewport parity.
    assert_eq!(collect_via_single_pass(&vt), collect_via_per_row(&vt));

    // 2. Scrolled-up viewport parity.
    vt.scroll_lines(5);
    assert_eq!(vt.scroll_offset(), 5);
    assert_eq!(collect_via_single_pass(&vt), collect_via_per_row(&vt));
    let scrolled_cells = collect_via_single_pass(&vt);
    let top_row: String = scrolled_cells
        .iter()
        .filter(|c| c.row == 0 && c.width > 0)
        .map(|c| c.ch)
        .collect();
    assert!(
        top_row.starts_with("hist-"),
        "expected scrollback history at scrolled top row, got {top_row:?}"
    );
    vt.scroll_to_bottom();
    assert_eq!(vt.scroll_offset(), 0);
    assert_eq!(collect_via_single_pass(&vt), collect_via_per_row(&vt));

    // 3. DEC 2026 synchronized output hold freezes render state until ESU.
    let pre_bsu = collect_via_single_pass(&vt);
    vt.feed_bytes(b"\x1b[?2026h\x1b[1;1HOVERWRITE", FeedMode::Live, &mut events);
    assert!(vt.is_synchronized_update_active());
    assert_eq!(
        collect_via_single_pass(&vt),
        pre_bsu,
        "visit_visible_rows must stay frozen at pre-BSU frame during DEC 2026 hold"
    );
    vt.feed_bytes(b"\x1b[?2026l", FeedMode::Live, &mut events);
    assert!(!vt.is_synchronized_update_active());
    let post_esu = collect_via_single_pass(&vt);
    assert_eq!(post_esu, collect_via_per_row(&vt));
    let row0_after: String = post_esu
        .iter()
        .filter(|c| c.row == 0 && c.width > 0)
        .map(|c| c.ch)
        .collect();
    assert!(row0_after.starts_with("OVERWRITE"));

    // 4. Alt screen enter & exit parity.
    vt.feed_bytes(b"\x1b[?1049h\x1b[1;1HALT-SCREEN", FeedMode::Live, &mut events);
    assert!(vt.modes().contains(TermModes::ALT_SCREEN));
    assert_eq!(collect_via_single_pass(&vt), collect_via_per_row(&vt));
    vt.feed_bytes(b"\x1b[?1049l", FeedMode::Live, &mut events);
    assert!(!vt.modes().contains(TermModes::ALT_SCREEN));
    assert_eq!(collect_via_single_pass(&vt), collect_via_per_row(&vt));

    // 5. Resize & palette change parity.
    vt.resize(44, 10)?;
    let mut pal = vt.palette();
    pal.fg = Rgb::new(0xaa, 0xbb, 0xcc);
    vt.set_palette(pal);
    assert_eq!(collect_via_single_pass(&vt), collect_via_per_row(&vt));
    Ok(())
}

#[test]
fn ghostty_vt_take_damage_preserves_dirty_rows_across_consecutive_feeds_and_sync() -> TestResult {
    let mut vt = GhosttyVt::new(30, 10)?;
    let mut events = Vec::new();

    // Initial damage is Full, followed by Clean.
    assert_eq!(vt.take_damage(), VtDamage::Full);
    assert_eq!(vt.take_damage(), VtDamage::Partial(Vec::new()));

    // Two consecutive feeds on distinct rows before take_damage(): both rows must remain dirty.
    vt.feed_bytes(b"\x1b[2;1Hrow1", FeedMode::Live, &mut events);
    vt.feed_bytes(b"\x1b[6;1Hrow5", FeedMode::Live, &mut events);
    match vt.take_damage() {
        VtDamage::Partial(lines) => {
            assert!(
                lines.iter().any(|l| l.row == 1) && lines.iter().any(|l| l.row == 5),
                "expected rows 1 and 5 in partial damage, got {lines:?}"
            );
        }
        VtDamage::Full => {
            return Err("expected VtDamage::Partial for consecutive cursor-addressed writes".into());
        }
    }
    assert_eq!(vt.take_damage(), VtDamage::Partial(Vec::new()));

    // DEC 2026 hold suppresses damage until ESU, then exposes edited row.
    vt.feed_bytes(b"\x1b[?2026h\x1b[8;1Hrow7", FeedMode::Live, &mut events);
    assert_eq!(vt.take_damage(), VtDamage::Partial(Vec::new()));
    vt.feed_bytes(b"\x1b[?2026l", FeedMode::Live, &mut events);
    match vt.take_damage() {
        VtDamage::Partial(lines) => {
            assert!(
                lines.iter().any(|l| l.row == 7),
                "expected row 7 in partial damage after ESU, got {lines:?}"
            );
        }
        VtDamage::Full => {
            return Err("expected VtDamage::Partial after ESU single-row edit".into());
        }
    }
    assert_eq!(vt.take_damage(), VtDamage::Partial(Vec::new()));

    // Palette change and resize trigger Full damage then Clean.
    let mut pal = vt.palette();
    pal.bg = Rgb::new(0x11, 0x22, 0x33);
    vt.set_palette(pal);
    assert_eq!(vt.take_damage(), VtDamage::Full);
    assert_eq!(vt.take_damage(), VtDamage::Partial(Vec::new()));

    vt.resize(32, 10)?;
    assert_eq!(vt.take_damage(), VtDamage::Full);
    assert_eq!(vt.take_damage(), VtDamage::Partial(Vec::new()));
    Ok(())
}

struct CountingVt {
    inner: GhosttyVt,
    visit_rows_calls: Cell<usize>,
    visit_row_calls: Cell<usize>,
    visible_row_to_abs_calls: Cell<usize>,
}

impl CountingVt {
    fn new(cols: u16, rows: u16) -> Result<Self, TerminalError> {
        Ok(Self {
            inner: GhosttyVt::new(cols, rows)?,
            visit_rows_calls: Cell::new(0),
            visit_row_calls: Cell::new(0),
            visible_row_to_abs_calls: Cell::new(0),
        })
    }

    fn reset_counts(&self) {
        self.visit_rows_calls.set(0);
        self.visit_row_calls.set(0);
        self.visible_row_to_abs_calls.set(0);
    }
}

impl TerminalVt for CountingVt {
    fn cols(&self) -> u16 {
        self.inner.cols()
    }
    fn rows(&self) -> u16 {
        self.inner.rows()
    }
    fn generation(&self) -> u64 {
        self.inner.generation()
    }
    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalError> {
        self.inner.resize(cols, rows)
    }
    fn feed_bytes(&mut self, data: &[u8], mode: FeedMode, out_events: &mut Vec<VtEvent>) {
        self.inner.feed_bytes(data, mode, out_events);
    }
    fn modes(&self) -> TermModes {
        self.inner.modes()
    }
    fn cursor(&self) -> CursorState {
        self.inner.cursor()
    }
    fn scroll_offset(&self) -> usize {
        self.inner.scroll_offset()
    }
    fn scrollback_len(&self) -> usize {
        self.inner.scrollback_len()
    }
    fn scrollback_bytes(&self) -> usize {
        self.inner.scrollback_bytes()
    }
    fn scroll_region(&self) -> (u16, u16) {
        self.inner.scroll_region()
    }
    fn scroll_lines(&mut self, delta: isize) {
        self.inner.scroll_lines(delta);
    }
    fn scroll_to_bottom(&mut self) {
        self.inner.scroll_to_bottom();
    }
    fn clear_scrollback(&mut self) {
        self.inner.clear_scrollback();
    }
    fn is_synchronized_update_active(&self) -> bool {
        self.inner.is_synchronized_update_active()
    }
    fn flush_expired_sync_update(&mut self, out_events: &mut Vec<VtEvent>) -> bool {
        self.inner.flush_expired_sync_update(out_events)
    }
    fn force_flush_sync_update(&mut self, out_events: &mut Vec<VtEvent>) {
        self.inner.force_flush_sync_update(out_events);
    }
    fn set_palette(&mut self, palette: VtPaletteRgb) {
        self.inner.set_palette(palette);
    }
    fn palette(&self) -> VtPaletteRgb {
        self.inner.palette()
    }
    fn title(&self) -> Option<&str> {
        self.inner.title()
    }
    fn cwd(&self) -> Option<&str> {
        self.inner.cwd()
    }
    fn cwd_host(&self) -> &str {
        self.inner.cwd_host()
    }
    fn osc_agent_signal(&self) -> Option<AgentActivitySignal> {
        self.inner.osc_agent_signal()
    }
    fn bell_count(&self) -> u64 {
        self.inner.bell_count()
    }
    fn take_damage(&mut self) -> VtDamage {
        self.inner.take_damage()
    }
    fn visit_visible_row(&self, vis_row: usize, f: &mut dyn FnMut(CellView<'_>)) {
        self.visit_row_calls
            .set(self.visit_row_calls.get().saturating_add(1));
        self.inner.visit_visible_row(vis_row, f);
    }
    fn visit_visible_rows(&self, f: &mut dyn FnMut(usize, CellView<'_>)) {
        self.visit_rows_calls
            .set(self.visit_rows_calls.get().saturating_add(1));
        self.inner.visit_visible_rows(f);
    }
    fn visit_abs_row(&self, abs_row: usize, f: &mut dyn FnMut(CellView<'_>)) -> bool {
        self.inner.visit_abs_row(abs_row, f)
    }
    fn visible_row_to_abs(&self, vis_row: usize) -> Option<usize> {
        self.visible_row_to_abs_calls
            .set(self.visible_row_to_abs_calls.get().saturating_add(1));
        self.inner.visible_row_to_abs(vis_row)
    }
    fn total_row_count(&self) -> usize {
        self.inner.total_row_count()
    }
    fn hyperlink_at_abs(&self, abs_row: usize, col: usize) -> Option<HyperlinkTarget> {
        self.inner.hyperlink_at_abs(abs_row, col)
    }
    fn recent_scrollback_tail(&self, max_lines: usize) -> Vec<String> {
        self.inner.recent_scrollback_tail(max_lines)
    }
    fn line_text(&self, row: u16) -> Option<String> {
        self.inner.line_text(row)
    }
    fn visible_lines(&self) -> Vec<String> {
        self.inner.visible_lines()
    }
    fn search_matches(&mut self, query: &str, max_matches: usize) -> Option<Vec<(usize, u16, u16)>> {
        self.inner.search_matches(query, max_matches)
    }
    fn row_semantic_prompt_at_abs(&self, abs_row: usize) -> RowSemanticPrompt {
        self.inner.row_semantic_prompt_at_abs(abs_row)
    }
    fn command_output_span_at(&self, abs_row: usize) -> Option<CommandOutputSpan> {
        self.inner.command_output_span_at(abs_row)
    }
    fn latest_command_output_span(&self, max_row: usize) -> Option<CommandOutputSpan> {
        self.inner.latest_command_output_span(max_row)
    }
    fn image_placements(&self) -> &[TerminalImagePlacement] {
        self.inner.image_placements()
    }
}

#[test]
fn append_vt_surface_grid_uses_single_pass_visit_visible_rows_and_preserves_scene_fidelity(
) -> TestResult {
    let mut surface = OwOMetalSurface::new(CountingVt::new(160, 50)?);
    let rect = Rect::new(0.0, 0.0, 1400.0, 1200.0);
    surface.set_grid_content_rect(rect);

    let theme = PaletteRegistry::new().resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        "pixel-biome",
        false,
    );

    // 1. Empty buffer emits welcome placeholder, cursor, and zero term_run/term_bg in a single pass.
    surface.vt_ref().reset_counts();
    let mut empty_scene =
        RenderScene::new(1400, 1200, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut empty_hits = Vec::new();
    surface.append_surface_scene_in_rect_with_options(
        rect,
        TerminalRenderOptions {
            viewport_focused: true,
            cursor_blink_visible: true,
            empty_placeholder: Some("$ ready"),
        },
        &theme,
        &mut empty_scene,
        &mut empty_hits,
    );
    assert_eq!(surface.vt_ref().visit_rows_calls.get(), 1);
    assert_eq!(surface.vt_ref().visible_row_to_abs_calls.get(), 1);
    assert!(empty_scene.texts.iter().any(|t| t.id == "term_welcome_line"));
    assert!(empty_scene.quads.iter().any(|q| q.id == "terminal_cursor"));
    assert!(!empty_scene.texts.iter().any(|t| t.id.starts_with("term_run_")));

    // 2. Populated 160x50 grid with colors, hyperlinks, selection, search, hover, wide chars, ligature split.
    let mut events = Vec::new();
    for r in 0..48 {
        surface.feed_bytes(
            format!("row-{r:02} \x1b[38;2;200;120;40mval\x1b[0m\r\n").as_bytes(),
            FeedMode::Live,
            &mut events,
        );
    }
    surface.feed_bytes(
        concat!(
            "\x1b[4:3;58:2:255:80:120m\x1b]8;;https://owo.dev\x07link界\x1b]8;;\x07\x1b[0m ",
            "a -> b\x1b[3D"
        )
        .as_bytes(),
        FeedMode::Live,
        &mut events,
    );
    surface.set_selection_with_mode(
        TerminalSelection {
            anchor: (0, 0),
            focus: (2, 8),
        },
        SelectionMode::Normal,
    );
    surface.open_search();
    surface.set_search_query("row-05".into());
    let hover_pt = (
        TERM_PAD_X + 2.5 * TERM_CELL_WIDTH,
        TERM_PAD_Y + 48.5 * TERM_LINE_HEIGHT,
    );
    assert_eq!(surface.handle_hover(hover_pt), Some("https://owo.dev"));

    surface.vt_ref().reset_counts();
    let mut scene = RenderScene::new(1400, 1200, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut hits = Vec::new();
    surface.append_surface_scene(true, &theme, &mut scene, &mut hits);

    assert_eq!(
        surface.vt_ref().visit_rows_calls.get(),
        1,
        "160x50 render must invoke visit_visible_rows strictly once"
    );
    assert!(
        surface.vt_ref().visit_row_calls.get() <= 1,
        "160x50 render must invoke visit_visible_row at most once (cursor ligature split), got {}",
        surface.vt_ref().visit_row_calls.get()
    );
    assert_eq!(
        surface.vt_ref().visible_row_to_abs_calls.get(),
        1,
        "160x50 render must resolve visible_row_to_abs once per frame instead of 50x"
    );

    // Verify full scene fidelity: hyperlink hit_rect + styled underline + selection + search + cursor + ligature split.
    assert!(hits
        .iter()
        .any(|h| h.id == "term_link_48_0" && h.extra.get("uri").and_then(|v| v.as_str()) == Some("https://owo.dev")));
    let link_run = scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_48_0")
        .ok_or("missing styled hyperlink run on row 48")?;
    assert_eq!(link_run.display_text(), "link界");
    assert_eq!(
        link_run.cell_grid_style().map(|s| s.underline_style),
        Some(UnderlineStyle::Curly)
    );
    assert!(scene.quads.iter().any(|q| q.id == "terminal_sel_0"));
    assert!(scene.quads.iter().any(|q| q.id == "term_search_active_5_0"));
    assert!(scene.quads.iter().any(|q| q.id == "terminal_cursor"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.id.starts_with("term_run_48_") && t.cell_grid_style().is_some_and(|s| s.disable_ligatures)));

    // 3. When cursor is hidden (?25l), visit_visible_row call count is strictly 0.
    surface.feed_bytes(b"\x1b[?25l", FeedMode::Live, &mut events);
    surface.vt_ref().reset_counts();
    let mut hidden_scene =
        RenderScene::new(1400, 1200, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut hidden_hits = Vec::new();
    surface.append_surface_scene(true, &theme, &mut hidden_scene, &mut hidden_hits);
    assert_eq!(surface.vt_ref().visit_rows_calls.get(), 1);
    assert_eq!(surface.vt_ref().visit_row_calls.get(), 0);
    Ok(())
}

#[test]
fn review_regressions_decscusr_overflow_inner_sync_hold_and_hidden_empty_buffer() -> TestResult {
    // 1. >32-byte zero-padded DECSCUSR overflows CsiObserver but still reconciles via render_state.
    let mut vt = GhosttyVt::new(24, 6)?;
    let mut events = Vec::new();
    vt.feed_bytes(
        b"\x1b[00000000000000000000000000000005 q",
        FeedMode::Live,
        &mut events,
    );
    assert_eq!(vt.cursor().shape, CursorShape::Beam);

    // 2. Leading-zero CSI ?02026h and >32-byte inner DEC 2026 hold stay frozen across concurrent
    //    set_palette / set_scrollback_max_bytes until ESU.
    vt.feed_bytes(b"\x1b[1;1HBEFORE", FeedMode::Live, &mut events);
    let pre = collect_via_single_pass(&vt);
    vt.feed_bytes(b"\x1b[?02026h\x1b[1;1HTORN_A", FeedMode::Live, &mut events);
    assert!(vt.is_synchronized_update_active());
    assert_eq!(collect_via_single_pass(&vt), pre);
    vt.feed_bytes(b"\x1b[?2026l", FeedMode::Live, &mut events);
    assert!(!vt.is_synchronized_update_active());
    assert_eq!(collect_via_single_pass(&vt), collect_via_per_row(&vt));

    // >32-byte CSI overflows SyncFrameGate into inner GhosttyTerminal sync hold.
    let pre_inner = collect_via_single_pass(&vt);
    vt.feed_bytes(
        b"\x1b[?00000000000000000000000000000002026h\x1b[1;1HTORN_B",
        FeedMode::Live,
        &mut events,
    );
    assert!(vt.is_synchronized_update_active());
    let mut pal = vt.palette();
    pal.fg = Rgb::new(0x11, 0x22, 0x33);
    vt.set_palette(pal);
    vt.set_scrollback_max_bytes(256 * 1024)?;
    assert_eq!(
        collect_via_single_pass(&vt),
        pre_inner,
        "inner DEC 2026 hold must keep visit_visible_rows frozen across concurrent mutations"
    );
    vt.feed_bytes(b"\x1b[?2026l", FeedMode::Live, &mut events);
    assert!(!vt.is_synchronized_update_active());
    assert_eq!(collect_via_single_pass(&vt), collect_via_per_row(&vt));

    // 3. Empty buffer with hidden space (\x1b[8m \x1b[0m) + active selection + focused block cursor
    //    emits welcome placeholder with zero stray term_bg_/term_run_/term_link_ items.
    let mut empty_surface = OwOMetalSurface::new(GhosttyVt::new(24, 6)?);
    let rect = Rect::new(0.0, 0.0, 320.0, 180.0);
    empty_surface.set_grid_content_rect(rect);
    empty_surface.feed_bytes(b"\x1b[8m \x1b[0m\x1b[1;1H", FeedMode::Live, &mut events);
    empty_surface.set_selection_with_mode(
        TerminalSelection {
            anchor: (0, 0),
            focus: (0, 4),
        },
        SelectionMode::Normal,
    );
    let theme = PaletteRegistry::new().resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        "pixel-biome",
        false,
    );
    let mut scene = RenderScene::new(320, 180, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut hits = Vec::new();
    empty_surface.append_surface_scene(true, &theme, &mut scene, &mut hits);
    assert!(scene.texts.iter().any(|t| t.id == "term_welcome_line"));
    assert!(!scene.texts.iter().any(|t| t.id.starts_with("term_run_")));
    assert!(!scene.quads.iter().any(|q| q.id.starts_with("term_bg_")));
    assert!(!hits.iter().any(|h| h.id.starts_with("term_link_")));
    Ok(())
}

#[test]
fn vt_mirror_types_reexported_from_owo_ghostty_vt_523() {
    use std::any::TypeId;

    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::TerminalColor>(),
        TypeId::of::<owo_ghostty_vt::VtColor>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::TermModes>(),
        TypeId::of::<owo_ghostty_vt::TermModes>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::CursorShape>(),
        TypeId::of::<owo_ghostty_vt::CursorShape>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::CursorState>(),
        TypeId::of::<owo_ghostty_vt::CursorState>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::UnderlineStyle>(),
        TypeId::of::<owo_ghostty_vt::UnderlineStyle>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::CellAttrs>(),
        TypeId::of::<owo_ghostty_vt::CellAttrs>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::CellView<'static>>(),
        TypeId::of::<owo_ghostty_vt::CellView<'static>>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::HyperlinkTarget>(),
        TypeId::of::<owo_ghostty_vt::HyperlinkTarget>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::FeedMode>(),
        TypeId::of::<owo_ghostty_vt::FeedMode>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::VtEvent>(),
        TypeId::of::<owo_ghostty_vt::VtEvent>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::VtLineDamage>(),
        TypeId::of::<owo_ghostty_vt::VtLineDamage>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::VtDamage>(),
        TypeId::of::<owo_ghostty_vt::VtDamage>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::VtPaletteRgb>(),
        TypeId::of::<owo_ghostty_vt::VtPalette>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::RowSemanticPrompt>(),
        TypeId::of::<owo_ghostty_vt::RowSemanticPrompt>()
    );
    assert_eq!(
        TypeId::of::<owo_mux::terminal_vt::TerminalImageLayer>(),
        TypeId::of::<owo_ghostty_vt::ImageLayer>()
    );
}

#[test]
fn ghostty_vt_strips_unhandled_notification_and_resize_bursts_preserving_order_523() -> TestResult {
    let mut vt = GhosttyVt::new(80, 24)?;
    let mut events = vec![VtEvent::Bell];

    // Interleave handled events with a burst of unhandled desktop notifications and window resizes.
    let mut payload = Vec::new();
    payload.extend_from_slice(b"\x1b]2;before\x07");
    for _ in 0..256 {
        payload.extend_from_slice(b"\x1b]9;spam\x07\x1b[8;24;80t");
    }
    payload.extend_from_slice(b"\x07\x1b]2;after\x07");

    vt.feed_bytes(&payload, FeedMode::Live, &mut events);
    assert_eq!(
        events,
        vec![
            VtEvent::Bell,
            VtEvent::TitleChanged(Some("before".to_owned())),
            VtEvent::Bell,
            VtEvent::TitleChanged(Some("after".to_owned())),
        ]
    );
    Ok(())
}
