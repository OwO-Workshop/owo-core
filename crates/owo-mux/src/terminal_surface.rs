//! Seam 2: Backend-agnostic terminal viewport surface (`TerminalSurface`) and Metal scene adapter
//! (`OwOMetalSurface<E: TerminalVt>`), pinned to `grid_content_rect`.
//!
//! Owns all interactive viewport state decoupled from `shell.rs`:
//! - Single/word/line/block selection (`Shift+Click` extend, `Option+Drag` rectangular block,
//!   viewport-edge drag auto-scroll, and scrollback-eviction row adjustment).
//! - Fractional vertical & horizontal trackpad scroll accumulators, `?1007h` alternate-screen
//!   wheel-to-arrow translation, and proportional mouse-mode wheel bursts.
//! - Hover URL/OSC-8 link highlight state (`HoveredLinkSpan`).
//! - `⌘F` in-terminal scrollback & viewport search (`⌘G`/`⇧⌘G`) with match highlights.
//! - Inline IME preedit state & `cursor_viewport_rect()` for Wave 3 AppKit wiring.
//! - VT-authoritative `CellGridSpan` and styled/colored underline emission into `RenderScene`.

use std::sync::Arc;

use owo_ctl::LayoutRect;

use crate::palette::ResolvedTheme;
use crate::raster::TerminalCellMetrics;
use crate::render_target::{
    wcag_contrast_ratio, CellGridSpan, CellGridStyle, ColorRgba, Rect, RenderScene, SceneQuad,
    SceneSprite, SceneText, TextAlign, UnderlineStyle, Z_PANEL,
};
use crate::terminal_input::{
    encode_key_event, encode_mouse_event, TerminalKey, TerminalKeyEventKind, TerminalModifiers,
    TerminalMouseAction, TerminalMouseButton,
};
use crate::terminal_link::hovered_link_span_in_vt;
use crate::terminal_pane::{contrast_on, TerminalSelection};
use crate::terminal_vt::{
    resolve_terminal_color, CellView, CursorShape, FeedMode, GhosttyVt, PromptJumpDirection,
    PromptJumpResult, RowSemanticPrompt, TermModes, TerminalError, TerminalImageLayer,
    TerminalImagePlacement, TerminalVt, UnderlineStyle as VtUnderlineStyle, VtDamage, VtEvent,
};
use crate::DisplayMode;

/// Default monospace terminal font size in logical points (`Variant #16`).
pub const TERM_FONT_SIZE: f64 = 13.0;
/// Default terminal row height in logical points (`Variant #16`).
pub const TERM_LINE_HEIGHT: f64 = 21.0;
/// Physical-pixel-aligned `0xProto` `13pt` cell width (`16px @ 2x`, `8px @ 1x`) eliminating fractional column jitter.
pub const TERM_CELL_WIDTH: f64 = 8.0;
/// Horizontal padding inside `grid_content_rect`.
pub const TERM_PAD_X: f64 = 16.0;
/// Vertical padding inside `grid_content_rect`.
pub const TERM_PAD_Y: f64 = 14.0;

/// Kitty Unicode placeholder codepoint (`U+10EEEE`); never rendered as visible text.
const KITTY_UNICODE_PLACEHOLDER: char = '\u{10EEEE}';

/// Z-layer ordering strictly within `Z_PANEL (10) .. Z_CHROME_ORNAMENT (20)` so Fun ornaments
/// (`z = 20..25`), popovers (`Z_POPOVER = 30`), and `Z_MODAL_SCRIM (40)` always composite above
/// terminal images and text, while keeping cursor/selection/search/hover visible over `BelowText` images.
const Z_TERM_IMAGE_BELOW_BG: u8 = Z_PANEL;
const Z_TERM_CELL_BG: u8 = Z_PANEL + 1;
const Z_TERM_CELLS: u8 = Z_PANEL + 2;
const Z_TERM_IMAGE_ABOVE_TEXT: u8 = Z_PANEL + 3;
const Z_TERM_IME: u8 = Z_PANEL + 4;
const Z_TERM_SEARCH_BAR: u8 = Z_PANEL + 5;

/// Hard cap on stored search matches to keep scrollback search sub-millisecond.
const MAX_SEARCH_MATCHES: usize = 10_000;
/// Maximum lines emitted per single scroll event burst.
const MAX_SCROLL_LINES_PER_EVENT: f64 = 24.0;

/// Selection granularity/shape active in [`TerminalSurface`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionMode {
    #[default]
    Normal,
    Word,
    Line,
    Block,
}

/// A single visible-column match located on an absolute VT buffer row (`0..total_row_count`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub abs_row: usize,
    pub start_col: u16,
    pub end_col: u16,
}

/// Visible highlight segments for the terminal link currently under the pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoveredLinkSpan {
    pub target: String,
    /// Visible `(vis_row, start_col, end_col)` inclusive segments spanning the hovered link.
    pub segments: Vec<(u16, u16, u16)>,
}

impl HoveredLinkSpan {
    /// Returns `true` when visible cell `(vis_row, col)` falls inside this hovered link span.
    #[must_use]
    pub fn contains_cell(&self, vis_row: u16, col: u16) -> bool {
        self.segments
            .iter()
            .any(|&(r, c0, c1)| r == vis_row && col >= c0 && col <= c1)
    }
}

/// Outcome returned by [`TerminalSurface::handle_scroll_precise`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceScrollAction {
    /// No scroll input (zero delta).
    None,
    /// Sub-line fractional delta accumulated cleanly without stepping a full line yet.
    Accumulated,
    /// Primary scrollback viewport scrolled to `offset` lines above live bottom.
    Scrollback { offset: usize },
    /// Encoded PTY bytes (mouse wheel bursts or `?1007h` alt-screen arrow keys) to write.
    PtyBytes(Vec<u8>),
}

/// State for the `⌘F` in-terminal scrollback/viewport search bar.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalSurfaceSearch {
    pub open: bool,
    pub query: String,
    pub matches: Vec<SearchMatch>,
    pub active_match_idx: Option<usize>,
}

impl TerminalSurfaceSearch {
    /// Returns `(current_1_based, total_matches)` for UI badge display (`"0/0"` when empty).
    #[must_use]
    pub fn match_summary(&self) -> (usize, usize) {
        let total = self.matches.len();
        let current = self
            .active_match_idx
            .filter(|&i| i < total)
            .map_or(0, |i| i + 1);
        (current, total)
    }

    /// Returns the currently highlighted match, if any.
    #[must_use]
    pub fn active_match(&self) -> Option<SearchMatch> {
        self.active_match_idx
            .and_then(|idx| self.matches.get(idx).copied())
    }
}

/// Seam 2: Backend-agnostic terminal viewport surface pinned to `grid_content_rect`.
pub trait TerminalSurface {
    /// Returns the logical `grid_content_rect` this surface is currently pinned to.
    fn grid_content_rect(&self) -> Rect;

    /// Updates the logical `grid_content_rect` for pointer hit-testing, cursor geometry, and rendering.
    fn set_grid_content_rect(&mut self, rect: Rect);

    /// Borrows the underlying Seam 1 [`TerminalVt`] engine.
    fn vt(&self) -> &dyn TerminalVt;

    /// Exact logical rectangle of the live cursor inside `grid_content_rect` for IME candidate placement.
    /// Returns `None` when scrolled up into history or when the grid has zero drawable area.
    fn cursor_viewport_rect(&self) -> Option<Rect>;

    /// Sets or clears the inline IME composition preedit string rendered at the live cursor cell.
    fn set_ime_preedit(&mut self, preedit: Option<String>);

    /// Returns the active inline IME composition preedit string, if any.
    fn ime_preedit(&self) -> Option<&str>;

    /// Returns `true` while a pointer selection drag is active inside this surface.
    fn is_selecting(&self) -> bool;

    /// Returns the active cell selection, if any.
    fn selection(&self) -> Option<TerminalSelection>;

    /// Returns the active [`SelectionMode`].
    fn selection_mode(&self) -> SelectionMode;

    /// Clears any active selection and drag anchor.
    fn clear_selection(&mut self);

    /// Extracts selected text respecting soft wraps (normal/word/line) or rectangular columns (block).
    fn selected_text(&self) -> Option<String>;

    /// Handles a pointer click/press (`count = 1` single / `Shift+Click` extend / `Option+Drag` block,
    /// `count = 2` word selection, `count >= 3` logical line selection).
    fn handle_click_count(&mut self, pt: (f64, f64), count: u32, mods: TerminalModifiers) -> bool;

    /// Handles pointer drag movement, updating Normal/Word/Line/Block selection and performing
    /// viewport-edge drag auto-scroll when dragging above or below `grid_content_rect`.
    fn handle_drag(&mut self, pt: (f64, f64), mods: TerminalModifiers) -> bool;

    /// Completes an active pointer selection drag.
    fn handle_pointer_up(&mut self);

    /// Updates hovered URL/OSC-8 link highlight state for `pt` inside `grid_content_rect`.
    fn handle_hover(&mut self, pt: (f64, f64)) -> Option<&str>;

    /// Returns the currently hovered link span, if any.
    fn hovered_link(&self) -> Option<&HoveredLinkSpan>;

    /// Clears hovered link state (e.g. pointer left viewport or modal opened).
    fn clear_hover(&mut self);

    /// Handles precise fractional vertical/horizontal trackpad scroll (`dx`, `dy` in lines),
    /// accumulating sub-line deltas, translating `?1007h` alt-screen wheel to arrows, or emitting
    /// proportional mouse-mode wheel bursts.
    fn handle_scroll_precise(
        &mut self,
        pt: (f64, f64),
        dx: f64,
        dy: f64,
        mods: TerminalModifiers,
        pty_attached: bool,
    ) -> SurfaceScrollAction;

    /// Opens and focuses the `⌘F` in-terminal search bar.
    fn open_search(&mut self);

    /// Closes the `⌘F` in-terminal search bar and clears match highlights.
    fn close_search(&mut self);

    /// Returns read-only search bar and match state.
    fn search_state(&self) -> &TerminalSurfaceSearch;

    /// Updates the `⌘F` search query, recomputes matches across scrollback + viewport, and jumps
    /// to the closest match.
    fn set_search_query(&mut self, query: String);

    /// Advances to the next search match (`⌘G`), scrolling it into view.
    fn search_next(&mut self) -> Option<SearchMatch>;

    /// Moves to the previous search match (`⇧⌘G`), scrolling it into view.
    fn search_prev(&mut self) -> Option<SearchMatch>;

    /// Selects all retained content in the active screen buffer (`⌘A`).
    fn select_all(&mut self) -> bool;

    /// Jumps the viewport to the previous or next `OSC 133` semantic prompt mark.
    fn prompt_jump(&mut self, direction: PromptJumpDirection) -> PromptJumpResult;

    /// Selects the `OSC 133` command-output block at 0-based visible row `vis_row` (or the latest
    /// command output when `None`), returning the extracted text without mutating existing selection
    /// when no command output matches.
    fn select_command_output(&mut self, vis_row: Option<usize>) -> Option<String>;

    /// Clears scrollback history, visible primary screen, selection, and search highlights.
    fn clear_scrollback(&mut self);

    /// Emits VT-authoritative cell runs, styled/colored underlines, selection quads, hover link
    /// underline, search highlights/bar, cursor, and inline IME preedit into `scene`.
    fn append_surface_scene(
        &self,
        viewport_focused: bool,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    );
}

/// Rendering options for empty-buffer status, viewport focus, and cursor blink visibility.
#[derive(Debug, Clone, Copy)]
pub struct TerminalRenderOptions<'a> {
    pub viewport_focused: bool,
    pub cursor_blink_visible: bool,
    pub empty_placeholder: Option<&'a str>,
}

/// Cached cell-run draw primitives for a single visible terminal row (`#463`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CachedRowDrawList {
    pub quads: Vec<SceneQuad>,
    pub texts: Vec<SceneText>,
    pub hit_rects: Vec<LayoutRect>,
    pub has_content: bool,
}

impl CachedRowDrawList {
    fn clear(&mut self) {
        self.quads.clear();
        self.texts.clear();
        self.hit_rects.clear();
        self.has_content = false;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RowCacheKey {
    cols: u16,
    rows: u16,
    rect_bits: [u64; 4],
    metrics_bits: [u64; 3],
    theme_id: String,
    theme_mode: DisplayMode,
    theme_colors: [ColorRgba; 8],
    scroll_offset: usize,
    base_abs_row: Option<usize>,
    alt_screen: bool,
    selection: Option<TerminalSelection>,
    selection_mode: SelectionMode,
    hovered_link: Option<HoveredLinkSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CursorCacheState {
    row: usize,
    col: usize,
    active: bool,
    show: bool,
    solid_block: bool,
    wide: bool,
    shape: CursorShape,
}

#[derive(Debug, Default)]
struct RowDrawCache {
    key: Option<RowCacheKey>,
    last_cursor: Option<CursorCacheState>,
    rows: Vec<CachedRowDrawList>,
    last_rebuilt_rows: usize,
}

/// Concrete Seam 2 Metal scene surface parameterized over any Seam 1 [`TerminalVt`] backend
/// (defaulting to [`GhosttyVt`]).
#[derive(Debug)]
pub struct OwOMetalSurface<E: TerminalVt = GhosttyVt> {
    vt: E,
    grid_content_rect: Rect,
    metrics: TerminalCellMetrics,
    selection: Option<TerminalSelection>,
    selection_mode: SelectionMode,
    select_anchor: Option<(usize, u16)>,
    word_anchor_span: Option<((usize, u16), (usize, u16))>,
    scroll_accum_y: f64,
    scroll_accum_x: f64,
    hovered_link: Option<HoveredLinkSpan>,
    search: TerminalSurfaceSearch,
    ime_preedit: Option<String>,
    row_cache: RowDrawCache,
    last_known_alt: bool,
    last_known_history: usize,
}

impl<E: TerminalVt> OwOMetalSurface<E> {
    /// Creates a new surface wrapping `vt` with an empty initial `grid_content_rect`.
    #[must_use]
    pub fn new(vt: E) -> Self {
        let last_known_alt = vt.modes().contains(TermModes::ALT_SCREEN);
        let last_known_history = vt.scrollback_len();
        Self {
            vt,
            grid_content_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
            metrics: TerminalCellMetrics::default(),
            selection: None,
            selection_mode: SelectionMode::Normal,
            select_anchor: None,
            word_anchor_span: None,
            scroll_accum_y: 0.0,
            scroll_accum_x: 0.0,
            hovered_link: None,
            search: TerminalSurfaceSearch::default(),
            ime_preedit: None,
            row_cache: RowDrawCache::default(),
            last_known_alt,
            last_known_history,
        }
    }

    /// Number of visible rows rebuilt during the most recent cached render call (`#463`).
    #[must_use]
    pub const fn last_row_cache_rebuilds(&self) -> usize {
        self.row_cache.last_rebuilt_rows
    }

    /// Invalidates all cached per-row draw lists so the next cached render rebuilds the full grid.
    pub fn invalidate_row_cache(&mut self) {
        self.row_cache.key = None;
        self.row_cache.last_cursor = None;
        self.row_cache.rows.clear();
        self.row_cache.last_rebuilt_rows = 0;
    }

    /// Reconciles selection, hover, and open search state after an out-of-band VT mutation
    /// performed on a [`crate::pty_pool::PtyWorkerPool`] shard thread.
    pub fn reconcile_external_vt_mutation(&mut self) {
        let now_alt = self.vt.modes().contains(TermModes::ALT_SCREEN);
        let after_history = self.vt.scrollback_len();
        if self.last_known_alt != now_alt
            || (!now_alt && after_history == 0 && self.last_known_history > 0)
        {
            self.select_anchor = None;
            self.word_anchor_span = None;
            self.clear_selection();
            self.hovered_link = None;
        } else if let Some(sel) = self.selection {
            self.set_selection_with_mode(sel, self.selection_mode);
        }
        self.last_known_alt = now_alt;
        self.last_known_history = after_history;
        if self.search.open && !self.search.query.is_empty() {
            self.recompute_search_matches(false);
        }
    }

    /// Returns the active font-measured physical-pixel-aligned cell metrics for this surface.
    #[must_use]
    pub const fn cell_metrics(&self) -> TerminalCellMetrics {
        self.metrics
    }

    /// Updates the font-measured cell metrics used for hit-testing, cursor placement, and rendering.
    pub fn set_cell_metrics(&mut self, metrics: TerminalCellMetrics) {
        if metrics.font_size.is_finite()
            && metrics.font_size > 0.0
            && metrics.cell_width.is_finite()
            && metrics.cell_width > 0.0
            && metrics.line_height.is_finite()
            && metrics.line_height > 0.0
        {
            self.metrics = metrics;
            let cell_w_px = metrics.cell_width.round().max(1.0) as u32;
            let cell_h_px = metrics.line_height.round().max(1.0) as u32;
            self.vt.set_cell_pixel_size(cell_w_px, cell_h_px);
        }
    }

    /// Advances playing Kitty Graphics animations to `now_ms`, returning next frame timestamp in ms.
    pub fn tick_kitty_animations(&mut self, now_ms: u64) -> Option<u64> {
        self.vt.tick_kitty_animations(now_ms)
    }

    /// Borrows the concrete VT engine.
    #[must_use]
    pub const fn vt_ref(&self) -> &E {
        &self.vt
    }

    /// Mutably borrows the concrete VT engine.
    pub fn vt_mut(&mut self) -> &mut E {
        &mut self.vt
    }

    /// Resets transient pointer/scroll/IME gestures (e.g. on session switch or focus loss).
    pub fn reset_transient_gestures(&mut self) {
        self.select_anchor = None;
        self.word_anchor_span = None;
        self.scroll_accum_y = 0.0;
        self.scroll_accum_x = 0.0;
        self.hovered_link = None;
        self.ime_preedit = None;
    }

    /// Sets a selection explicitly (preserving backwards compatibility with `Vt100Screen::set_selection`).
    pub fn set_selection(&mut self, selection: TerminalSelection) {
        self.set_selection_with_mode(selection, SelectionMode::Normal);
    }

    /// Sets a selection with explicit [`SelectionMode`], clamping endpoints to valid grid bounds.
    pub fn set_selection_with_mode(&mut self, selection: TerminalSelection, mode: SelectionMode) {
        let max_row = self.vt.total_row_count().saturating_sub(1);
        let max_col = self.vt.cols().saturating_sub(1);
        self.selection = Some(TerminalSelection {
            anchor: (
                selection.anchor.0.min(max_row),
                selection.anchor.1.min(max_col),
            ),
            focus: (
                selection.focus.0.min(max_row),
                selection.focus.1.min(max_col),
            ),
        });
        self.selection_mode = mode;
    }

    /// Resizes the inner VT grid and clamps any active selection to the new bounds.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalError> {
        self.vt.resize(cols, rows)?;
        if let Some(sel) = self.selection {
            self.set_selection_with_mode(sel, self.selection_mode);
        }
        self.hovered_link = None;
        if self.search.open && !self.search.query.is_empty() {
            self.recompute_search_matches(false);
        }
        Ok(())
    }

    /// Feeds VT bytes while preserving selection accuracy across scrollback ring eviction
    /// and clearing selection cleanly on alternate-screen transitions or history clear.
    pub fn feed_bytes(&mut self, data: &[u8], mode: FeedMode, out_events: &mut Vec<VtEvent>) {
        let was_alt = self.vt.modes().contains(TermModes::ALT_SCREEN);
        let prev_history = self.vt.scrollback_len();
        let eviction_probe = if !was_alt && self.selection.is_some() {
            self.capture_selection_eviction_probe()
        } else {
            None
        };
        let sync_was_active = self.vt.is_synchronized_update_active();

        self.vt.feed_bytes(data, mode, out_events);
        let may_have_scrolled = sync_was_active
            || data
                .iter()
                .any(|&b| matches!(b, b'\n' | 0x0b | 0x0c | b'\x1b'));
        self.finish_vt_mutation(was_alt, prev_history, eviction_probe, may_have_scrolled);
    }

    /// Flushes an expired `?2026h` synchronized update while keeping selection, hover, and search
    /// state consistent with the committed mutation.
    pub fn flush_expired_sync_update(&mut self, out_events: &mut Vec<VtEvent>) -> bool {
        let was_alt = self.vt.modes().contains(TermModes::ALT_SCREEN);
        let prev_history = self.vt.scrollback_len();
        let eviction_probe = if !was_alt && self.selection.is_some() {
            self.capture_selection_eviction_probe()
        } else {
            None
        };
        let flushed = self.vt.flush_expired_sync_update(out_events);
        if flushed {
            self.finish_vt_mutation(was_alt, prev_history, eviction_probe, true);
        }
        flushed
    }

    /// Immediately flushes any buffered `?2026h` synchronized update while keeping selection, hover,
    /// and search state consistent with the committed mutation.
    pub fn force_flush_sync_update(&mut self, out_events: &mut Vec<VtEvent>) {
        let was_alt = self.vt.modes().contains(TermModes::ALT_SCREEN);
        let prev_history = self.vt.scrollback_len();
        let eviction_probe = if !was_alt && self.selection.is_some() {
            self.capture_selection_eviction_probe()
        } else {
            None
        };
        self.vt.force_flush_sync_update(out_events);
        self.finish_vt_mutation(was_alt, prev_history, eviction_probe, true);
    }

    fn finish_vt_mutation(
        &mut self,
        was_alt: bool,
        prev_history: usize,
        eviction_probe: Option<SelectionEvictionProbe>,
        may_have_scrolled: bool,
    ) {
        let now_alt = self.vt.modes().contains(TermModes::ALT_SCREEN);
        let after_history = self.vt.scrollback_len();
        // Clear unconditionally on alt-screen toggle or explicit full history wipe (CSI 3 J).
        // Multi-line page eviction (0 < after_history < prev_history) shifts surviving rows cleanly.
        if was_alt != now_alt || (!now_alt && after_history == 0 && prev_history > 0) {
            self.select_anchor = None;
            self.word_anchor_span = None;
            self.clear_selection();
            self.hovered_link = None;
        } else if let Some(probe) = eviction_probe {
            self.adjust_selection_for_eviction(probe, may_have_scrolled);
        }
        self.last_known_alt = now_alt;
        self.last_known_history = after_history;

        // shortcut: rescans open search matches on PTY feed, upgrade to dirty-flag/incremental scan if streaming heavy output with Cmd+F open.
        if self.search.open && !self.search.query.is_empty() {
            self.recompute_search_matches(false);
        }
    }

    /// Maps a logical viewport point inside `grid_content_rect` to 0-based visible `(row, col)`.
    #[must_use]
    pub fn point_to_grid_cell_in_rect(&self, rect: Rect, pt: (f64, f64)) -> Option<(u16, u16)> {
        point_to_grid_cell_with_metrics(rect, self.vt.cols(), self.vt.rows(), pt, self.metrics)
    }

    /// Maps a logical viewport point inside `grid_content_rect` to `(abs_row, col)`.
    #[must_use]
    pub fn point_to_abs_cell_in_rect(&self, rect: Rect, pt: (f64, f64)) -> Option<(usize, u16)> {
        let (vis_row, col) = self.point_to_grid_cell_in_rect(rect, pt)?;
        let abs_row = self.vt.visible_row_to_abs(usize::from(vis_row))?;
        Some((abs_row, col))
    }

    /// Returns the exact logical cursor rectangle for an explicit `grid_content_rect`.
    #[must_use]
    pub fn cursor_viewport_rect_in_rect(&self, rect: Rect) -> Option<Rect> {
        cursor_viewport_rect_for_metrics(&self.vt, rect, self.metrics)
    }

    /// Emits the full terminal surface scene pinned to an explicit `rect` (used by `PtyStreamTerminal`
    /// without mutating `&self` during render).
    pub fn append_surface_scene_in_rect(
        &self,
        rect: Rect,
        viewport_focused: bool,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        self.append_surface_scene_in_rect_with_blink(
            rect,
            viewport_focused,
            true,
            theme,
            scene,
            hit_rects,
        );
    }

    /// Emits the full terminal surface scene with deterministic cursor blink phase visibility.
    pub fn append_surface_scene_in_rect_with_blink(
        &self,
        rect: Rect,
        viewport_focused: bool,
        cursor_blink_visible: bool,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        self.append_surface_scene_in_rect_with_options(
            rect,
            TerminalRenderOptions {
                viewport_focused,
                cursor_blink_visible,
                empty_placeholder: None,
            },
            theme,
            scene,
            hit_rects,
        );
    }

    /// Emits the full terminal surface scene with explicit focus, blink, and empty-status options.
    pub fn append_surface_scene_in_rect_with_options(
        &self,
        rect: Rect,
        opts: TerminalRenderOptions<'_>,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        append_vt_surface_grid(
            &self.vt,
            SurfaceRenderOverlay {
                selection: self.selection,
                selection_mode: self.selection_mode,
                hovered_link: self.hovered_link.as_ref(),
                search: &self.search,
                ime_preedit: self.ime_preedit.as_deref(),
                metrics: self.metrics,
                cursor_blink_visible: opts.cursor_blink_visible,
                empty_placeholder: opts.empty_placeholder,
            },
            rect,
            opts.viewport_focused,
            theme,
            scene,
            hit_rects,
        );
    }

    /// Emits the terminal surface scene using `TerminalVt::take_damage()` and per-row
    /// [`CachedRowDrawList`] caching (`#463`), rebuilding only dirty + old/new cursor rows
    /// on `VtDamage::Partial` while matching [`Self::append_surface_scene_in_rect_with_options`]
    /// bit-for-bit.
    pub fn append_surface_scene_in_rect_with_options_cached(
        &mut self,
        rect: Rect,
        opts: TerminalRenderOptions<'_>,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        append_vt_surface_grid_cached(
            &mut self.vt,
            &mut self.row_cache,
            SurfaceRenderOverlay {
                selection: self.selection,
                selection_mode: self.selection_mode,
                hovered_link: self.hovered_link.as_ref(),
                search: &self.search,
                ime_preedit: self.ime_preedit.as_deref(),
                metrics: self.metrics,
                cursor_blink_visible: opts.cursor_blink_visible,
                empty_placeholder: opts.empty_placeholder,
            },
            rect,
            opts.viewport_focused,
            theme,
            scene,
            hit_rects,
        );
    }

    /// Emits the cached terminal surface scene pinned to `self.grid_content_rect`.
    pub fn append_surface_scene_cached(
        &mut self,
        viewport_focused: bool,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let rect = self.grid_content_rect;
        self.append_surface_scene_in_rect_with_options_cached(
            rect,
            TerminalRenderOptions {
                viewport_focused,
                cursor_blink_visible: true,
                empty_placeholder: None,
            },
            theme,
            scene,
            hit_rects,
        );
    }

    /// Computes a lightweight hash fingerprint of interactive surface overlay state
    /// (selection, mode, hover link, search bar, IME preedit) for scene caching.
    #[must_use]
    pub fn overlay_fingerprint(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |v: u64| {
            h ^= v;
            h = h.wrapping_mul(0x0100_0000_01b3);
        };
        if let Some(sel) = self.selection {
            mix(1);
            mix(sel.anchor.0 as u64);
            mix(u64::from(sel.anchor.1));
            mix(sel.focus.0 as u64);
            mix(u64::from(sel.focus.1));
            mix(self.selection_mode as u64);
        } else {
            mix(0);
        }
        if let Some(ref hov) = self.hovered_link {
            mix(2);
            mix(hov.segments.len() as u64);
            for &(r, c0, c1) in &hov.segments {
                mix((u64::from(r) << 32) | (u64::from(c0) << 16) | u64::from(c1));
            }
        } else {
            mix(0);
        }
        mix(u64::from(self.search.open));
        mix(self.search.matches.len() as u64);
        mix(self.search.active_match_idx.unwrap_or(usize::MAX) as u64);
        for b in self.search.query.as_bytes() {
            mix(u64::from(*b));
        }
        if let Some(ref preedit) = self.ime_preedit {
            mix(3);
            for b in preedit.as_bytes() {
                mix(u64::from(*b));
            }
        } else {
            mix(0);
        }
        h
    }

    fn capture_selection_eviction_probe(&self) -> Option<SelectionEvictionProbe> {
        let sel = self.selection?;
        let ((start_row, _), _) = sel.normalized();
        let total = self.vt.total_row_count();
        if start_row >= total {
            return None;
        }
        let row0_hash = hash_abs_row(&self.vt, 0)?;
        let start_hash = hash_abs_row(&self.vt, start_row)?;
        let next_hash = if start_row + 1 < total {
            hash_abs_row(&self.vt, start_row + 1)
        } else {
            None
        };
        Some(SelectionEvictionProbe {
            start_row,
            row0_hash,
            start_hash,
            next_hash,
        })
    }

    fn adjust_selection_for_eviction(
        &mut self,
        probe: SelectionEvictionProbe,
        may_have_scrolled: bool,
    ) {
        if !may_have_scrolled {
            return;
        }
        // Fast O(1) path: if row 0 and the selection start row are unchanged, nothing evicted.
        if hash_abs_row(&self.vt, 0) == Some(probe.row0_hash)
            && hash_abs_row(&self.vt, probe.start_row) == Some(probe.start_hash)
        {
            return;
        }
        let total = self.vt.total_row_count();
        let search_top = probe.start_row.min(total.saturating_sub(1));
        let mut found_row = None;
        for candidate in (0..=search_top).rev() {
            if hash_abs_row(&self.vt, candidate) != Some(probe.start_hash) {
                continue;
            }
            if let Some(expected_next) = probe.next_hash {
                if candidate + 1 >= total
                    || hash_abs_row(&self.vt, candidate + 1) != Some(expected_next)
                {
                    continue;
                }
            }
            found_row = Some(candidate);
            break;
        }
        match found_row {
            Some(new_start) => {
                let shift = probe.start_row.saturating_sub(new_start);
                if shift > 0 {
                    if let Some(ref mut sel) = self.selection {
                        if sel.anchor.0 < shift || sel.focus.0 < shift {
                            self.select_anchor = None;
                            self.word_anchor_span = None;
                            self.clear_selection();
                            return;
                        }
                        sel.anchor.0 -= shift;
                        sel.focus.0 -= shift;
                    }
                    if let Some(ref mut anchor) = self.select_anchor {
                        anchor.0 = anchor.0.saturating_sub(shift);
                    }
                    if let Some((ref mut a, ref mut b)) = self.word_anchor_span {
                        a.0 = a.0.saturating_sub(shift);
                        b.0 = b.0.saturating_sub(shift);
                    }
                }
            }
            None => {
                // Selected row was evicted past the top of the scrollback ring.
                self.select_anchor = None;
                self.word_anchor_span = None;
                self.clear_selection();
            }
        }
    }

    fn recompute_search_matches(&mut self, jump_to_match: bool) {
        let prev_active = self.search.active_match();
        self.search.matches = self
            .vt
            .search_matches(&self.search.query, MAX_SEARCH_MATCHES)
            .unwrap_or_default()
            .into_iter()
            .map(|(abs_row, start_col, end_col)| SearchMatch {
                abs_row,
                start_col,
                end_col,
            })
            .collect();
        if self.search.matches.is_empty() {
            self.search.active_match_idx = None;
            return;
        }
        if let Some(prev) = prev_active {
            if let Some(idx) = self.search.matches.iter().position(|&m| m == prev) {
                self.search.active_match_idx = Some(idx);
                return;
            }
        }
        // Default to the match nearest the bottom of the current viewport.
        let viewport_bottom_abs = self
            .vt
            .visible_row_to_abs(usize::from(self.vt.rows().saturating_sub(1)))
            .unwrap_or_else(|| self.vt.total_row_count().saturating_sub(1));
        let idx = self
            .search
            .matches
            .iter()
            .rposition(|m| m.abs_row <= viewport_bottom_abs)
            .unwrap_or(self.search.matches.len() - 1);
        self.search.active_match_idx = Some(idx);
        if jump_to_match {
            if let Some(m) = self.search.active_match() {
                self.scroll_abs_row_into_view(m.abs_row);
            }
        }
    }

    fn scroll_abs_row_into_view(&mut self, abs_row: usize) {
        if self.vt.modes().contains(TermModes::ALT_SCREEN) {
            return;
        }
        let total_sb = self.vt.scrollback_len();
        let rows = usize::from(self.vt.rows());
        if rows == 0 {
            return;
        }
        let cur_offset = self.vt.scroll_offset().min(total_sb);
        let vis_top = total_sb.saturating_sub(cur_offset);
        let vis_bottom = vis_top.saturating_add(rows.saturating_sub(1));
        if abs_row >= vis_top && abs_row <= vis_bottom {
            return;
        }
        let desired_top = abs_row.saturating_sub(rows / 2).min(total_sb);
        let desired_offset = total_sb.saturating_sub(desired_top);
        let delta = desired_offset as isize - cur_offset as isize;
        if delta != 0 {
            self.vt.scroll_lines(delta);
            self.hovered_link = None;
        }
    }

    fn step_search_match(&mut self, forward: bool) -> Option<SearchMatch> {
        if self.search.query.is_empty() {
            return None;
        }
        if !self.search.open || self.search.matches.is_empty() {
            self.search.open = true;
            self.recompute_search_matches(false);
        }
        let len = self.search.matches.len();
        if len == 0 {
            return None;
        }
        let next_idx = if forward {
            match self.search.active_match_idx {
                Some(i) => (i + 1) % len,
                None => 0,
            }
        } else {
            match self.search.active_match_idx {
                Some(0) | None => len - 1,
                Some(i) => i - 1,
            }
        };
        self.search.active_match_idx = Some(next_idx);
        let matched = self.search.matches[next_idx];
        self.scroll_abs_row_into_view(matched.abs_row);
        Some(matched)
    }
}

#[derive(Debug, Clone, Copy)]
struct SelectionEvictionProbe {
    start_row: usize,
    row0_hash: u64,
    start_hash: u64,
    next_hash: Option<u64>,
}

impl<E: TerminalVt> TerminalSurface for OwOMetalSurface<E> {
    fn grid_content_rect(&self) -> Rect {
        self.grid_content_rect
    }

    fn set_grid_content_rect(&mut self, rect: Rect) {
        self.grid_content_rect = rect;
    }

    fn vt(&self) -> &dyn TerminalVt {
        &self.vt
    }

    fn cursor_viewport_rect(&self) -> Option<Rect> {
        cursor_viewport_rect_for_metrics(&self.vt, self.grid_content_rect, self.metrics)
    }

    fn set_ime_preedit(&mut self, preedit: Option<String>) {
        self.ime_preedit = preedit.filter(|s| !s.is_empty());
    }

    fn ime_preedit(&self) -> Option<&str> {
        self.ime_preedit.as_deref()
    }

    fn is_selecting(&self) -> bool {
        self.select_anchor.is_some()
    }

    fn selection(&self) -> Option<TerminalSelection> {
        self.selection
    }

    fn selection_mode(&self) -> SelectionMode {
        self.selection_mode
    }

    fn clear_selection(&mut self) {
        self.selection = None;
        if self.select_anchor.is_none() {
            self.selection_mode = SelectionMode::Normal;
            self.word_anchor_span = None;
        }
    }

    fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        extract_selected_text(&self.vt, sel, self.selection_mode)
    }

    fn handle_click_count(&mut self, pt: (f64, f64), count: u32, mods: TerminalModifiers) -> bool {
        let Some((abs_row, col)) = self.point_to_abs_cell_in_rect(self.grid_content_rect, pt) else {
            return false;
        };
        if count >= 3 {
            let (start, end) = logical_line_span_at(&self.vt, abs_row);
            self.selection_mode = SelectionMode::Line;
            self.select_anchor = Some(start);
            self.word_anchor_span = Some((start, end));
            self.set_selection_with_mode(
                TerminalSelection {
                    anchor: start,
                    focus: end,
                },
                SelectionMode::Line,
            );
            return true;
        }
        if count == 2 {
            let (c0, c1) = word_span_at(&self.vt, abs_row, col);
            let start = (abs_row, c0);
            let end = (abs_row, c1);
            self.selection_mode = SelectionMode::Word;
            self.select_anchor = Some(start);
            self.word_anchor_span = Some((start, end));
            self.set_selection_with_mode(
                TerminalSelection {
                    anchor: start,
                    focus: end,
                },
                SelectionMode::Word,
            );
            return true;
        }

        if mods.shift {
            if let Some(existing) = self.selection {
                let (s, e) = existing.normalized();
                let clicked = (abs_row, col);
                let anchor = if clicked < s { e } else { s };
                let mode = if mods.alt {
                    SelectionMode::Block
                } else {
                    SelectionMode::Normal
                };
                self.select_anchor = Some(anchor);
                self.word_anchor_span = None;
                self.set_selection_with_mode(
                    TerminalSelection {
                        anchor,
                        focus: clicked,
                    },
                    mode,
                );
                return true;
            }
        }

        self.selection_mode = if mods.alt {
            SelectionMode::Block
        } else {
            SelectionMode::Normal
        };
        self.select_anchor = Some((abs_row, col));
        self.word_anchor_span = None;
        self.selection = None;
        true
    }

    fn handle_drag(&mut self, pt: (f64, f64), mods: TerminalModifiers) -> bool {
        let Some(anchor) = self.select_anchor else {
            return false;
        };
        if !self.vt.modes().contains(TermModes::ALT_SCREEN) {
            let overshoot =
                edge_overshoot_lines_with_metrics(self.grid_content_rect, pt.1, self.metrics);
            if overshoot != 0 {
                self.vt.scroll_lines(overshoot);
                self.hovered_link = None;
            }
        }
        let Some(focus) = self.point_to_abs_cell_in_rect(self.grid_content_rect, pt) else {
            return false;
        };

        match self.selection_mode {
            SelectionMode::Word => {
                let (fc0, fc1) = word_span_at(&self.vt, focus.0, focus.1);
                let (a_start, a_end) = self.word_anchor_span.unwrap_or((anchor, anchor));
                let (sel_anchor, sel_focus) = if focus < a_start {
                    (a_end, (focus.0, fc0))
                } else {
                    (a_start, (focus.0, fc1))
                };
                self.set_selection_with_mode(
                    TerminalSelection {
                        anchor: sel_anchor,
                        focus: sel_focus,
                    },
                    SelectionMode::Word,
                );
                true
            }
            SelectionMode::Line => {
                let (fl_start, fl_end) = logical_line_span_at(&self.vt, focus.0);
                let (a_start, a_end) = self.word_anchor_span.unwrap_or((anchor, anchor));
                let (sel_anchor, sel_focus) = if fl_start < a_start {
                    (a_end, fl_start)
                } else {
                    (a_start, fl_end)
                };
                self.set_selection_with_mode(
                    TerminalSelection {
                        anchor: sel_anchor,
                        focus: sel_focus,
                    },
                    SelectionMode::Line,
                );
                true
            }
            SelectionMode::Block => {
                if focus != anchor || self.selection.is_some() {
                    self.set_selection_with_mode(
                        TerminalSelection { anchor, focus },
                        SelectionMode::Block,
                    );
                }
                true
            }
            SelectionMode::Normal => {
                let mode = if mods.alt {
                    self.selection_mode = SelectionMode::Block;
                    SelectionMode::Block
                } else {
                    SelectionMode::Normal
                };
                if focus != anchor || self.selection.is_some() {
                    self.set_selection_with_mode(TerminalSelection { anchor, focus }, mode);
                }
                true
            }
        }
    }

    fn handle_pointer_up(&mut self) {
        self.select_anchor = None;
        self.word_anchor_span = None;
    }

    fn handle_hover(&mut self, pt: (f64, f64)) -> Option<&str> {
        let Some((vis_row, col)) = self.point_to_grid_cell_in_rect(self.grid_content_rect, pt)
        else {
            self.hovered_link = None;
            return None;
        };
        if !point_strictly_inside_grid(self.grid_content_rect, pt) {
            self.hovered_link = None;
            return None;
        }
        self.hovered_link = hovered_link_span_in_vt(&self.vt, vis_row, col);
        self.hovered_link.as_ref().map(|h| h.target.as_str())
    }

    fn hovered_link(&self) -> Option<&HoveredLinkSpan> {
        self.hovered_link.as_ref()
    }

    fn clear_hover(&mut self) {
        self.hovered_link = None;
    }

    fn handle_scroll_precise(
        &mut self,
        pt: (f64, f64),
        dx: f64,
        dy: f64,
        mods: TerminalModifiers,
        pty_attached: bool,
    ) -> SurfaceScrollAction {
        let dx = if dx.is_finite() { dx } else { 0.0 };
        let dy = if dy.is_finite() { dy } else { 0.0 };
        if dx == 0.0 && dy == 0.0 {
            return SurfaceScrollAction::None;
        }

        let whole_y = accumulate_scroll_axis(&mut self.scroll_accum_y, dy);
        let whole_x = accumulate_scroll_axis(&mut self.scroll_accum_x, dx);
        if whole_y == 0 && whole_x == 0 {
            return SurfaceScrollAction::Accumulated;
        }

        let modes = self.vt.modes();
        let cols = self.vt.cols();
        let rows = self.vt.rows();

        if pty_attached && !mods.shift && modes.intersects(TermModes::MOUSE_MODE) {
            let (vis_row, col) = self
                .point_to_grid_cell_in_rect(self.grid_content_rect, pt)
                .unwrap_or((0, 0));
            let mut bytes = Vec::new();
            if whole_y != 0 {
                let btn = if whole_y > 0 {
                    TerminalMouseButton::WheelUp
                } else {
                    TerminalMouseButton::WheelDown
                };
                if let Some(seq) = encode_mouse_event(
                    btn,
                    TerminalMouseAction::Press,
                    mods,
                    col,
                    vis_row,
                    cols,
                    rows,
                    modes,
                ) {
                    for _ in 0..whole_y.unsigned_abs() {
                        bytes.extend_from_slice(&seq);
                    }
                }
            }
            if whole_x != 0 {
                let btn = if whole_x > 0 {
                    TerminalMouseButton::WheelLeft
                } else {
                    TerminalMouseButton::WheelRight
                };
                if let Some(seq) = encode_mouse_event(
                    btn,
                    TerminalMouseAction::Press,
                    mods,
                    col,
                    vis_row,
                    cols,
                    rows,
                    modes,
                ) {
                    for _ in 0..whole_x.unsigned_abs() {
                        bytes.extend_from_slice(&seq);
                    }
                }
            }
            if !bytes.is_empty() {
                return SurfaceScrollAction::PtyBytes(bytes);
            }
        }

        if pty_attached
            && !mods.shift
            && modes.contains(TermModes::ALT_SCREEN | TermModes::ALTERNATE_SCROLL)
        {
            let mut bytes = Vec::new();
            if whole_y != 0 {
                let tkey = if whole_y > 0 {
                    TerminalKey::ArrowUp
                } else {
                    TerminalKey::ArrowDown
                };
                if let Some(seq) = encode_key_event(
                    tkey,
                    TerminalModifiers::default(),
                    TerminalKeyEventKind::Press,
                    modes,
                ) {
                    for _ in 0..whole_y.unsigned_abs() {
                        bytes.extend_from_slice(&seq);
                    }
                }
            }
            if whole_x != 0 {
                let tkey = if whole_x > 0 {
                    TerminalKey::ArrowLeft
                } else {
                    TerminalKey::ArrowRight
                };
                if let Some(seq) = encode_key_event(
                    tkey,
                    TerminalModifiers::default(),
                    TerminalKeyEventKind::Press,
                    modes,
                ) {
                    for _ in 0..whole_x.unsigned_abs() {
                        bytes.extend_from_slice(&seq);
                    }
                }
            }
            if !bytes.is_empty() {
                return SurfaceScrollAction::PtyBytes(bytes);
            }
        }

        if whole_y != 0 {
            self.vt.scroll_lines(whole_y);
            self.hovered_link = None;
            return SurfaceScrollAction::Scrollback {
                offset: self.vt.scroll_offset(),
            };
        }

        SurfaceScrollAction::Accumulated
    }

    fn open_search(&mut self) {
        self.search.open = true;
        if !self.search.query.is_empty() {
            self.recompute_search_matches(true);
        }
    }

    fn close_search(&mut self) {
        self.search.open = false;
        self.search.matches.clear();
        self.search.active_match_idx = None;
    }

    fn search_state(&self) -> &TerminalSurfaceSearch {
        &self.search
    }

    fn set_search_query(&mut self, query: String) {
        self.search.query = query;
        if self.search.query.is_empty() {
            self.search.matches.clear();
            self.search.active_match_idx = None;
        } else {
            self.recompute_search_matches(true);
        }
    }

    fn search_next(&mut self) -> Option<SearchMatch> {
        self.step_search_match(true)
    }

    fn search_prev(&mut self) -> Option<SearchMatch> {
        self.step_search_match(false)
    }

    fn select_all(&mut self) -> bool {
        let total_rows = self.vt.total_row_count();
        let cols = self.vt.cols();
        if total_rows == 0 || cols == 0 {
            return false;
        }
        self.set_selection_with_mode(
            TerminalSelection {
                anchor: (0, 0),
                focus: (total_rows - 1, cols - 1),
            },
            SelectionMode::Normal,
        );
        true
    }

    fn prompt_jump(&mut self, direction: PromptJumpDirection) -> PromptJumpResult {
        if self.vt.modes().contains(TermModes::ALT_SCREEN) {
            return PromptJumpResult {
                jumped: false,
                scroll_offset: self.vt.scroll_offset(),
                prompt_row: None,
            };
        }
        let prev_offset = self.vt.scroll_offset();
        let prev_top = self.vt.visible_row_to_abs(0);
        let delta = match direction {
            PromptJumpDirection::Prev => -1,
            PromptJumpDirection::Next => 1,
        };
        self.vt.scroll_prompts(delta);
        let new_offset = self.vt.scroll_offset();
        if new_offset == prev_offset {
            return PromptJumpResult {
                jumped: false,
                scroll_offset: new_offset,
                prompt_row: None,
            };
        }
        self.hovered_link = None;
        let top_abs = self.vt.visible_row_to_abs(0);
        let vis_rows = usize::from(self.vt.rows());
        let prompt_row = if top_abs
            .is_some_and(|r| self.vt.row_semantic_prompt_at_abs(r) == RowSemanticPrompt::Prompt)
        {
            top_abs
        } else {
            match direction {
                PromptJumpDirection::Next => {
                    let min_row = prev_top.map_or(0, |r| r.saturating_add(1));
                    (0..vis_rows)
                        .filter_map(|vr| self.vt.visible_row_to_abs(vr))
                        .find(|&r| {
                            r >= min_row
                                && self.vt.row_semantic_prompt_at_abs(r)
                                    == RowSemanticPrompt::Prompt
                        })
                        .or_else(|| {
                            (0..vis_rows)
                                .rev()
                                .filter_map(|vr| self.vt.visible_row_to_abs(vr))
                                .find(|&r| {
                                    self.vt.row_semantic_prompt_at_abs(r)
                                        == RowSemanticPrompt::Prompt
                                })
                        })
                }
                PromptJumpDirection::Prev => {
                    let max_row = prev_top.unwrap_or(usize::MAX);
                    (0..vis_rows)
                        .filter_map(|vr| self.vt.visible_row_to_abs(vr))
                        .find(|&r| {
                            r < max_row
                                && self.vt.row_semantic_prompt_at_abs(r)
                                    != RowSemanticPrompt::None
                        })
                }
            }
        };
        PromptJumpResult {
            jumped: true,
            scroll_offset: new_offset,
            prompt_row,
        }
    }

    fn select_command_output(&mut self, vis_row: Option<usize>) -> Option<String> {
        if self.vt.modes().contains(TermModes::ALT_SCREEN) {
            return None;
        }
        let span = if let Some(vrow) = vis_row {
            let abs_row = self.vt.visible_row_to_abs(vrow)?;
            self.vt.command_output_span_at(abs_row)?
        } else {
            let cursor_abs = self
                .vt
                .scrollback_len()
                .saturating_add(usize::from(self.vt.cursor().row));
            self.vt.latest_command_output_span(cursor_abs)?
        };
        self.select_anchor = None;
        self.word_anchor_span = None;
        self.set_selection_with_mode(
            TerminalSelection {
                anchor: span.start,
                focus: span.end,
            },
            SelectionMode::Normal,
        );
        Some(span.text)
    }

    fn clear_scrollback(&mut self) {
        if self.vt.modes().contains(TermModes::ALT_SCREEN) {
            return;
        }
        self.vt.clear_scrollback();
        self.select_anchor = None;
        self.word_anchor_span = None;
        self.clear_selection();
        self.hovered_link = None;
        self.search.matches.clear();
        self.search.active_match_idx = None;
    }

    fn append_surface_scene(
        &self,
        viewport_focused: bool,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        self.append_surface_scene_in_rect(
            self.grid_content_rect,
            viewport_focused,
            theme,
            scene,
            hit_rects,
        );
    }
}

/// Accumulates fractional trackpad deltas on one axis, resetting cleanly on direction reversal
/// so sub-line gestures never round up to full lines on every event tick.
fn accumulate_scroll_axis(accum: &mut f64, delta: f64) -> isize {
    if delta == 0.0 || !delta.is_finite() {
        return 0;
    }
    if *accum != 0.0 && accum.signum() != delta.signum() {
        *accum = 0.0;
    }
    *accum += delta;
    let nudged = *accum + accum.signum() * 1e-9;
    let whole = nudged
        .trunc()
        .clamp(-MAX_SCROLL_LINES_PER_EVENT, MAX_SCROLL_LINES_PER_EVENT) as isize;
    if whole != 0 {
        *accum = (*accum - whole as f64).clamp(-1.0 + f64::EPSILON, 1.0 - f64::EPSILON);
        if accum.abs() < 1e-9 {
            *accum = 0.0;
        }
    }
    whole
}

fn rect_is_finite(rect: Rect) -> bool {
    rect.x.is_finite() && rect.y.is_finite() && rect.width.is_finite() && rect.height.is_finite()
}

/// Computes drawable grid origin/bounds and visible `(cols, rows)` inside `grid_content_rect`.
fn grid_geometry(
    rect: Rect,
    cols: u16,
    rows: u16,
    metrics: TerminalCellMetrics,
) -> Option<(f64, f64, f64, f64, usize, usize)> {
    if !rect_is_finite(rect) || rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    let grid_x = rect.x + TERM_PAD_X;
    let grid_y = rect.y + TERM_PAD_Y;
    let grid_w = (rect.width - TERM_PAD_X * 2.0).max(0.0);
    let grid_bottom = rect.y + rect.height - TERM_PAD_Y;
    let grid_h = (grid_bottom - grid_y).max(0.0);
    if grid_w < metrics.cell_width || grid_h < metrics.line_height {
        return None;
    }
    let vis_cols = ((grid_w / metrics.cell_width).floor() as usize).min(usize::from(cols));
    let vis_rows = ((grid_h / metrics.line_height).floor() as usize).min(usize::from(rows));
    if vis_cols == 0 || vis_rows == 0 {
        return None;
    }
    Some((
        grid_x,
        grid_y,
        grid_x + grid_w,
        grid_bottom,
        vis_cols,
        vis_rows,
    ))
}

/// Maps a logical viewport point inside `grid_content_rect` to clamped 0-based visible `(row, col)`
/// using the active [`TerminalCellMetrics`].
#[must_use]
pub fn point_to_grid_cell_with_metrics(
    rect: Rect,
    cols: u16,
    rows: u16,
    pt: (f64, f64),
    metrics: TerminalCellMetrics,
) -> Option<(u16, u16)> {
    if !pt.0.is_finite() || !pt.1.is_finite() {
        return None;
    }
    let (grid_x, grid_y, _, _, vis_cols, vis_rows) = grid_geometry(rect, cols, rows, metrics)?;
    let vis_row = if pt.1 <= grid_y {
        0
    } else {
        (((pt.1 - grid_y) / metrics.line_height).floor() as usize).min(vis_rows - 1) as u16
    };
    let col = if pt.0 <= grid_x {
        0
    } else {
        (((pt.0 - grid_x) / metrics.cell_width).floor() as usize).min(vis_cols - 1) as u16
    };
    Some((vis_row, col))
}

/// Maps a logical viewport point inside `grid_content_rect` to clamped 0-based visible `(row, col)`
/// using default `13pt` `0xProto` metrics.
#[must_use]
pub fn point_to_grid_cell(rect: Rect, cols: u16, rows: u16, pt: (f64, f64)) -> Option<(u16, u16)> {
    point_to_grid_cell_with_metrics(rect, cols, rows, pt, TerminalCellMetrics::default())
}

fn point_strictly_inside_grid(rect: Rect, pt: (f64, f64)) -> bool {
    rect_is_finite(rect)
        && pt.0.is_finite()
        && pt.1.is_finite()
        && pt.0 >= rect.x
        && pt.0 <= rect.x + rect.width
        && pt.1 >= rect.y
        && pt.1 <= rect.y + rect.height
}

/// Returns positive lines to scroll UP into history when `pt_y` is dragged above `rect.y`,
/// negative lines to scroll DOWN toward bottom when `pt_y` is dragged below `rect.y + rect.height`,
/// or `0` while the pointer stays inside `grid_content_rect`.
#[must_use]
pub fn edge_overshoot_lines_with_metrics(
    rect: Rect,
    pt_y: f64,
    metrics: TerminalCellMetrics,
) -> isize {
    if !rect_is_finite(rect) || !pt_y.is_finite() || rect.height <= 0.0 {
        return 0;
    }
    let top = rect.y;
    let bottom = rect.y + rect.height;
    if pt_y < top {
        ((top - pt_y) / metrics.line_height)
            .ceil()
            .clamp(1.0, 4.0) as isize
    } else if pt_y > bottom {
        -(((pt_y - bottom) / metrics.line_height)
            .ceil()
            .clamp(1.0, 4.0) as isize)
    } else {
        0
    }
}

#[must_use]
pub fn edge_overshoot_lines(rect: Rect, pt_y: f64) -> isize {
    edge_overshoot_lines_with_metrics(rect, pt_y, TerminalCellMetrics::default())
}

/// Computes the exact logical rectangle of the live cursor inside `grid_content_rect`.
#[must_use]
pub fn cursor_viewport_rect_for_metrics(
    vt: &dyn TerminalVt,
    rect: Rect,
    metrics: TerminalCellMetrics,
) -> Option<Rect> {
    if vt.scroll_offset() > 0 {
        return None;
    }
    let (grid_x, grid_y, grid_right, grid_bottom, _, _) =
        grid_geometry(rect, vt.cols(), vt.rows(), metrics)?;
    let cur = vt.cursor();
    let cur_row = cur.row.min(vt.rows().saturating_sub(1));
    let cur_col = cur.col.min(vt.cols().saturating_sub(1));
    let x = grid_x + f64::from(cur_col) * metrics.cell_width;
    let y = grid_y + f64::from(cur_row) * metrics.line_height;
    let cols_w = if cur.wide { 2.0 } else { 1.0 };
    let w = (metrics.cell_width * cols_w).min((grid_right - x).max(0.0));
    if w <= 0.0 || y + metrics.line_height > grid_bottom {
        return None;
    }
    Some(Rect::new(x, y, w, metrics.line_height))
}

/// Computes the exact logical rectangle of the live cursor inside `grid_content_rect` using default metrics.
#[must_use]
pub fn cursor_viewport_rect_for(vt: &dyn TerminalVt, rect: Rect) -> Option<Rect> {
    cursor_viewport_rect_for_metrics(vt, rect, TerminalCellMetrics::default())
}

/// Delegates word selection to the VT engine (`libghostty-vt` `selection.h`), falling back to `(col, col)`.
fn word_span_at(vt: &dyn TerminalVt, abs_row: usize, col: u16) -> (u16, u16) {
    vt.word_span_at(abs_row, col).unwrap_or((col, col))
}

/// Delegates logical line selection across soft wraps to the VT engine (`libghostty-vt` `selection.h`).
fn logical_line_span_at(vt: &dyn TerminalVt, abs_row: usize) -> ((usize, u16), (usize, u16)) {
    let clamped = abs_row.min(vt.total_row_count().saturating_sub(1));
    let max_col = vt.cols().saturating_sub(1);
    vt.logical_line_span_at(clamped)
        .unwrap_or(((clamped, 0), (clamped, max_col)))
}

fn hash_abs_row(vt: &dyn TerminalVt, abs_row: usize) -> Option<u64> {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut saw_any = false;
    if !vt.visit_abs_row(abs_row, &mut |cell| {
        saw_any = true;
        h ^= u64::from(cell.ch as u32);
        h = h.wrapping_mul(0x0100_0000_01b3);
        for &z in cell.zerowidth {
            h ^= u64::from(z as u32);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= u64::from(cell.width);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }) {
        return None;
    }
    saw_any.then_some(h)
}

/// Extracts selected text for Normal/Word/Line (soft-wrap joining) or Block (rectangular columns)
/// via `libghostty-vt` `selection.h` + `formatter.h`.
#[must_use]
pub fn extract_selected_text(
    vt: &dyn TerminalVt,
    sel: TerminalSelection,
    mode: SelectionMode,
) -> Option<String> {
    let total_rows = vt.total_row_count();
    let cols = vt.cols();
    if total_rows == 0 || cols == 0 {
        return None;
    }
    let max_row = total_rows - 1;
    let max_col = cols - 1;
    if mode == SelectionMode::Block {
        let first_row = sel.anchor.0.min(sel.focus.0).min(max_row);
        let last_row = sel.anchor.0.max(sel.focus.0).min(max_row);
        let lo_col = sel.anchor.1.min(sel.focus.1).min(max_col);
        let hi_col = sel.anchor.1.max(sel.focus.1).min(max_col);
        vt.extract_selection_text((first_row, lo_col), (last_row, hi_col), true)
    } else {
        let ((r0, c0), (r1, c1)) = sel.normalized();
        if r0 > max_row {
            return None;
        }
        vt.extract_selection_text((r0, c0.min(max_col)), (r1.min(max_row), c1.min(max_col)), false)
    }
}

// ============================================================================
// VT-Authoritative RenderScene Emitter (CellGridSpan + Styled Underlines)
// ============================================================================

struct SurfaceRenderOverlay<'a> {
    selection: Option<TerminalSelection>,
    selection_mode: SelectionMode,
    hovered_link: Option<&'a HoveredLinkSpan>,
    search: &'a TerminalSurfaceSearch,
    ime_preedit: Option<&'a str>,
    metrics: TerminalCellMetrics,
    cursor_blink_visible: bool,
    empty_placeholder: Option<&'a str>,
}

const fn map_underline_style(style: VtUnderlineStyle) -> UnderlineStyle {
    match style {
        VtUnderlineStyle::None => UnderlineStyle::None,
        VtUnderlineStyle::Single => UnderlineStyle::Single,
        VtUnderlineStyle::Double => UnderlineStyle::Double,
        VtUnderlineStyle::Curly => UnderlineStyle::Curly,
        VtUnderlineStyle::Dotted => UnderlineStyle::Dotted,
        VtUnderlineStyle::Dashed => UnderlineStyle::Dashed,
    }
}

fn composite_over(fg: ColorRgba, bg: ColorRgba) -> ColorRgba {
    let sa = f64::from(fg.a) / 255.0;
    let inv = 1.0 - sa;
    ColorRgba::rgb(
        (f64::from(fg.r) * sa + f64::from(bg.r) * inv).round().clamp(0.0, 255.0) as u8,
        (f64::from(fg.g) * sa + f64::from(bg.g) * inv).round().clamp(0.0, 255.0) as u8,
        (f64::from(fg.b) * sa + f64::from(bg.b) * inv).round().clamp(0.0, 255.0) as u8,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ResolvedCellStyle {
    fg: ColorRgba,
    bg: Option<ColorRgba>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline_style: UnderlineStyle,
    underline_color: Option<ColorRgba>,
    strikethrough: bool,
    has_hyperlink: bool,
    disable_ligatures: bool,
}

fn effective_cell_style(
    view: &CellView<'_>,
    is_solid_block_cursor: bool,
    is_hovered_link: bool,
    is_selected: bool,
    sel_color: ColorRgba,
    disable_ligatures: bool,
    theme: &ResolvedTheme,
) -> ResolvedCellStyle {
    let t = &theme.tokens;
    let attrs = &view.attrs;
    let has_hyperlink = view.hyperlink_uri.is_some() || is_hovered_link;
    let mut underline_style = map_underline_style(attrs.underline);
    let underline_color = attrs
        .underline_color
        .map(|c| resolve_terminal_color(c, theme));
    // Explicit OSC-8 hyperlinks draw cell underline; hovered links draw a dedicated single `term_link_hover_*` underline quad.
    if view.hyperlink_uri.is_some() && matches!(underline_style, UnderlineStyle::None) {
        underline_style = UnderlineStyle::Single;
    }

    if is_solid_block_cursor {
        return ResolvedCellStyle {
            fg: contrast_on(t.accent),
            bg: None,
            bold: attrs.bold,
            dim: false,
            italic: attrs.italic,
            underline_style,
            underline_color,
            strikethrough: attrs.strikethrough,
            has_hyperlink,
            disable_ligatures: true,
        };
    }
    let default_fg = if has_hyperlink { t.accent } else { t.text };
    let base_fg = attrs
        .fg
        .map_or(default_fg, |c| resolve_terminal_color(c, theme));
    let base_bg = attrs.bg.map(|c| resolve_terminal_color(c, theme));
    let (mut fg, bg) = if attrs.inverse {
        (base_bg.unwrap_or(t.term_bg), Some(base_fg))
    } else {
        (base_fg, base_bg)
    };
    let mut dim = attrs.dim;
    // Enforce WCAG AA (>= 4.5) foreground contrast over selection highlight so colored/muted text stays readable.
    if is_selected {
        let sel_bg = composite_over(sel_color, bg.unwrap_or(t.term_bg));
        let cur_contrast = wcag_contrast_ratio(fg, sel_bg);
        if dim || cur_contrast < 4.5 {
            if cur_contrast < 4.5 {
                let ink_dark = ColorRgba::rgb(0x10, 0x14, 0x1c);
                let dark = if wcag_contrast_ratio(ink_dark, sel_bg) >= 4.5 {
                    ink_dark
                } else {
                    ColorRgba::rgb(0x00, 0x00, 0x00)
                };
                let light = ColorRgba::rgb(0xff, 0xff, 0xff);
                fg = if wcag_contrast_ratio(dark, sel_bg) >= wcag_contrast_ratio(light, sel_bg) {
                    dark
                } else {
                    light
                };
            }
            dim = false;
        }
    }
    ResolvedCellStyle {
        fg,
        bg,
        bold: attrs.bold,
        dim,
        italic: attrs.italic,
        underline_style,
        underline_color,
        strikethrough: attrs.strikethrough,
        has_hyperlink,
        disable_ligatures,
    }
}

struct CursorRenderParams {
    cursor_x: f64,
    cursor_y: f64,
    cursor_cols: f64,
    cell_width: f64,
    line_height: f64,
    grid_right: f64,
    grid_bottom: f64,
    accent: ColorRgba,
    viewport_focused: bool,
    shape: CursorShape,
}

fn push_cursor_quad(scene: &mut RenderScene, params: CursorRenderParams) {
    let CursorRenderParams {
        cursor_x,
        cursor_y,
        cursor_cols,
        cell_width,
        line_height,
        grid_right,
        grid_bottom,
        accent,
        viewport_focused,
        shape,
    } = params;
    if shape == CursorShape::Hidden {
        return;
    }
    let cursor_w = (cell_width * cursor_cols).min((grid_right - cursor_x).max(0.0));
    if cursor_x + cell_width <= grid_right
        && cursor_w > 0.0
        && cursor_y + line_height <= grid_bottom
    {
        let effective_shape = if !viewport_focused && shape == CursorShape::Block {
            CursorShape::HollowBlock
        } else {
            shape
        };
        let quad = match effective_shape {
            CursorShape::Block => SceneQuad::new(
                "terminal_cursor",
                "decoration",
                cursor_x,
                cursor_y,
                cursor_w,
                line_height,
                accent,
            )
            .with_z_layer(Z_TERM_CELLS),
            CursorShape::HollowBlock => SceneQuad::new(
                "terminal_cursor",
                "decoration",
                cursor_x,
                cursor_y,
                cursor_w,
                line_height,
                ColorRgba::rgba(0, 0, 0, 0),
            )
            .with_border(accent, 1.5)
            .with_z_layer(Z_TERM_CELLS),
            CursorShape::Beam => {
                let color = if viewport_focused {
                    accent
                } else {
                    ColorRgba::rgba(accent.r, accent.g, accent.b, 140)
                };
                SceneQuad::new(
                    "terminal_cursor",
                    "decoration",
                    cursor_x,
                    cursor_y,
                    2.0,
                    line_height,
                    color,
                )
                .with_z_layer(Z_TERM_CELLS)
            }
            CursorShape::Underline => {
                let color = if viewport_focused {
                    accent
                } else {
                    ColorRgba::rgba(accent.r, accent.g, accent.b, 140)
                };
                SceneQuad::new(
                    "terminal_cursor",
                    "decoration",
                    cursor_x,
                    cursor_y + line_height - 2.0,
                    cursor_w,
                    2.0,
                    color,
                )
                .with_z_layer(Z_TERM_CELLS)
            }
            CursorShape::Hidden => return,
        };
        scene.push_quad(quad);
    }
}

struct ActiveRun {
    start_col: usize,
    end_col: usize,
    style: ResolvedCellStyle,
    hyperlink_uri: Option<String>,
    text: String,
    spans: Vec<CellGridSpan>,
    trimmed_text_len: usize,
    trimmed_spans_len: usize,
    trimmed_end_col: usize,
}

#[derive(Clone, Copy)]
struct RowFlushCtx {
    row_idx: usize,
    row_y: f64,
    grid_x: f64,
    grid_right: f64,
    metrics: TerminalCellMetrics,
}

impl ActiveRun {
    fn flush(
        self,
        ctx: RowFlushCtx,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        self.flush_into(ctx, &mut scene.quads, &mut scene.texts, hit_rects);
    }

    fn flush_into(
        self,
        ctx: RowFlushCtx,
        quads: &mut Vec<SceneQuad>,
        texts: &mut Vec<SceneText>,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let RowFlushCtx {
            row_idx,
            row_y,
            grid_x,
            grid_right,
            metrics,
        } = ctx;
        let cell_width = metrics.cell_width;
        let line_height = metrics.line_height;
        let has_underline = !matches!(self.style.underline_style, UnderlineStyle::None);
        let effective_underline = self.style.underline_style;
        let preserve_trailing_spaces = self.style.bg.is_some()
            || has_underline
            || self.style.strikethrough
            || self.hyperlink_uri.is_some();
        let effective_end_col = if preserve_trailing_spaces {
            self.end_col
        } else {
            self.trimmed_end_col
        };
        if effective_end_col <= self.start_col {
            return;
        }
        let run_x = grid_x + (self.start_col as f64) * cell_width;
        let raw_w = ((effective_end_col - self.start_col) as f64) * cell_width;
        let clipped_w = raw_w.min((grid_right - run_x).max(0.0));

        if let Some(bg_color) = self.style.bg {
            if clipped_w > 0.0 {
                quads.push(
                    SceneQuad::new(
                        format!("term_bg_{row_idx}_{}", self.start_col),
                        "decoration",
                        run_x,
                        row_y,
                        clipped_w,
                        line_height,
                        bg_color,
                    )
                    .with_z_layer(Z_TERM_CELL_BG),
                );
            }
        }

        let mut text = self.text;
        let mut spans = self.spans;
        if !preserve_trailing_spaces {
            if self.trimmed_text_len < text.len() {
                text.truncate(self.trimmed_text_len);
            }
            if self.trimmed_spans_len < spans.len() {
                spans.truncate(self.trimmed_spans_len);
            }
        }
        if text.chars().any(|c| c != ' ') || has_underline || self.style.strikethrough {
            let grid_style = CellGridStyle::new(cell_width as f32)
                .with_italic(self.style.italic)
                .with_dim(self.style.dim)
                .with_underline_style(effective_underline)
                .with_underline_color(self.style.underline_color)
                .with_strikethrough(self.style.strikethrough)
                .with_disable_ligatures(self.style.disable_ligatures);
            let needs_authoritative_spans = !text.is_ascii()
                || spans
                    .iter()
                    .enumerate()
                    .any(|(idx, s)| usize::from(s.col) != idx || s.width != 1);
            let mut run = SceneText::cell_grid(
                format!("term_run_{row_idx}_{}", self.start_col),
                Rect::new(run_x, row_y, clipped_w.max(1.0), line_height),
                text,
                metrics.font_size,
                self.style.bold,
                self.style.fg,
                grid_style,
            )
            .with_z_layer(Z_TERM_CELLS);
            if needs_authoritative_spans {
                run = run.with_cell_spans(spans);
            }
            texts.push(run);
        }

        if let Some(uri) = self.hyperlink_uri {
            if clipped_w > 0.0 {
                let mut extra = serde_json::Map::new();
                extra.insert("uri".into(), serde_json::Value::String(uri));
                hit_rects.push(LayoutRect {
                    id: format!("term_link_{row_idx}_{}", self.start_col),
                    x: run_x,
                    y: row_y,
                    width: clipped_w,
                    height: line_height,
                    kind: Some("hyperlink".into()),
                    extra,
                });
            }
        }
    }
}

fn cell_has_visible_content(cell: &CellView<'_>) -> bool {
    cell.ch != ' '
        || !cell.zerowidth.is_empty()
        || cell.attrs.fg.is_some()
        || cell.attrs.bg.is_some()
        || cell.attrs.bold
        || cell.attrs.dim
        || cell.attrs.italic
        || cell.attrs.underline.is_underlined()
        || cell.attrs.strikethrough
        || cell.attrs.inverse
        || cell.hyperlink_uri.is_some()
}

struct RowBuildParams<'a> {
    flush_ctx: RowFlushCtx,
    vis_row_u16: u16,
    is_cursor_row: bool,
    solid_block_cursor: bool,
    cursor_col_idx: usize,
    cursor_is_wide: bool,
    sel_bounds: Option<(usize, usize)>,
    cursor_split: Option<(usize, usize)>,
    hovered_link: Option<&'a HoveredLinkSpan>,
    sel_color: ColorRgba,
    theme: &'a ResolvedTheme,
}

fn step_row_cell(
    cell: &CellView<'_>,
    params: &RowBuildParams<'_>,
    active_run: &mut Option<ActiveRun>,
    quads: &mut Vec<SceneQuad>,
    texts: &mut Vec<SceneText>,
    hit_rects: &mut Vec<LayoutRect>,
) {
    let col = usize::from(cell.col);
    let cell_x = params.flush_ctx.grid_x + (col as f64) * params.flush_ctx.metrics.cell_width;
    if cell_x >= params.flush_ctx.grid_right {
        return;
    }
    let is_cur = params.solid_block_cursor
        && params.is_cursor_row
        && (col == params.cursor_col_idx
            || (params.cursor_is_wide && col == params.cursor_col_idx + 1));
    let is_hov = params
        .hovered_link
        .is_some_and(|h| h.contains_cell(params.vis_row_u16, cell.col));
    let is_sel = params.sel_bounds.is_some_and(|(c0, c1)| col >= c0 && col <= c1);
    let disable_lig = params
        .cursor_split
        .is_some_and(|(s0, s1)| col >= s0 && col <= s1);
    let style = effective_cell_style(
        cell,
        is_cur,
        is_hov,
        is_sel,
        params.sel_color,
        disable_lig,
        params.theme,
    );

    let style_matches = active_run.as_ref().is_some_and(|run| {
        run.style == style && run.hyperlink_uri.as_deref() == cell.hyperlink_uri
    });
    if !style_matches {
        if let Some(prev) = active_run.take() {
            prev.flush_into(params.flush_ctx, quads, texts, hit_rects);
        }
        if cell.width == 0 {
            return;
        }
        let is_plain_blank = cell.ch == ' '
            && cell.zerowidth.is_empty()
            && !cell.attrs.hidden
            && style.bg.is_none()
            && matches!(style.underline_style, UnderlineStyle::None)
            && !style.strikethrough
            && cell.hyperlink_uri.is_none()
            && !is_cur;
        if is_plain_blank {
            return;
        }
        *active_run = Some(ActiveRun {
            start_col: col,
            end_col: col,
            style,
            hyperlink_uri: cell.hyperlink_uri.map(str::to_owned),
            text: String::new(),
            spans: Vec::new(),
            trimmed_text_len: 0,
            trimmed_spans_len: 0,
            trimmed_end_col: col,
        });
    }

    if let Some(run) = active_run.as_mut() {
        run.end_col = run.end_col.max(col + usize::from(cell.width.max(1)));
        if cell.width == 0 {
            return;
        }
        let rel_col = (col - run.start_col) as u16;
        let cell_w = cell.width.max(1);
        let byte_start = run.text.len();

        if cell.attrs.hidden || cell.ch == KITTY_UNICODE_PLACEHOLDER {
            run.text.push(' ');
            let byte_end = run.text.len();
            run.spans.push(CellGridSpan::new(
                rel_col,
                u16::from(cell_w),
                byte_start as u32,
                byte_end as u32,
            ));
            return;
        }
        run.text.push(cell.ch);
        for &zch in cell.zerowidth {
            run.text.push(zch);
        }
        let byte_end = run.text.len();
        run.spans.push(CellGridSpan::new(
            rel_col,
            u16::from(cell_w),
            byte_start as u32,
            byte_end as u32,
        ));
        if cell.ch != ' ' || !cell.zerowidth.is_empty() {
            run.trimmed_text_len = run.text.len();
            run.trimmed_spans_len = run.spans.len();
            run.trimmed_end_col = col + usize::from(cell_w);
        }
    }
}

/// Computes the inclusive column span `(start, end)` around the live cursor on `row_idx`
/// where OpenType programming ligatures must be split so editing remains unambiguous.
fn cursor_ligature_split_span(
    vt: &dyn TerminalVt,
    row_idx: usize,
    cursor_col: usize,
    cursor_is_wide: bool,
) -> (usize, usize) {
    let mut split_start = cursor_col;
    let mut split_end = if cursor_is_wide {
        cursor_col + 1
    } else {
        cursor_col
    };
    let mut row_chars: Vec<(usize, char)> = Vec::new();
    vt.visit_visible_row(row_idx, &mut |cell| {
        if cell.width > 0 {
            row_chars.push((usize::from(cell.col), cell.ch));
        }
    });
    let Ok(cur_idx) = row_chars.binary_search_by_key(&cursor_col, |&(c, _)| c) else {
        return (split_start, split_end);
    };
    if !row_chars[cur_idx].1.is_ascii_punctuation() {
        return (split_start, split_end);
    }
    // Expand left through contiguous ASCII punctuation/operator symbols (e.g. `->`, `!==`, `===`).
    let mut i = cur_idx;
    while i > 0 {
        let (prev_col, prev_ch) = row_chars[i - 1];
        if prev_col + 1 == row_chars[i].0 && prev_ch.is_ascii_punctuation() {
            split_start = prev_col;
            i -= 1;
        } else {
            break;
        }
    }
    // Expand right through contiguous ASCII punctuation/operator symbols.
    let mut j = cur_idx;
    while j + 1 < row_chars.len() {
        let (next_col, next_ch) = row_chars[j + 1];
        if row_chars[j].0 + 1 == next_col && next_ch.is_ascii_punctuation() {
            split_end = split_end.max(next_col);
            j += 1;
        } else {
            break;
        }
    }
    (split_start, split_end)
}

fn selection_bounds_for_abs_row(
    selection: Option<TerminalSelection>,
    selection_mode: SelectionMode,
    abs_row: usize,
    total_cols: u16,
) -> Option<(usize, usize)> {
    let sel = selection?;
    if selection_mode == SelectionMode::Block {
        let r0 = sel.anchor.0.min(sel.focus.0);
        let r1 = sel.anchor.0.max(sel.focus.0);
        if abs_row >= r0 && abs_row <= r1 {
            let c0 = usize::from(sel.anchor.1.min(sel.focus.1));
            let c1 = usize::from(sel.anchor.1.max(sel.focus.1));
            Some((c0, c1))
        } else {
            None
        }
    } else {
        let ((s_row, s_col), (e_row, e_col)) = sel.normalized();
        if abs_row >= s_row && abs_row <= e_row {
            let c0 = if abs_row == s_row {
                usize::from(s_col)
            } else {
                0
            };
            let c1 = if abs_row == e_row {
                usize::from(e_col)
            } else {
                usize::from(total_cols).saturating_sub(1)
            };
            Some((c0, c1))
        } else {
            None
        }
    }
}

fn append_kitty_image_placements(
    placements: &[TerminalImagePlacement],
    grid: Rect,
    metrics: TerminalCellMetrics,
    scene: &mut RenderScene,
) {
    let grid_x = grid.x;
    let grid_y = grid.y;
    let grid_right = grid.x + grid.width;
    let grid_bottom = grid.y + grid.height;
    let cell_width = metrics.cell_width;
    let line_height = metrics.line_height;
    for (idx, p) in placements.iter().enumerate() {
        if p.image_width == 0 || p.image_height == 0 || p.pixel_width == 0 || p.pixel_height == 0 {
            continue;
        }
        let scale_x = cell_width / f64::from(p.cell_width_px.max(1));
        let scale_y = line_height / f64::from(p.cell_height_px.max(1));
        let dst_x = grid_x
            + f64::from(p.viewport_col) * cell_width
            + f64::from(p.cell_offset_x) * scale_x;
        let dst_y = grid_y
            + f64::from(p.viewport_row) * line_height
            + f64::from(p.cell_offset_y) * scale_y;
        let dst_w = f64::from(p.pixel_width) * scale_x;
        let dst_h = f64::from(p.pixel_height) * scale_y;
        if dst_w <= 0.0 || dst_h <= 0.0 {
            continue;
        }

        let img_wf = f64::from(p.image_width);
        let img_hf = f64::from(p.image_height);
        let sx = f64::from(p.source_x).min(img_wf);
        let sy = f64::from(p.source_y).min(img_hf);
        let raw_sw = if p.source_width == 0 {
            (img_wf - sx).max(0.0)
        } else {
            f64::from(p.source_width)
        };
        let raw_sh = if p.source_height == 0 {
            (img_hf - sy).max(0.0)
        } else {
            f64::from(p.source_height)
        };
        let sw = raw_sw.min((img_wf - sx).max(0.0));
        let sh = raw_sh.min((img_hf - sy).max(0.0));
        if sw <= 0.0 || sh <= 0.0 {
            continue;
        }

        let clip_x0 = dst_x.max(grid_x);
        let clip_y0 = dst_y.max(grid_y);
        let clip_x1 = (dst_x + dst_w).min(grid_right);
        let clip_y1 = (dst_y + dst_h).min(grid_bottom);
        if clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
            continue;
        }

        let u0 = ((clip_x0 - dst_x) / dst_w).clamp(0.0, 1.0);
        let u1 = ((clip_x1 - dst_x) / dst_w).clamp(0.0, 1.0);
        let v0 = ((clip_y0 - dst_y) / dst_h).clamp(0.0, 1.0);
        let v1 = ((clip_y1 - dst_y) / dst_h).clamp(0.0, 1.0);
        let crop_x = (sx + u0 * sw) as f32;
        let crop_y = (sy + v0 * sh) as f32;
        let crop_w = ((u1 - u0) * sw) as f32;
        let crop_h = ((v1 - v0) * sh) as f32;
        if crop_w <= 0.0 || crop_h <= 0.0 {
            continue;
        }

        let z_layer = match p.layer {
            TerminalImageLayer::BelowBackground => Z_TERM_IMAGE_BELOW_BG,
            TerminalImageLayer::BelowText => Z_TERM_CELL_BG,
            TerminalImageLayer::AboveText => Z_TERM_IMAGE_ABOVE_TEXT,
        };
        scene.push_sprite(
            SceneSprite::new(
                format!("kitty_img_{}_{}_{}", p.image_id, p.placement_id, idx),
                Rect::new(clip_x0, clip_y0, clip_x1 - clip_x0, clip_y1 - clip_y0),
                p.image_width,
                p.image_height,
                Arc::clone(&p.rgba_pixels),
            )
            .with_src_rect([crop_x, crop_y, crop_w, crop_h])
            .with_z_layer(z_layer),
        );
    }
}

fn append_vt_surface_grid(
    vt: &dyn TerminalVt,
    overlay: SurfaceRenderOverlay<'_>,
    rect: Rect,
    viewport_focused: bool,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    if !rect_is_finite(rect) || rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    let metrics = overlay.metrics;
    let cell_width = metrics.cell_width;
    let line_height = metrics.line_height;
    let t = &theme.tokens;
    let grid_x = rect.x + TERM_PAD_X;
    let grid_y = rect.y + TERM_PAD_Y;
    let grid_w = rect.width - TERM_PAD_X * 2.0;
    let grid_right = grid_x + grid_w;
    let grid_bottom = rect.y + rect.height - TERM_PAD_Y;
    if grid_w < cell_width || grid_y + line_height > grid_bottom {
        return;
    }

    let row_count = usize::from(vt.rows());
    let total_cols = vt.cols();
    let cur_state = vt.cursor();
    let cur_row = cur_state.row.min(vt.rows().saturating_sub(1));
    let cur_col = cur_state.col.min(total_cols.saturating_sub(1));
    let cur_row_idx = usize::from(cur_row);
    let cursor_col_idx = usize::from(cur_col);
    let live_cursor = vt.scroll_offset() == 0;
    let cursor_shape = cur_state.shape;
    let cursor_active = live_cursor && cur_state.visible && cursor_shape != CursorShape::Hidden;
    let show_cursor = cursor_active && overlay.cursor_blink_visible;
    let solid_block_cursor = show_cursor && viewport_focused && cursor_shape == CursorShape::Block;
    let cursor_is_wide = cursor_active && cur_state.wide;

    let kitty_placements = vt.image_placements();
    let can_be_empty = live_cursor
        && kitty_placements.is_empty()
        && !vt.modes().contains(TermModes::ALT_SCREEN)
        && vt.scrollback_len() == 0;

    if !kitty_placements.is_empty() {
        append_kitty_image_placements(
            kitty_placements,
            Rect::new(grid_x, grid_y, grid_w, grid_bottom - grid_y),
            metrics,
            scene,
        );
    }

    let sel_color = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 96);
    let match_color = ColorRgba::rgba(t.warn.r, t.warn.g, t.warn.b, 84);
    let active_match_color = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 144);
    let active_match = overlay.search.active_match();
    let base_abs_row = vt.visible_row_to_abs(0);
    let cursor_row_visible = cur_row_idx < row_count
        && grid_y + (cur_row_idx as f64) * line_height + line_height <= grid_bottom;
    let cursor_split = (cursor_active && cursor_row_visible)
        .then(|| cursor_ligature_split_span(vt, cur_row_idx, cursor_col_idx, cursor_is_wide));

    let mut any_non_empty = !can_be_empty;
    let mut current_row: Option<usize> = None;
    let mut current_row_clipped = true;
    let mut current_is_cursor_row = false;
    let mut current_vis_row_u16 = 0u16;
    let mut current_sel_bounds: Option<(usize, usize)> = None;
    let mut current_cursor_split: Option<(usize, usize)> = None;
    let mut current_flush_ctx = RowFlushCtx {
        row_idx: 0,
        row_y: grid_y,
        grid_x,
        grid_right,
        metrics,
    };
    let mut active_run: Option<ActiveRun> = None;

    vt.visit_visible_rows(&mut |row_idx, cell| {
        if !any_non_empty {
            if cell.ch != ' '
                || !cell.zerowidth.is_empty()
                || cell.attrs.fg.is_some()
                || cell.attrs.bg.is_some()
                || cell.attrs.bold
                || cell.attrs.dim
                || cell.attrs.italic
                || cell.attrs.underline.is_underlined()
                || cell.attrs.strikethrough
                || cell.attrs.inverse
                || cell.hyperlink_uri.is_some()
            {
                any_non_empty = true;
            } else {
                // Plain empty cells cannot emit runs or quads, keeping empty buffers side-effect-free.
                return;
            }
        }

        if current_row != Some(row_idx) {
            if let Some(prev) = active_run.take() {
                prev.flush(current_flush_ctx, scene, hit_rects);
            }
            current_row = Some(row_idx);
            let row_y = grid_y + (row_idx as f64) * line_height;
            current_row_clipped = row_idx >= row_count || row_y + line_height > grid_bottom;
            current_is_cursor_row = show_cursor && row_idx == cur_row_idx;
            current_vis_row_u16 = row_idx as u16;
            if current_row_clipped {
                current_sel_bounds = None;
                current_cursor_split = None;
            } else {
                current_sel_bounds = base_abs_row.and_then(|base| {
                    selection_bounds_for_abs_row(
                        overlay.selection,
                        overlay.selection_mode,
                        base.saturating_add(row_idx),
                        total_cols,
                    )
                });
                current_cursor_split = if row_idx == cur_row_idx {
                    cursor_split
                } else {
                    None
                };
            }
            current_flush_ctx = RowFlushCtx {
                row_idx,
                row_y,
                grid_x,
                grid_right,
                metrics,
            };
        }

        if current_row_clipped {
            return;
        }

        let col = usize::from(cell.col);
        let cell_x = grid_x + (col as f64) * cell_width;
        if cell_x >= grid_right {
            return;
        }
        let is_cur = solid_block_cursor
            && current_is_cursor_row
            && (col == cursor_col_idx || (cursor_is_wide && col == cursor_col_idx + 1));
        let is_hov = overlay
            .hovered_link
            .is_some_and(|h| h.contains_cell(current_vis_row_u16, cell.col));
        let is_sel = current_sel_bounds.is_some_and(|(c0, c1)| col >= c0 && col <= c1);
        let disable_lig = current_cursor_split.is_some_and(|(s0, s1)| col >= s0 && col <= s1);
        let style = effective_cell_style(
            &cell,
            is_cur,
            is_hov,
            is_sel,
            sel_color,
            disable_lig,
            theme,
        );

        let style_matches = active_run.as_ref().is_some_and(|run| {
            run.style == style && run.hyperlink_uri.as_deref() == cell.hyperlink_uri
        });
        if !style_matches {
            if let Some(prev) = active_run.take() {
                prev.flush(current_flush_ctx, scene, hit_rects);
            }
            if cell.width == 0 {
                return;
            }
            let is_plain_blank = cell.ch == ' '
                && cell.zerowidth.is_empty()
                && !cell.attrs.hidden
                && style.bg.is_none()
                && matches!(style.underline_style, UnderlineStyle::None)
                && !style.strikethrough
                && cell.hyperlink_uri.is_none()
                && !is_cur;
            if is_plain_blank {
                return;
            }
            active_run = Some(ActiveRun {
                start_col: col,
                end_col: col,
                style,
                hyperlink_uri: cell.hyperlink_uri.map(str::to_owned),
                text: String::new(),
                spans: Vec::new(),
                trimmed_text_len: 0,
                trimmed_spans_len: 0,
                trimmed_end_col: col,
            });
        }

        if let Some(run) = active_run.as_mut() {
            run.end_col = run.end_col.max(col + usize::from(cell.width.max(1)));
            if cell.width == 0 {
                return;
            }
            let rel_col = (col - run.start_col) as u16;
            let cell_w = cell.width.max(1);
            let byte_start = run.text.len();

            if cell.attrs.hidden || cell.ch == KITTY_UNICODE_PLACEHOLDER {
                run.text.push(' ');
                let byte_end = run.text.len();
                run.spans.push(CellGridSpan::new(
                    rel_col,
                    u16::from(cell_w),
                    byte_start as u32,
                    byte_end as u32,
                ));
                return;
            }
            run.text.push(cell.ch);
            for &zch in cell.zerowidth {
                run.text.push(zch);
            }
            let byte_end = run.text.len();
            run.spans.push(CellGridSpan::new(
                rel_col,
                u16::from(cell_w),
                byte_start as u32,
                byte_end as u32,
            ));
            if cell.ch != ' ' || !cell.zerowidth.is_empty() {
                run.trimmed_text_len = run.text.len();
                run.trimmed_spans_len = run.spans.len();
                run.trimmed_end_col = col + usize::from(cell_w);
            }
        }
    });
    if let Some(prev) = active_run.take() {
        prev.flush(current_flush_ctx, scene, hit_rects);
    }

    if !any_non_empty {
        scene.push_text(SceneText {
            id: "term_welcome_line".into(),
            x: grid_x,
            y: grid_y,
            width: grid_w,
            height: line_height,
            text: overlay
                .empty_placeholder
                .unwrap_or("$ waiting for owo-ptyd shell...")
                .into(),
            font_size: metrics.font_size,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_TERM_CELLS,
        });
        if show_cursor {
            push_cursor_quad(
                scene,
                CursorRenderParams {
                    cursor_x: grid_x,
                    cursor_y: grid_y + line_height,
                    cursor_cols: 1.0,
                    cell_width,
                    line_height,
                    grid_right,
                    grid_bottom,
                    accent: t.accent,
                    viewport_focused,
                    shape: cursor_shape,
                },
            );
        }
        if let Some(preedit) = overlay.ime_preedit {
            append_ime_preedit(
                scene,
                preedit,
                grid_x,
                grid_y + line_height,
                grid_right,
                metrics,
                theme,
            );
        }
        if overlay.search.open {
            append_search_bar(scene, hit_rects, rect, overlay.search, theme);
        }
        return;
    }

    for row_idx in 0..row_count {
        let row_y = grid_y + (row_idx as f64) * line_height;
        if row_y + line_height > grid_bottom {
            break;
        }
        let vis_row_u16 = row_idx as u16;
        let is_cursor_row = show_cursor && row_idx == cur_row_idx;
        let abs_row_opt = base_abs_row.map(|base| base.saturating_add(row_idx));
        let sel_col_bounds = abs_row_opt.and_then(|abs_row| {
            selection_bounds_for_abs_row(
                overlay.selection,
                overlay.selection_mode,
                abs_row,
                total_cols,
            )
        });

        if let Some(hov) = overlay.hovered_link {
            for &(seg_row, c0, c1) in &hov.segments {
                if seg_row == vis_row_u16 && c0 <= c1 {
                    let hx = grid_x + f64::from(c0) * cell_width;
                    let hw = (f64::from(u32::from(c1 - c0) + 1) * cell_width)
                        .min((grid_right - hx).max(0.0));
                    if hx < grid_right && hw > 0.0 {
                        scene.push_quad(
                            SceneQuad::new(
                                format!("term_link_hover_{row_idx}_{c0}"),
                                "decoration",
                                hx,
                                row_y + line_height - 2.0,
                                hw,
                                1.5,
                                t.accent,
                            )
                            .with_z_layer(Z_TERM_CELLS),
                        );
                    }
                }
            }
        }

        if let Some(abs_row) = abs_row_opt {
            if overlay.search.open && !overlay.search.matches.is_empty() {
                let start_idx = overlay
                    .search
                    .matches
                    .partition_point(|m| m.abs_row < abs_row);
                for m in &overlay.search.matches[start_idx..] {
                    if m.abs_row != abs_row {
                        break;
                    }
                    let mx = grid_x + f64::from(m.start_col) * cell_width;
                    let mw = (f64::from(u32::from(m.end_col.saturating_sub(m.start_col)) + 1)
                        * cell_width)
                        .min((grid_right - mx).max(0.0));
                    if mx < grid_right && mw > 0.0 {
                        let is_active = active_match == Some(*m);
                        let mut quad = SceneQuad::new(
                            if is_active {
                                format!("term_search_active_{row_idx}_{}", m.start_col)
                            } else {
                                format!("term_search_match_{row_idx}_{}", m.start_col)
                            },
                            "decoration",
                            mx,
                            row_y,
                            mw,
                            line_height,
                            if is_active {
                                active_match_color
                            } else {
                                match_color
                            },
                        )
                        .with_z_layer(Z_TERM_CELLS);
                        if is_active {
                            quad = quad.with_border(t.accent, 1.0);
                        }
                        scene.push_quad(quad);
                    }
                }
            }

            if let Some((c0, c1)) = sel_col_bounds {
                if c0 <= c1 {
                    let sel_x = grid_x + (c0 as f64) * cell_width;
                    let sel_w = (((c1 - c0 + 1) as f64) * cell_width)
                        .min((grid_right - sel_x).max(0.0));
                    if sel_x < grid_right && sel_w > 0.0 {
                        scene.push_quad(
                            SceneQuad::new(
                                format!("terminal_sel_{row_idx}"),
                                "decoration",
                                sel_x,
                                row_y,
                                sel_w,
                                line_height,
                                sel_color,
                            )
                            .with_z_layer(Z_TERM_CELLS),
                        );
                    }
                }
            }
        }

        if is_cursor_row {
            let cx = grid_x + (cursor_col_idx as f64) * cell_width;
            push_cursor_quad(
                scene,
                CursorRenderParams {
                    cursor_x: cx,
                    cursor_y: row_y,
                    cursor_cols: if cursor_is_wide { 2.0 } else { 1.0 },
                    cell_width,
                    line_height,
                    grid_right,
                    grid_bottom,
                    accent: t.accent,
                    viewport_focused,
                    shape: cursor_shape,
                },
            );
        }
        // Render inline IME preedit even when a TUI hides the hardware cursor (`?25l`).
        if live_cursor && row_idx == cur_row_idx {
            if let Some(preedit) = overlay.ime_preedit {
                let cx = grid_x + (cursor_col_idx as f64) * cell_width;
                append_ime_preedit(scene, preedit, cx, row_y, grid_right, metrics, theme);
            }
        }
    }

    if overlay.search.open {
        append_search_bar(scene, hit_rects, rect, overlay.search, theme);
    }
}

#[allow(clippy::too_many_arguments)]
fn append_vt_surface_grid_cached(
    vt: &mut dyn TerminalVt,
    cache: &mut RowDrawCache,
    overlay: SurfaceRenderOverlay<'_>,
    rect: Rect,
    viewport_focused: bool,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    if !rect_is_finite(rect) || rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    let metrics = overlay.metrics;
    let cell_width = metrics.cell_width;
    let line_height = metrics.line_height;
    let t = &theme.tokens;
    let grid_x = rect.x + TERM_PAD_X;
    let grid_y = rect.y + TERM_PAD_Y;
    let grid_w = rect.width - TERM_PAD_X * 2.0;
    let grid_right = grid_x + grid_w;
    let grid_bottom = rect.y + rect.height - TERM_PAD_Y;
    if grid_w < cell_width || grid_y + line_height > grid_bottom {
        return;
    }

    let row_count = usize::from(vt.rows());
    let total_cols = vt.cols();
    let cur_state = vt.cursor();
    let cur_row = cur_state.row.min(vt.rows().saturating_sub(1));
    let cur_col = cur_state.col.min(total_cols.saturating_sub(1));
    let cur_row_idx = usize::from(cur_row);
    let cursor_col_idx = usize::from(cur_col);
    let scroll_offset = vt.scroll_offset();
    let live_cursor = scroll_offset == 0;
    let cursor_shape = cur_state.shape;
    let cursor_active = live_cursor && cur_state.visible && cursor_shape != CursorShape::Hidden;
    let show_cursor = cursor_active && overlay.cursor_blink_visible;
    let solid_block_cursor = show_cursor && viewport_focused && cursor_shape == CursorShape::Block;
    let cursor_is_wide = cursor_active && cur_state.wide;
    let alt_screen = vt.modes().contains(TermModes::ALT_SCREEN);
    let base_abs_row = vt.visible_row_to_abs(0);

    let kitty_placements = vt.image_placements();
    let can_be_empty =
        live_cursor && kitty_placements.is_empty() && !alt_screen && vt.scrollback_len() == 0;

    if !kitty_placements.is_empty() {
        append_kitty_image_placements(
            kitty_placements,
            Rect::new(grid_x, grid_y, grid_w, grid_bottom - grid_y),
            metrics,
            scene,
        );
    }

    let next_key = RowCacheKey {
        cols: total_cols,
        rows: vt.rows(),
        rect_bits: [
            rect.x.to_bits(),
            rect.y.to_bits(),
            rect.width.to_bits(),
            rect.height.to_bits(),
        ],
        metrics_bits: [
            metrics.font_size.to_bits(),
            metrics.cell_width.to_bits(),
            metrics.line_height.to_bits(),
        ],
        theme_id: theme.palette_id.clone(),
        theme_mode: theme.mode,
        theme_colors: [
            t.term_bg, t.text, t.accent, t.accent_2, t.muted, t.ok, t.warn, t.err,
        ],
        scroll_offset,
        base_abs_row: overlay.selection.and(base_abs_row),
        alt_screen,
        selection: overlay.selection,
        selection_mode: overlay.selection_mode,
        hovered_link: overlay.hovered_link.cloned(),
    };
    let next_cursor = CursorCacheState {
        row: cur_row_idx,
        col: cursor_col_idx,
        active: cursor_active,
        show: show_cursor,
        solid_block: solid_block_cursor,
        wide: cursor_is_wide,
        shape: cursor_shape,
    };

    let damage = vt.take_damage();
    let key_matches = cache.key.as_ref() == Some(&next_key) && cache.rows.len() == row_count;
    let sel_color = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 96);
    let cursor_row_visible = cur_row_idx < row_count
        && grid_y + (cur_row_idx as f64) * line_height + line_height <= grid_bottom;

    let visible_row_limit = (0..row_count)
        .take_while(|&r| grid_y + (r as f64) * line_height + line_height <= grid_bottom)
        .count();

    let full_rebuild = !key_matches || matches!(damage, VtDamage::Full);
    if full_rebuild {
        cache.rows.resize_with(row_count, CachedRowDrawList::default);
        for row_draw in &mut cache.rows {
            row_draw.clear();
        }
        let cursor_split = (cursor_active && cursor_row_visible)
            .then(|| cursor_ligature_split_span(vt, cur_row_idx, cursor_col_idx, cursor_is_wide));

        let mut current_row: Option<usize> = None;
        let mut current_params: Option<RowBuildParams<'_>> = None;
        let mut active_run: Option<ActiveRun> = None;

        vt.visit_visible_rows(&mut |row_idx, cell| {
            if current_row != Some(row_idx) {
                if let (Some(prev_row), Some(params), Some(run)) =
                    (current_row, current_params.as_ref(), active_run.take())
                {
                    if let Some(slot) = cache.rows.get_mut(prev_row) {
                        run.flush_into(
                            params.flush_ctx,
                            &mut slot.quads,
                            &mut slot.texts,
                            &mut slot.hit_rects,
                        );
                    }
                }
                current_row = Some(row_idx);
                if row_idx < visible_row_limit {
                    let row_y = grid_y + (row_idx as f64) * line_height;
                    let sel_bounds = base_abs_row.and_then(|base| {
                        selection_bounds_for_abs_row(
                            overlay.selection,
                            overlay.selection_mode,
                            base.saturating_add(row_idx),
                            total_cols,
                        )
                    });
                    current_params = Some(RowBuildParams {
                        flush_ctx: RowFlushCtx {
                            row_idx,
                            row_y,
                            grid_x,
                            grid_right,
                            metrics,
                        },
                        vis_row_u16: row_idx as u16,
                        is_cursor_row: show_cursor && row_idx == cur_row_idx,
                        solid_block_cursor,
                        cursor_col_idx,
                        cursor_is_wide,
                        sel_bounds,
                        cursor_split: if row_idx == cur_row_idx {
                            cursor_split
                        } else {
                            None
                        },
                        hovered_link: overlay.hovered_link,
                        sel_color,
                        theme,
                    });
                } else {
                    current_params = None;
                }
            }

            if let Some(slot) = cache.rows.get_mut(row_idx) {
                if cell_has_visible_content(&cell) {
                    slot.has_content = true;
                }
                if let Some(ref params) = current_params {
                    step_row_cell(
                        &cell,
                        params,
                        &mut active_run,
                        &mut slot.quads,
                        &mut slot.texts,
                        &mut slot.hit_rects,
                    );
                }
            }
        });
        if let (Some(prev_row), Some(params), Some(run)) =
            (current_row, current_params.as_ref(), active_run.take())
        {
            if let Some(slot) = cache.rows.get_mut(prev_row) {
                run.flush_into(
                    params.flush_ctx,
                    &mut slot.quads,
                    &mut slot.texts,
                    &mut slot.hit_rects,
                );
            }
        }
        cache.key = Some(next_key);
        cache.last_cursor = Some(next_cursor);
        cache.last_rebuilt_rows = row_count;
    } else if let VtDamage::Partial(lines) = damage {
        let mut dirty_rows = vec![false; row_count];
        for line in lines {
            let r = usize::from(line.row);
            if r < row_count {
                dirty_rows[r] = true;
            }
        }
        if cache.last_cursor != Some(next_cursor) {
            if let Some(prev_cur) = cache.last_cursor {
                if prev_cur.row < row_count {
                    dirty_rows[prev_cur.row] = true;
                }
            }
            if next_cursor.row < row_count {
                dirty_rows[next_cursor.row] = true;
            }
        }

        let cursor_split = if cursor_active
            && cursor_row_visible
            && dirty_rows.get(cur_row_idx).copied().unwrap_or(false)
        {
            Some(cursor_ligature_split_span(
                vt,
                cur_row_idx,
                cursor_col_idx,
                cursor_is_wide,
            ))
        } else {
            None
        };

        let mut rebuilt = 0usize;
        for (row_idx, is_dirty) in dirty_rows.into_iter().enumerate() {
            if !is_dirty {
                continue;
            }
            rebuilt = rebuilt.saturating_add(1);
            let Some(slot) = cache.rows.get_mut(row_idx) else {
                continue;
            };
            slot.clear();
            let clipped = row_idx >= visible_row_limit;
            let row_y = grid_y + (row_idx as f64) * line_height;
            let sel_bounds = if clipped {
                None
            } else {
                base_abs_row.and_then(|base| {
                    selection_bounds_for_abs_row(
                        overlay.selection,
                        overlay.selection_mode,
                        base.saturating_add(row_idx),
                        total_cols,
                    )
                })
            };
            let params = RowBuildParams {
                flush_ctx: RowFlushCtx {
                    row_idx,
                    row_y,
                    grid_x,
                    grid_right,
                    metrics,
                },
                vis_row_u16: row_idx as u16,
                is_cursor_row: show_cursor && row_idx == cur_row_idx,
                solid_block_cursor,
                cursor_col_idx,
                cursor_is_wide,
                sel_bounds,
                cursor_split: if row_idx == cur_row_idx {
                    cursor_split
                } else {
                    None
                },
                hovered_link: overlay.hovered_link,
                sel_color,
                theme,
            };
            let mut active_run: Option<ActiveRun> = None;
            vt.visit_visible_row(row_idx, &mut |cell| {
                if cell_has_visible_content(&cell) {
                    slot.has_content = true;
                }
                if !clipped {
                    step_row_cell(
                        &cell,
                        &params,
                        &mut active_run,
                        &mut slot.quads,
                        &mut slot.texts,
                        &mut slot.hit_rects,
                    );
                }
            });
            if let Some(run) = active_run.take() {
                run.flush_into(
                    params.flush_ctx,
                    &mut slot.quads,
                    &mut slot.texts,
                    &mut slot.hit_rects,
                );
            }
        }
        cache.last_cursor = Some(next_cursor);
        cache.last_rebuilt_rows = rebuilt;
    }

    let any_non_empty = !can_be_empty || cache.rows.iter().any(|r| r.has_content);
    if !any_non_empty {
        scene.push_text(SceneText {
            id: "term_welcome_line".into(),
            x: grid_x,
            y: grid_y,
            width: grid_w,
            height: line_height,
            text: overlay
                .empty_placeholder
                .unwrap_or("$ waiting for owo-ptyd shell...")
                .into(),
            font_size: metrics.font_size,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_TERM_CELLS,
        });
        if show_cursor {
            push_cursor_quad(
                scene,
                CursorRenderParams {
                    cursor_x: grid_x,
                    cursor_y: grid_y + line_height,
                    cursor_cols: 1.0,
                    cell_width,
                    line_height,
                    grid_right,
                    grid_bottom,
                    accent: t.accent,
                    viewport_focused,
                    shape: cursor_shape,
                },
            );
        }
        if let Some(preedit) = overlay.ime_preedit {
            append_ime_preedit(
                scene,
                preedit,
                grid_x,
                grid_y + line_height,
                grid_right,
                metrics,
                theme,
            );
        }
        if overlay.search.open {
            append_search_bar(scene, hit_rects, rect, overlay.search, theme);
        }
        return;
    }

    for row_draw in cache.rows.iter().take(visible_row_limit) {
        scene.quads.extend(row_draw.quads.iter().cloned());
        scene.texts.extend(row_draw.texts.iter().cloned());
        hit_rects.extend(row_draw.hit_rects.iter().cloned());
    }

    let match_color = ColorRgba::rgba(t.warn.r, t.warn.g, t.warn.b, 84);
    let active_match_color = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 144);
    let active_match = overlay.search.active_match();
    for row_idx in 0..visible_row_limit {
        let row_y = grid_y + (row_idx as f64) * line_height;
        let vis_row_u16 = row_idx as u16;
        let is_cursor_row = show_cursor && row_idx == cur_row_idx;
        let abs_row_opt = base_abs_row.map(|base| base.saturating_add(row_idx));
        let sel_col_bounds = abs_row_opt.and_then(|abs_row| {
            selection_bounds_for_abs_row(
                overlay.selection,
                overlay.selection_mode,
                abs_row,
                total_cols,
            )
        });

        if let Some(hov) = overlay.hovered_link {
            for &(seg_row, c0, c1) in &hov.segments {
                if seg_row == vis_row_u16 && c0 <= c1 {
                    let hx = grid_x + f64::from(c0) * cell_width;
                    let hw = (f64::from(u32::from(c1 - c0) + 1) * cell_width)
                        .min((grid_right - hx).max(0.0));
                    if hx < grid_right && hw > 0.0 {
                        scene.push_quad(
                            SceneQuad::new(
                                format!("term_link_hover_{row_idx}_{c0}"),
                                "decoration",
                                hx,
                                row_y + line_height - 2.0,
                                hw,
                                1.5,
                                t.accent,
                            )
                            .with_z_layer(Z_TERM_CELLS),
                        );
                    }
                }
            }
        }

        if let Some(abs_row) = abs_row_opt {
            if overlay.search.open && !overlay.search.matches.is_empty() {
                let start_idx = overlay
                    .search
                    .matches
                    .partition_point(|m| m.abs_row < abs_row);
                for m in &overlay.search.matches[start_idx..] {
                    if m.abs_row != abs_row {
                        break;
                    }
                    let mx = grid_x + f64::from(m.start_col) * cell_width;
                    let mw = (f64::from(u32::from(m.end_col.saturating_sub(m.start_col)) + 1)
                        * cell_width)
                        .min((grid_right - mx).max(0.0));
                    if mx < grid_right && mw > 0.0 {
                        let is_active = active_match == Some(*m);
                        let mut quad = SceneQuad::new(
                            if is_active {
                                format!("term_search_active_{row_idx}_{}", m.start_col)
                            } else {
                                format!("term_search_match_{row_idx}_{}", m.start_col)
                            },
                            "decoration",
                            mx,
                            row_y,
                            mw,
                            line_height,
                            if is_active {
                                active_match_color
                            } else {
                                match_color
                            },
                        )
                        .with_z_layer(Z_TERM_CELLS);
                        if is_active {
                            quad = quad.with_border(t.accent, 1.0);
                        }
                        scene.push_quad(quad);
                    }
                }
            }

            if let Some((c0, c1)) = sel_col_bounds {
                if c0 <= c1 {
                    let sel_x = grid_x + (c0 as f64) * cell_width;
                    let sel_w = (((c1 - c0 + 1) as f64) * cell_width)
                        .min((grid_right - sel_x).max(0.0));
                    if sel_x < grid_right && sel_w > 0.0 {
                        scene.push_quad(
                            SceneQuad::new(
                                format!("terminal_sel_{row_idx}"),
                                "decoration",
                                sel_x,
                                row_y,
                                sel_w,
                                line_height,
                                sel_color,
                            )
                            .with_z_layer(Z_TERM_CELLS),
                        );
                    }
                }
            }
        }

        if is_cursor_row {
            let cx = grid_x + (cursor_col_idx as f64) * cell_width;
            push_cursor_quad(
                scene,
                CursorRenderParams {
                    cursor_x: cx,
                    cursor_y: row_y,
                    cursor_cols: if cursor_is_wide { 2.0 } else { 1.0 },
                    cell_width,
                    line_height,
                    grid_right,
                    grid_bottom,
                    accent: t.accent,
                    viewport_focused,
                    shape: cursor_shape,
                },
            );
        }
        if live_cursor && row_idx == cur_row_idx {
            if let Some(preedit) = overlay.ime_preedit {
                let cx = grid_x + (cursor_col_idx as f64) * cell_width;
                append_ime_preedit(scene, preedit, cx, row_y, grid_right, metrics, theme);
            }
        }
    }

    if overlay.search.open {
        append_search_bar(scene, hit_rects, rect, overlay.search, theme);
    }
}

fn append_ime_preedit(
    scene: &mut RenderScene,
    preedit: &str,
    cursor_x: f64,
    cursor_y: f64,
    grid_right: f64,
    metrics: TerminalCellMetrics,
    theme: &ResolvedTheme,
) {
    if preedit.is_empty() {
        return;
    }
    let avail_w = (grid_right - cursor_x).max(0.0);
    if avail_w < metrics.cell_width {
        return;
    }
    let est_cols: usize = preedit
        .chars()
        .map(|c| if c.is_ascii() { 1 } else { 2 })
        .sum();
    let box_w = ((est_cols.max(1) as f64) * metrics.cell_width).min(avail_w);
    let t = &theme.tokens;
    scene.push_quad(
        SceneQuad::new(
            "term_ime_preedit_bg",
            "decoration",
            cursor_x,
            cursor_y,
            box_w,
            metrics.line_height,
            t.panel_2,
        )
        .with_border(t.accent, 1.0)
        .with_z_layer(Z_TERM_IME),
    );
    let style = CellGridStyle::new(metrics.cell_width as f32)
        .with_underline_style(UnderlineStyle::Single)
        .with_underline_color(Some(t.accent));
    scene.push_text(
        SceneText::cell_grid(
            "term_ime_preedit_text",
            Rect::new(cursor_x, cursor_y, box_w, metrics.line_height),
            preedit.to_owned(),
            metrics.font_size,
            false,
            t.text,
            style,
        )
        .with_z_layer(Z_TERM_IME),
    );
}

fn append_search_bar(
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
    rect: Rect,
    search: &TerminalSurfaceSearch,
    theme: &ResolvedTheme,
) {
    let t = &theme.tokens;
    let bar_w = 296.0_f64.min((rect.width - 16.0).max(0.0));
    let bar_h = 28.0;
    if bar_w < 120.0 || rect.height < bar_h + 12.0 {
        return;
    }
    let bar_x = rect.x + rect.width - bar_w - 8.0;
    let bar_y = rect.y + 6.0;
    let z = Z_TERM_SEARCH_BAR;

    let bar_quad = SceneQuad::new(
        "term_search_bar",
        "search_bar",
        bar_x,
        bar_y,
        bar_w,
        bar_h,
        t.panel,
    )
    .with_border(t.accent, 1.0)
    .with_z_layer(z);
    hit_rects.push(bar_quad.to_layout_rect());
    scene.push_quad(bar_quad);

    let btn_w = 22.0;
    let btn_h = 20.0;
    let btn_y = bar_y + 4.0;
    let close_x = bar_x + bar_w - btn_w - 4.0;
    let next_x = close_x - btn_w - 2.0;
    let prev_x = next_x - btn_w - 2.0;
    let count_w = 46.0;
    let count_x = prev_x - count_w - 4.0;
    let query_x = bar_x + 8.0;
    let query_w = (count_x - query_x - 4.0).max(20.0);

    let (display_query, query_color) = if search.query.is_empty() {
        ("Find in terminal...".to_owned(), t.muted)
    } else {
        (search.query.clone(), t.text)
    };
    scene.push_text(SceneText {
        id: "term_search_query".into(),
        x: query_x,
        y: bar_y + 5.0,
        width: query_w,
        height: 18.0,
        text: display_query,
        font_size: 11.0,
        bold: false,
        color: query_color,
        align: TextAlign::Left,
        z_layer: z,
    });

    let (cur, total) = search.match_summary();
    scene.push_text(SceneText {
        id: "term_search_count".into(),
        x: count_x,
        y: bar_y + 5.0,
        width: count_w,
        height: 18.0,
        text: format!("{cur}/{total}"),
        font_size: 10.0,
        bold: false,
        color: t.muted,
        align: TextAlign::Right,
        z_layer: z,
    });

    for (id, x, label) in [
        ("term_search_prev", prev_x, "↑"),
        ("term_search_next", next_x, "↓"),
        ("term_search_close", close_x, "×"),
    ] {
        let q = SceneQuad::new(id, "button", x, btn_y, btn_w, btn_h, t.panel_2)
            .with_border(t.border, 1.0)
            .with_z_layer(z);
        hit_rects.push(q.to_layout_rect());
        scene.push_quad(q);
        scene.push_text(SceneText {
            id: format!("{id}_label"),
            x,
            y: btn_y + 2.0,
            width: btn_w,
            height: 16.0,
            text: label.to_owned(),
            font_size: 11.0,
            bold: true,
            color: t.text,
            align: TextAlign::Center,
            z_layer: z,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::{PaletteRegistry, DEFAULT_BORING_PALETTE};
    use crate::terminal_vt::GhosttyVt;
    use crate::DisplayMode;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn surface_80x24() -> Result<OwOMetalSurface<GhosttyVt>, TerminalError> {
        let mut s = OwOMetalSurface::new(GhosttyVt::new(40, 10)?);
        s.set_grid_content_rect(Rect::new(0.0, 0.0, 400.0, 260.0));
        Ok(s)
    }

    fn cell_center(row: u16, col: u16) -> (f64, f64) {
        (
            TERM_PAD_X + (f64::from(col) + 0.5) * TERM_CELL_WIDTH,
            TERM_PAD_Y + (f64::from(row) + 0.5) * TERM_LINE_HEIGHT,
        )
    }

    #[test]
    fn fractional_trackpad_scroll_accumulates_without_rounding_jitter() -> TestResult {
        let mut surface = surface_80x24()?;
        let mut events = Vec::new();
        for i in 0..30 {
            surface.feed_bytes(format!("line-{i:02}\r\n").as_bytes(), FeedMode::Live, &mut events);
        }
        assert_eq!(surface.vt().scroll_offset(), 0);

        // 50 tiny 0.016-line trackpad ticks total 0.80 lines -> must NOT step a line yet!
        for _ in 0..50 {
            let act = surface.handle_scroll_precise(
                cell_center(2, 2),
                0.0,
                0.016,
                TerminalModifiers::default(),
                true,
            );
            assert_eq!(act, SurfaceScrollAction::Accumulated);
            assert_eq!(surface.vt().scroll_offset(), 0);
        }

        // 13 more 0.016-line ticks push cumulative delta past 1.0 -> exactly 1 line scrolled.
        let mut stepped = 0usize;
        for _ in 0..13 {
            if let SurfaceScrollAction::Scrollback { offset } = surface.handle_scroll_precise(
                cell_center(2, 2),
                0.0,
                0.016,
                TerminalModifiers::default(),
                true,
            ) {
                stepped = offset;
            }
        }
        assert_eq!(stepped, 1);

        // Direction reversal clears fractional remainder cleanly.
        let rev = surface.handle_scroll_precise(
            cell_center(2, 2),
            0.0,
            -0.4,
            TerminalModifiers::default(),
            true,
        );
        assert_eq!(rev, SurfaceScrollAction::Accumulated);
        assert_eq!(surface.vt().scroll_offset(), 1);
        Ok(())
    }

    #[test]
    fn alt_screen_wheel_translates_vertical_and_horizontal_arrows_and_mouse_mode() -> TestResult {
        let mut surface = surface_80x24()?;
        let mut events = Vec::new();
        // Enter alternate screen with ?1007h (enabled by default in GhosttyVt).
        surface.feed_bytes(b"\x1b[?1049h\x1b[?1007h", FeedMode::Live, &mut events);

        let vert = surface.handle_scroll_precise(
            cell_center(1, 1),
            0.0,
            2.0,
            TerminalModifiers::default(),
            true,
        );
        assert_eq!(vert, SurfaceScrollAction::PtyBytes(b"\x1b[A\x1b[A".to_vec()));

        let horiz = surface.handle_scroll_precise(
            cell_center(1, 1),
            -2.0,
            0.0,
            TerminalModifiers::default(),
            true,
        );
        assert_eq!(horiz, SurfaceScrollAction::PtyBytes(b"\x1b[C\x1b[C".to_vec()));

        // Enable SGR mouse reporting (?1000h + ?1006h): vertical & horizontal wheel bursts.
        surface.feed_bytes(b"\x1b[?1000h\x1b[?1006h", FeedMode::Live, &mut events);
        let mouse_burst = surface.handle_scroll_precise(
            cell_center(2, 3),
            1.0,
            -2.0,
            TerminalModifiers::default(),
            true,
        );
        assert_eq!(
            mouse_burst,
            SurfaceScrollAction::PtyBytes(b"\x1b[<65;4;3M\x1b[<65;4;3M\x1b[<66;4;3M".to_vec())
        );
        Ok(())
    }

    #[test]
    fn double_click_word_triple_click_line_shift_extend_and_option_block_selection() -> TestResult {
        let mut surface = surface_80x24()?;
        let mut events = Vec::new();
        surface.feed_bytes(
            b"alpha_1 beta gamma\r\n1234567 8901 23456\r\nzzzzzzz yyyy xxxxx",
            FeedMode::Live,
            &mut events,
        );

        // Double-click inside "alpha_1" selects the whole word.
        assert!(surface.handle_click_count(cell_center(0, 3), 2, TerminalModifiers::default()));
        assert_eq!(surface.selection_mode(), SelectionMode::Word);
        assert_eq!(surface.selected_text().as_deref(), Some("alpha_1"));

        // Shift+Click extends from anchor to "beta".
        let shift = TerminalModifiers {
            shift: true,
            ..Default::default()
        };
        assert!(surface.handle_click_count(cell_center(0, 11), 1, shift));
        assert_eq!(surface.selected_text().as_deref(), Some("alpha_1 beta"));

        // Triple-click on row 1 selects the full logical line.
        assert!(surface.handle_click_count(cell_center(1, 2), 3, TerminalModifiers::default()));
        assert_eq!(surface.selection_mode(), SelectionMode::Line);
        assert_eq!(surface.selected_text().as_deref(), Some("1234567 8901 23456"));

        // Option+Drag rectangular block selection over columns 8..=11 across rows 0..=2.
        let alt = TerminalModifiers {
            alt: true,
            ..Default::default()
        };
        assert!(surface.handle_click_count(cell_center(0, 8), 1, alt));
        assert!(surface.handle_drag(cell_center(2, 11), alt));
        surface.handle_pointer_up();
        assert_eq!(surface.selection_mode(), SelectionMode::Block);
        assert_eq!(surface.selected_text().as_deref(), Some("beta\n8901\nyyyy"));
        Ok(())
    }

    #[test]
    fn drag_past_viewport_edges_auto_scrolls_scrollback() -> TestResult {
        let mut surface = surface_80x24()?;
        let mut events = Vec::new();
        for i in 0..25 {
            surface.feed_bytes(format!("row-{i:02}\r\n").as_bytes(), FeedMode::Live, &mut events);
        }
        assert_eq!(surface.vt().scroll_offset(), 0);
        assert!(surface.handle_click_count(cell_center(5, 0), 1, TerminalModifiers::default()));
        // Drag above the top edge of grid_content_rect -> auto-scrolls up into history.
        assert!(surface.handle_drag((TERM_PAD_X + 10.0, -30.0), TerminalModifiers::default()));
        assert!(
            surface.vt().scroll_offset() > 0,
            "dragging past top viewport edge must auto-scroll into scrollback"
        );
        assert!(surface.selected_text().is_some());
        Ok(())
    }

    #[test]
    fn selection_tracks_scrollback_eviction_and_clears_when_evicted() -> TestResult {
        let mut vt = GhosttyVt::new(24, 6)?;
        // Use a small 64 KiB page budget so eviction triggers deterministically in milliseconds.
        vt.set_scrollback_max_bytes(64 * 1024)?;
        let mut surface = OwOMetalSurface::new(vt);
        surface.set_grid_content_rect(Rect::new(0.0, 0.0, 300.0, 200.0));
        let mut events = Vec::new();
        let mut batch = String::new();
        for i in 0..3_000 {
            use std::fmt::Write;
            let _ = writeln!(&mut batch, "evict-{i:05}\r");
        }
        surface.feed_bytes(batch.as_bytes(), FeedMode::Live, &mut events);
        let cap_len = surface.vt().scrollback_len();
        assert!(cap_len > 20 && cap_len < 3_000, "expected bounded scrollback eviction, got {cap_len}");

        // Select a row deep enough to survive one eviction wave, then get evicted by a larger wave.
        let target_row = cap_len / 2;
        surface.set_selection(TerminalSelection {
            anchor: (target_row, 0),
            focus: (target_row, 10),
        });
        let before = surface
            .selected_text()
            .ok_or("expected initial selected row")?;
        assert!(before.starts_with("evict-"), "got {before}");

        // Push a small wave -> selection must stay pinned to the exact same text!
        let mut more = String::new();
        for i in 3_000..3_020 {
            use std::fmt::Write;
            let _ = writeln!(&mut more, "evict-{i:05}\r");
        }
        surface.feed_bytes(more.as_bytes(), FeedMode::Live, &mut events);
        assert_eq!(surface.selected_text().as_deref(), Some(before.as_str()));

        // Push enough lines to evict the selected page completely -> selection clears cleanly!
        let mut flush = String::new();
        for i in 3_020..6_500 {
            use std::fmt::Write;
            let _ = writeln!(&mut flush, "evict-{i:05}\r");
        }
        surface.feed_bytes(flush.as_bytes(), FeedMode::Live, &mut events);
        assert_eq!(surface.selection(), None);
        Ok(())
    }

    #[test]
    fn search_cursor_rect_ime_preedit_and_styled_underlines_render_into_scene() -> TestResult {
        let mut surface = surface_80x24()?;
        let mut events = Vec::new();
        // SGR 4:3 curly underline + SGR 58:2:255:80:120 underline color + wide glyph + searchable text.
        surface.feed_bytes(
            "\x1b[4:3;58:2:255:80:120merr界\x1b[0m findme\r\nhttps://owo.dev/docs\r\nfindme again"
                .as_bytes(),
            FeedMode::Live,
            &mut events,
        );

        let cur_rect = surface
            .cursor_viewport_rect()
            .ok_or("expected live cursor_viewport_rect")?;
        assert!(cur_rect.width >= TERM_CELL_WIDTH - 0.01);
        assert!((cur_rect.height - TERM_LINE_HEIGHT).abs() < 0.01);

        surface.set_ime_preedit(Some("かな".into()));
        assert_eq!(surface.ime_preedit(), Some("かな"));

        // Hover over the URL on row 1.
        let hovered = surface.handle_hover(cell_center(1, 5));
        assert_eq!(hovered, Some("https://owo.dev/docs"));

        // Open search and search for "findme" (2 matches).
        surface.open_search();
        surface.set_search_query("findme".into());
        assert_eq!(surface.search_state().match_summary(), (2, 2));
        let next = surface.search_next().ok_or("expected wrap to first match")?;
        assert_eq!(next.abs_row, 0);
        assert_eq!(surface.search_state().match_summary(), (1, 2));

        let theme = PaletteRegistry::new().resolve(
            DisplayMode::Boring,
            DEFAULT_BORING_PALETTE,
            "pixel-biome",
            false,
        );
        let mut scene = RenderScene::new(400, 260, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
        let mut hits = Vec::new();
        surface.append_surface_scene(true, &theme, &mut scene, &mut hits);

        // Verify styled curly underline + underline color + VT-authoritative CellGridSpans!
        let err_run = scene
            .texts
            .iter()
            .find(|t| t.id == "term_run_0_0")
            .ok_or("missing styled term_run_0_0")?;
        assert_eq!(err_run.display_text(), "err界");
        let style = err_run
            .cell_grid_style()
            .ok_or("missing CellGridStyle on term_run_0_0")?;
        assert_eq!(style.underline_style, UnderlineStyle::Curly);
        assert_eq!(style.underline_color, Some(ColorRgba::rgb(255, 80, 120)));
        let spans: Vec<_> = err_run
            .iter_cell_grid_spans()
            .ok_or("expected authoritative CellGridSpans on non-ASCII wide run")?
            .collect();
        assert_eq!(spans.len(), 4);
        assert_eq!((spans[3].0.col, spans[3].0.width, spans[3].1), (3, 2, "界"));

        // Verify hover underline quad, search bar, search match quads, and IME preedit!
        assert!(scene.quads.iter().any(|q| q.id == "term_link_hover_1_0"));
        assert!(scene.quads.iter().any(|q| q.id == "term_search_bar"));
        assert!(scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("term_search_active_")));
        assert!(scene.quads.iter().any(|q| q.id == "term_ime_preedit_bg"));
        assert!(scene.texts.iter().any(|t| t.id == "term_ime_preedit_text"));
        Ok(())
    }

    #[test]
    fn review_fixes_80col_eviction_backward_shift_extend_osc8_hover_and_hidden_cursor_ime()
    -> TestResult {
        // 1. Eviction tracking works on an 80-column terminal bounded by byte cap.
        let mut wide_vt = GhosttyVt::new(80, 10)?;
        wide_vt.set_scrollback_max_bytes(128 * 1024)?;
        let mut wide = OwOMetalSurface::new(wide_vt);
        wide.set_grid_content_rect(Rect::new(0.0, 0.0, 720.0, 260.0));
        let mut events = Vec::new();
        let mut fill = String::new();
        for i in 0..2_400 {
            use std::fmt::Write;
            let _ = writeln!(&mut fill, "wide-evict-{i:05}\r");
        }
        wide.feed_bytes(fill.as_bytes(), FeedMode::Live, &mut events);
        let cap = wide.vt().scrollback_len();
        assert!(cap > 20 && cap < 2_400, "expected 80-col byte cap < 2400, got {cap}");
        let pick_row = cap / 2;
        wide.set_selection(TerminalSelection {
            anchor: (pick_row, 0),
            focus: (pick_row, 15),
        });
        let pinned = wide.selected_text().ok_or("expected selected row")?;
        let mut more = String::new();
        for i in 2_400..2_410 {
            use std::fmt::Write;
            let _ = writeln!(&mut more, "wide-evict-{i:05}\r");
        }
        wide.feed_bytes(more.as_bytes(), FeedMode::Live, &mut events);
        assert_eq!(wide.selected_text().as_deref(), Some(pinned.as_str()));

        // 2. Backward Shift+Click after double-click word keeps the original word included.
        let mut s = surface_80x24()?;
        s.feed_bytes(b"one two three\r\nfour five", FeedMode::Live, &mut events);
        assert!(s.handle_click_count(cell_center(0, 5), 2, TerminalModifiers::default()));
        assert_eq!(s.selected_text().as_deref(), Some("two"));
        s.handle_pointer_up();
        let shift = TerminalModifiers {
            shift: true,
            ..Default::default()
        };
        assert!(s.handle_click_count(cell_center(0, 0), 1, shift));
        assert_eq!(s.selected_text().as_deref(), Some("one two"));
        s.handle_pointer_up();

        // 3. Soft-wrapped URL + OSC-8 hover spans clear on scroll; delimiter does not trigger hover.
        let mut link_s = OwOMetalSurface::new(GhosttyVt::new(16, 6)?);
        link_s.set_grid_content_rect(Rect::new(0.0, 0.0, 200.0, 180.0));
        link_s.feed_bytes(
            b"(https://example.org/path).\r\n\x1b]8;;https://osc8.dev\x07click\x1b]8;;\x07\r\n\r\n\r\n\r\n\r\n\r\n",
            FeedMode::Live,
            &mut events,
        );
        link_s.vt_mut().scroll_lines(4);
        assert_eq!(link_s.handle_hover(cell_center(0, 0)), None); // outer '(' delimiter
        assert_eq!(
            link_s.handle_hover(cell_center(0, 2)),
            Some("https://example.org/path")
        );
        assert_eq!(
            link_s.hovered_link().map(|h| h.segments.len()),
            Some(2),
            "soft-wrapped URL must emit two visible segments"
        );
        assert_eq!(
            link_s.handle_hover(cell_center(2, 1)),
            Some("https://osc8.dev")
        );
        let _ = link_s.handle_scroll_precise(
            cell_center(1, 1),
            0.0,
            -1.0,
            TerminalModifiers::default(),
            false,
        );
        assert!(link_s.hovered_link().is_none(), "scroll must clear hovered link");

        // 4. Hidden hardware cursor (?25l) still renders inline IME preedit; non-finite Rect is safe.
        let mut ime_s = surface_80x24()?;
        ime_s.feed_bytes(b"\x1b[?25lprompt> ", FeedMode::Live, &mut events);
        ime_s.set_ime_preedit(Some("漢".into()));
        let theme = PaletteRegistry::new().resolve(
            DisplayMode::Boring,
            DEFAULT_BORING_PALETTE,
            "pixel-biome",
            false,
        );
        let mut scene = RenderScene::new(400, 260, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
        let mut hits = Vec::new();
        ime_s.append_surface_scene(true, &theme, &mut scene, &mut hits);
        assert!(scene.texts.iter().any(|t| t.id == "term_ime_preedit_text"));

        ime_s.set_grid_content_rect(Rect::new(f64::NAN, 0.0, 200.0, 200.0));
        assert_eq!(ime_s.cursor_viewport_rect(), None);
        assert_eq!(edge_overshoot_lines(Rect::new(0.0, f64::INFINITY, 200.0, 200.0), 10.0), 0);

        // 5. Off-screen scrollback search jumps into view; Cmd+G after close reopens search cleanly.
        let mut search_s = surface_80x24()?;
        search_s.feed_bytes(b"ancient-needle\r\n", FeedMode::Live, &mut events);
        for i in 0..25 {
            search_s.feed_bytes(format!("filler-{i:02}\r\n").as_bytes(), FeedMode::Live, &mut events);
        }
        search_s.open_search();
        search_s.set_search_query("ancient-needle".into());
        assert!(
            search_s.vt().scroll_offset() > 0,
            "search must scroll off-screen scrollback match into view"
        );
        search_s.close_search();
        assert!(!search_s.search_state().open);
        assert!(search_s.search_next().is_some());
        assert!(
            search_s.search_state().open,
            "Cmd+G after close must reopen search bar so highlights remain dismissable"
        );
        Ok(())
    }
}
