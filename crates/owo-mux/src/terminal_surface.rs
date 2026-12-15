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

use owo_ctl::LayoutRect;

use crate::palette::ResolvedTheme;
use crate::render_target::{
    classify_glyph_fallback, render_glyph_fallback, CellGridSpan, CellGridStyle, ColorRgba,
    GlyphFallback, Rect, RenderScene, SceneQuad, SceneText, TextAlign, UnderlineStyle, Z_PANEL,
};
use crate::terminal_input::{
    encode_key_event, encode_mouse_event, TerminalKey, TerminalKeyEventKind, TerminalModifiers,
    TerminalMouseAction, TerminalMouseButton,
};
use crate::terminal_link::{hovered_link_span_in_vt, vt_row_soft_wraps};
use crate::terminal_pane::{contrast_on, TerminalSelection};
use crate::terminal_vt::{
    resolve_terminal_color, CellView, CursorShape, FeedMode, TermModes, TerminalError, TerminalVt,
    UnderlineStyle as VtUnderlineStyle, VtEvent,
};

/// Monospace terminal font size in logical points (`Variant #16`).
pub const TERM_FONT_SIZE: f64 = 13.0;
/// Terminal row height in logical points (`Variant #16`).
pub const TERM_LINE_HEIGHT: f64 = 21.0;
/// Exact `0xProto` monospace advance (`620 / 1000` em * `13.0px`) so cell bg quads and cursor align.
pub const TERM_CELL_WIDTH: f64 = 8.06;
/// Horizontal padding inside `grid_content_rect`.
pub const TERM_PAD_X: f64 = 16.0;
/// Vertical padding inside `grid_content_rect`.
pub const TERM_PAD_Y: f64 = 14.0;

/// Hard cap on stored search matches to keep 4,000-line scrollback search sub-millisecond.
const MAX_SEARCH_MATCHES: usize = 10_000;
/// Maximum soft-wrapped row walk when resolving logical line spans.
const MAX_SOFT_WRAP_WALK: usize = 256;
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

/// Concrete Seam 2 Metal scene surface parameterized over any Seam 1 [`TerminalVt`] backend.
#[derive(Debug)]
pub struct OwOMetalSurface<E: TerminalVt> {
    vt: E,
    grid_content_rect: Rect,
    selection: Option<TerminalSelection>,
    selection_mode: SelectionMode,
    select_anchor: Option<(usize, u16)>,
    word_anchor_span: Option<((usize, u16), (usize, u16))>,
    scroll_accum_y: f64,
    scroll_accum_x: f64,
    hovered_link: Option<HoveredLinkSpan>,
    search: TerminalSurfaceSearch,
    ime_preedit: Option<String>,
}

impl<E: TerminalVt> OwOMetalSurface<E> {
    /// Creates a new surface wrapping `vt` with an empty initial `grid_content_rect`.
    #[must_use]
    pub fn new(vt: E) -> Self {
        Self {
            vt,
            grid_content_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
            selection: None,
            selection_mode: SelectionMode::Normal,
            select_anchor: None,
            word_anchor_span: None,
            scroll_accum_y: 0.0,
            scroll_accum_x: 0.0,
            hovered_link: None,
            search: TerminalSurfaceSearch::default(),
            ime_preedit: None,
        }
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
        if was_alt != now_alt || (!now_alt && after_history < prev_history) {
            self.select_anchor = None;
            self.word_anchor_span = None;
            self.clear_selection();
            self.hovered_link = None;
        } else if let Some(probe) = eviction_probe {
            self.adjust_selection_for_eviction(probe, may_have_scrolled);
        }

        // shortcut: rescans open search matches on PTY feed, upgrade to dirty-flag/incremental scan if streaming heavy output with Cmd+F open.
        if self.search.open && !self.search.query.is_empty() {
            self.recompute_search_matches(false);
        }
    }

    /// Maps a logical viewport point inside `grid_content_rect` to 0-based visible `(row, col)`.
    #[must_use]
    pub fn point_to_grid_cell_in_rect(&self, rect: Rect, pt: (f64, f64)) -> Option<(u16, u16)> {
        point_to_grid_cell(rect, self.vt.cols(), self.vt.rows(), pt)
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
        cursor_viewport_rect_for(&self.vt, rect)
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
        append_vt_surface_grid(
            &self.vt,
            SurfaceRenderOverlay {
                selection: self.selection,
                selection_mode: self.selection_mode,
                hovered_link: self.hovered_link.as_ref(),
                search: &self.search,
                ime_preedit: self.ime_preedit.as_deref(),
            },
            rect,
            viewport_focused,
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
        self.search.matches = find_search_matches(&self.vt, &self.search.query);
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
        cursor_viewport_rect_for(&self.vt, self.grid_content_rect)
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
            let overshoot = edge_overshoot_lines(self.grid_content_rect, pt.1);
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
                let scroll_left = whole_x > 0;
                if let Some(seq) = encode_horizontal_wheel_mouse(
                    scroll_left,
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

/// Encodes XTerm horizontal scroll wheel (`66` = WheelLeft, `67` = WheelRight) in SGR or X10 mode.
fn encode_horizontal_wheel_mouse(
    scroll_left: bool,
    mods: TerminalModifiers,
    col_0: u16,
    row_0: u16,
    cols: u16,
    rows: u16,
    mode: TermModes,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermModes::MOUSE_MODE) {
        return None;
    }
    let col = col_0.min(cols.saturating_sub(1)) + 1;
    let row = row_0.min(rows.saturating_sub(1)) + 1;
    let mut cb: u8 = if scroll_left { 66 } else { 67 };
    if mods.shift {
        cb |= 4;
    }
    if mods.alt {
        cb |= 8;
    }
    if mods.ctrl {
        cb |= 16;
    }
    if mode.contains(TermModes::SGR_MOUSE) {
        Some(format!("\x1b[<{cb};{col};{row}M").into_bytes())
    } else if col <= 223 && row <= 223 {
        Some(vec![
            0x1b,
            b'[',
            b'M',
            cb.saturating_add(32),
            (col as u8) + 32,
            (row as u8) + 32,
        ])
    } else {
        None
    }
}

fn rect_is_finite(rect: Rect) -> bool {
    rect.x.is_finite() && rect.y.is_finite() && rect.width.is_finite() && rect.height.is_finite()
}

/// Computes drawable grid origin/bounds and visible `(cols, rows)` inside `grid_content_rect`.
fn grid_geometry(rect: Rect, cols: u16, rows: u16) -> Option<(f64, f64, f64, f64, usize, usize)> {
    if !rect_is_finite(rect) || rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    let grid_x = rect.x + TERM_PAD_X;
    let grid_y = rect.y + TERM_PAD_Y;
    let grid_w = (rect.width - TERM_PAD_X * 2.0).max(0.0);
    let grid_bottom = rect.y + rect.height - TERM_PAD_Y;
    let grid_h = (grid_bottom - grid_y).max(0.0);
    if grid_w < TERM_CELL_WIDTH || grid_h < TERM_LINE_HEIGHT {
        return None;
    }
    let vis_cols = ((grid_w / TERM_CELL_WIDTH).floor() as usize).min(usize::from(cols));
    let vis_rows = ((grid_h / TERM_LINE_HEIGHT).floor() as usize).min(usize::from(rows));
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

/// Maps a logical viewport point inside `grid_content_rect` to clamped 0-based visible `(row, col)`.
#[must_use]
pub fn point_to_grid_cell(rect: Rect, cols: u16, rows: u16, pt: (f64, f64)) -> Option<(u16, u16)> {
    if !pt.0.is_finite() || !pt.1.is_finite() {
        return None;
    }
    let (grid_x, grid_y, _, _, vis_cols, vis_rows) = grid_geometry(rect, cols, rows)?;
    let vis_row = if pt.1 <= grid_y {
        0
    } else {
        (((pt.1 - grid_y) / TERM_LINE_HEIGHT).floor() as usize).min(vis_rows - 1) as u16
    };
    let col = if pt.0 <= grid_x {
        0
    } else {
        (((pt.0 - grid_x) / TERM_CELL_WIDTH).floor() as usize).min(vis_cols - 1) as u16
    };
    Some((vis_row, col))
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
pub fn edge_overshoot_lines(rect: Rect, pt_y: f64) -> isize {
    if !rect_is_finite(rect) || !pt_y.is_finite() || rect.height <= 0.0 {
        return 0;
    }
    let top = rect.y;
    let bottom = rect.y + rect.height;
    if pt_y < top {
        ((top - pt_y) / TERM_LINE_HEIGHT)
            .ceil()
            .clamp(1.0, 4.0) as isize
    } else if pt_y > bottom {
        -(((pt_y - bottom) / TERM_LINE_HEIGHT)
            .ceil()
            .clamp(1.0, 4.0) as isize)
    } else {
        0
    }
}

/// Computes the exact logical rectangle of the live cursor inside `grid_content_rect`.
#[must_use]
pub fn cursor_viewport_rect_for(vt: &dyn TerminalVt, rect: Rect) -> Option<Rect> {
    if vt.scroll_offset() > 0 {
        return None;
    }
    let (grid_x, grid_y, grid_right, grid_bottom, _, _) = grid_geometry(rect, vt.cols(), vt.rows())?;
    let cur = vt.cursor();
    let cur_row = cur.row.min(vt.rows().saturating_sub(1));
    let cur_col = cur.col.min(vt.cols().saturating_sub(1));
    let x = grid_x + f64::from(cur_col) * TERM_CELL_WIDTH;
    let y = grid_y + f64::from(cur_row) * TERM_LINE_HEIGHT;
    let cols_w = if cur.wide { 2.0 } else { 1.0 };
    let w = (TERM_CELL_WIDTH * cols_w).min((grid_right - x).max(0.0));
    if w <= 0.0 || y + TERM_LINE_HEIGHT > grid_bottom {
        return None;
    }
    Some(Rect::new(x, y, w, TERM_LINE_HEIGHT))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Whitespace,
    Word,
    Punct,
}

fn classify_word_char(ch: char) -> CharClass {
    if ch.is_whitespace() {
        CharClass::Whitespace
    } else if ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

/// Computes inclusive `(start_col, end_col)` of the word/run containing `(abs_row, col)`.
fn word_span_at(vt: &dyn TerminalVt, abs_row: usize, col: u16) -> (u16, u16) {
    let mut cells: Vec<(u8, char)> = Vec::with_capacity(usize::from(vt.cols()));
    if !vt.visit_abs_row(abs_row, &mut |cell| {
        cells.push((cell.width, cell.ch));
    }) || cells.is_empty()
    {
        return (col, col);
    }
    let len = cells.len();
    let mut idx = usize::from(col).min(len - 1);
    if cells[idx].0 == 0 && idx > 0 && cells[idx - 1].0 == 2 {
        idx -= 1;
    }
    let target_class = classify_word_char(cells[idx].1);

    let mut start = idx;
    while start > 0 {
        let mut prev = start - 1;
        if cells[prev].0 == 0 && prev > 0 && cells[prev - 1].0 == 2 {
            prev -= 1;
        }
        if classify_word_char(cells[prev].1) == target_class {
            start = prev;
        } else {
            break;
        }
    }

    let mut end = idx;
    if cells[end].0 == 2 && end + 1 < len && cells[end + 1].0 == 0 {
        end += 1;
    }
    while end + 1 < len {
        let next = end + 1;
        if cells[next].0 == 0 {
            end = next;
            continue;
        }
        if classify_word_char(cells[next].1) == target_class {
            end = next;
            if cells[end].0 == 2 && end + 1 < len && cells[end + 1].0 == 0 {
                end += 1;
            }
        } else {
            break;
        }
    }
    (start as u16, end as u16)
}

/// Computes the inclusive logical line `((first_row, 0), (last_row, cols - 1))` across soft wraps.
fn logical_line_span_at(vt: &dyn TerminalVt, abs_row: usize) -> ((usize, u16), (usize, u16)) {
    let total = vt.total_row_count();
    let max_row = total.saturating_sub(1);
    let clamped = abs_row.min(max_row);
    let max_col = vt.cols().saturating_sub(1);

    let mut first = clamped;
    let mut walked = 0usize;
    while first > 0 && walked < MAX_SOFT_WRAP_WALK && vt_row_soft_wraps(vt, first - 1) {
        first -= 1;
        walked += 1;
    }
    let mut last = clamped;
    walked = 0;
    while last < max_row && walked < MAX_SOFT_WRAP_WALK && vt_row_soft_wraps(vt, last) {
        last += 1;
        walked += 1;
    }
    ((first, 0), (last, max_col))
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

fn extract_row_slice(
    vt: &dyn TerminalVt,
    abs_row: usize,
    c0: usize,
    c1: usize,
    cols: usize,
) -> Option<(String, bool)> {
    let mut row_chars: Vec<(u8, char, Vec<char>, bool)> = Vec::with_capacity(cols);
    if !vt.visit_abs_row(abs_row, &mut |cell| {
        row_chars.push((
            cell.width,
            cell.ch,
            cell.zerowidth.to_vec(),
            cell.attrs.soft_wrap,
        ));
    }) || row_chars.is_empty()
    {
        return None;
    }
    let row_len = row_chars.len();
    let c0 = c0.min(row_len - 1);
    let c1 = c1.min(row_len - 1);
    let soft_wrapped = row_chars[row_len - 1].3;
    let start = if row_chars[c0].0 == 0 && c0 > 0 && row_chars[c0 - 1].0 == 2 {
        c0 - 1
    } else {
        c0
    };
    let mut raw = String::new();
    if start <= c1 {
        for item in &row_chars[start..=c1] {
            if item.0 == 0 {
                continue;
            }
            raw.push(item.1);
            for &zch in &item.2 {
                raw.push(zch);
            }
        }
    }
    Some((raw, soft_wrapped))
}

/// Extracts selected text for Normal/Word/Line (soft-wrap joining) or Block (rectangular columns).
#[must_use]
pub fn extract_selected_text(
    vt: &dyn TerminalVt,
    sel: TerminalSelection,
    mode: SelectionMode,
) -> Option<String> {
    let total_rows = vt.total_row_count();
    let cols = usize::from(vt.cols());
    if total_rows == 0 || cols == 0 {
        return None;
    }
    let max_row = total_rows - 1;
    let ((start_row, start_col), (end_row, end_col)) = sel.normalized();
    let (first_row, last_row) = if mode == SelectionMode::Block {
        (sel.anchor.0.min(sel.focus.0), sel.anchor.0.max(sel.focus.0).min(max_row))
    } else {
        (start_row, end_row.min(max_row))
    };
    if first_row > max_row {
        return None;
    }
    let block_lo = usize::from(sel.anchor.1.min(sel.focus.1)).min(cols - 1);
    let block_hi = usize::from(sel.anchor.1.max(sel.focus.1)).min(cols - 1);

    let mut out = String::new();
    let mut content = false;
    for abs_row in first_row..=last_row {
        let (c0, c1) = if mode == SelectionMode::Block {
            (block_lo, block_hi)
        } else {
            (
                if abs_row == first_row {
                    usize::from(start_col).min(cols - 1)
                } else {
                    0
                },
                if abs_row == last_row {
                    usize::from(end_col).min(cols - 1)
                } else {
                    cols - 1
                },
            )
        };
        let Some((raw, soft_wrapped)) = extract_row_slice(vt, abs_row, c0, c1, cols) else {
            if mode == SelectionMode::Block && abs_row < last_row {
                out.push('\n');
            }
            continue;
        };
        let wrapped = mode != SelectionMode::Block && abs_row < last_row && soft_wrapped;
        content |= !raw.trim_end().is_empty();
        out.push_str(if wrapped { &raw } else { raw.trim_end() });
        if !wrapped && abs_row < last_row {
            out.push('\n');
        }
    }
    content.then_some(out)
}

/// Finds all case-insensitive non-overlapping occurrences of `query` across scrollback + viewport.
fn find_search_matches(vt: &dyn TerminalVt, query: &str) -> Vec<SearchMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    let needle_chars: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if needle_chars.is_empty() {
        return Vec::new();
    }
    let total_rows = vt.total_row_count();
    let cols = usize::from(vt.cols());
    let mut matches = Vec::new();
    let mut row_lower: Vec<(char, u16, u16)> = Vec::with_capacity(cols);

    for abs_row in 0..total_rows {
        if matches.len() >= MAX_SEARCH_MATCHES {
            break;
        }
        row_lower.clear();
        if !vt.visit_abs_row(abs_row, &mut |cell| {
            if cell.width == 0 {
                return;
            }
            let c0 = cell.col;
            let c1 = cell.col.saturating_add(u16::from(cell.width.saturating_sub(1)));
            for lc in cell.ch.to_lowercase() {
                row_lower.push((lc, c0, c1));
            }
            for &zch in cell.zerowidth {
                for lc in zch.to_lowercase() {
                    row_lower.push((lc, c0, c1));
                }
            }
        }) {
            continue;
        }
        let nlen = needle_chars.len();
        if row_lower.len() < nlen {
            continue;
        }
        let mut i = 0usize;
        while i + nlen <= row_lower.len() {
            let mut matched = true;
            for k in 0..nlen {
                if row_lower[i + k].0 != needle_chars[k] {
                    matched = false;
                    break;
                }
            }
            if matched {
                matches.push(SearchMatch {
                    abs_row,
                    start_col: row_lower[i].1,
                    end_col: row_lower[i + nlen - 1].2,
                });
                if matches.len() >= MAX_SEARCH_MATCHES {
                    break;
                }
                i += nlen;
            } else {
                i += 1;
            }
        }
    }
    matches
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
}

fn effective_cell_style(
    view: &CellView<'_>,
    is_solid_block_cursor: bool,
    is_hovered_link: bool,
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
        };
    }
    let default_fg = if has_hyperlink { t.accent } else { t.text };
    let base_fg = attrs
        .fg
        .map_or(default_fg, |c| resolve_terminal_color(c, theme));
    let base_bg = attrs.bg.map(|c| resolve_terminal_color(c, theme));
    if attrs.inverse {
        ResolvedCellStyle {
            fg: base_bg.unwrap_or(t.term_bg),
            bg: Some(base_fg),
            bold: attrs.bold,
            dim: attrs.dim,
            italic: attrs.italic,
            underline_style,
            underline_color,
            strikethrough: attrs.strikethrough,
            has_hyperlink,
        }
    } else {
        ResolvedCellStyle {
            fg: base_fg,
            bg: base_bg,
            bold: attrs.bold,
            dim: attrs.dim,
            italic: attrs.italic,
            underline_style,
            underline_color,
            strikethrough: attrs.strikethrough,
            has_hyperlink,
        }
    }
}

struct CursorRenderParams {
    cursor_x: f64,
    cursor_y: f64,
    cursor_cols: f64,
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
        grid_right,
        grid_bottom,
        accent,
        viewport_focused,
        shape,
    } = params;
    if shape == CursorShape::Hidden {
        return;
    }
    let cursor_w = (TERM_CELL_WIDTH * cursor_cols).min((grid_right - cursor_x).max(0.0));
    if cursor_x + TERM_CELL_WIDTH <= grid_right
        && cursor_w > 0.0
        && cursor_y + TERM_LINE_HEIGHT <= grid_bottom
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
                TERM_LINE_HEIGHT,
                accent,
            )
            .with_z_layer(Z_PANEL),
            CursorShape::HollowBlock => SceneQuad::new(
                "terminal_cursor",
                "decoration",
                cursor_x,
                cursor_y,
                cursor_w,
                TERM_LINE_HEIGHT,
                ColorRgba::rgba(0, 0, 0, 0),
            )
            .with_border(accent, 1.5)
            .with_z_layer(Z_PANEL),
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
                    TERM_LINE_HEIGHT,
                    color,
                )
                .with_z_layer(Z_PANEL)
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
                    cursor_y + TERM_LINE_HEIGHT - 2.0,
                    cursor_w,
                    2.0,
                    color,
                )
                .with_z_layer(Z_PANEL)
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
    fallback_quad_cols: Vec<(usize, char)>,
    trimmed_text_len: usize,
    trimmed_spans_len: usize,
    trimmed_end_col: usize,
}

impl ActiveRun {
    fn flush(
        self,
        row_idx: usize,
        row_y: f64,
        grid_x: f64,
        grid_right: f64,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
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
        let run_x = grid_x + (self.start_col as f64) * TERM_CELL_WIDTH;
        let raw_w = ((effective_end_col - self.start_col) as f64) * TERM_CELL_WIDTH;
        let clipped_w = raw_w.min((grid_right - run_x).max(0.0));

        if let Some(bg_color) = self.style.bg {
            if clipped_w > 0.0 {
                scene.push_quad(
                    SceneQuad::new(
                        format!("term_bg_{row_idx}_{}", self.start_col),
                        "decoration",
                        run_x,
                        row_y,
                        clipped_w,
                        TERM_LINE_HEIGHT,
                        bg_color,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }
        }

        for (fcol, fch) in self.fallback_quad_cols {
            let fx = grid_x + (fcol as f64) * TERM_CELL_WIDTH;
            let fw = TERM_CELL_WIDTH.min((grid_right - fx).max(0.0));
            if fw > 0.0 {
                let _ = render_glyph_fallback(
                    fch,
                    Rect::new(fx, row_y, fw, TERM_LINE_HEIGHT),
                    self.style.fg,
                    &format!("term_glyph_{row_idx}_{fcol}"),
                    Z_PANEL,
                    scene,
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
            let grid_style = CellGridStyle::new(TERM_CELL_WIDTH as f32)
                .with_italic(self.style.italic)
                .with_dim(self.style.dim)
                .with_underline_style(effective_underline)
                .with_underline_color(self.style.underline_color)
                .with_strikethrough(self.style.strikethrough);
            let needs_authoritative_spans = !text.is_ascii()
                || spans
                    .iter()
                    .enumerate()
                    .any(|(idx, s)| usize::from(s.col) != idx || s.width != 1);
            let mut run = SceneText::cell_grid(
                format!("term_run_{row_idx}_{}", self.start_col),
                Rect::new(run_x, row_y, clipped_w.max(1.0), TERM_LINE_HEIGHT),
                text,
                TERM_FONT_SIZE,
                self.style.bold,
                self.style.fg,
                grid_style,
            )
            .with_z_layer(Z_PANEL);
            if needs_authoritative_spans {
                run = run.with_cell_spans(spans);
            }
            scene.push_text(run);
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
                    height: TERM_LINE_HEIGHT,
                    kind: Some("hyperlink".into()),
                    extra,
                });
            }
        }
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
    let t = &theme.tokens;
    let grid_x = rect.x + TERM_PAD_X;
    let grid_y = rect.y + TERM_PAD_Y;
    let grid_w = rect.width - TERM_PAD_X * 2.0;
    let grid_right = grid_x + grid_w;
    let grid_bottom = rect.y + rect.height - TERM_PAD_Y;
    if grid_w < TERM_CELL_WIDTH || grid_y + TERM_LINE_HEIGHT > grid_bottom {
        return;
    }

    let row_count = usize::from(vt.rows());
    let cur_state = vt.cursor();
    let cur_row = cur_state.row.min(vt.rows().saturating_sub(1));
    let cur_col = cur_state.col.min(vt.cols().saturating_sub(1));
    let live_cursor = vt.scroll_offset() == 0;
    let cursor_shape = cur_state.shape;
    let show_cursor = live_cursor && cur_state.visible && cursor_shape != CursorShape::Hidden;
    let solid_block_cursor = viewport_focused && cursor_shape == CursorShape::Block;

    let is_empty_buffer = live_cursor
        && !vt.modes().contains(TermModes::ALT_SCREEN)
        && vt.scrollback_len() == 0
        && {
            let mut empty = true;
            for idx in 0..row_count {
                vt.visit_visible_row(idx, &mut |c| {
                    if empty
                        && (c.ch != ' '
                            || !c.zerowidth.is_empty()
                            || c.attrs.fg.is_some()
                            || c.attrs.bg.is_some()
                            || c.attrs.bold
                            || c.attrs.dim
                            || c.attrs.italic
                            || c.attrs.underline.is_underlined()
                            || c.attrs.strikethrough
                            || c.attrs.inverse
                            || c.hyperlink_uri.is_some())
                    {
                        empty = false;
                    }
                });
                if !empty {
                    break;
                }
            }
            empty
        };

    if is_empty_buffer {
        scene.push_text(SceneText {
            id: "term_welcome_line".into(),
            x: grid_x,
            y: grid_y,
            width: grid_w,
            height: TERM_LINE_HEIGHT,
            text: "$ waiting for owo-ptyd shell...".into(),
            font_size: TERM_FONT_SIZE,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_PANEL,
        });
        if show_cursor {
            push_cursor_quad(
                scene,
                CursorRenderParams {
                    cursor_x: grid_x,
                    cursor_y: grid_y + TERM_LINE_HEIGHT,
                    cursor_cols: 1.0,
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
                grid_y + TERM_LINE_HEIGHT,
                grid_right,
                theme,
            );
        }
        if overlay.search.open {
            append_search_bar(scene, hit_rects, rect, overlay.search, theme);
        }
        return;
    }

    let sel_color = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 96);
    let match_color = ColorRgba::rgba(t.warn.r, t.warn.g, t.warn.b, 84);
    let active_match_color = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 144);
    let active_match = overlay.search.active_match();

    for row_idx in 0..row_count {
        let row_y = grid_y + (row_idx as f64) * TERM_LINE_HEIGHT;
        if row_y + TERM_LINE_HEIGHT > grid_bottom {
            break;
        }

        let is_cursor_row = show_cursor && row_idx == usize::from(cur_row);
        let cursor_col_idx = usize::from(cur_col);
        let cursor_is_wide = is_cursor_row && cur_state.wide;
        let vis_row_u16 = row_idx as u16;

        let mut active_run: Option<ActiveRun> = None;
        vt.visit_visible_row(row_idx, &mut |cell| {
            let col = usize::from(cell.col);
            let cell_x = grid_x + (col as f64) * TERM_CELL_WIDTH;
            if cell_x >= grid_right {
                return;
            }
            let is_cur = solid_block_cursor
                && is_cursor_row
                && (col == cursor_col_idx || (cursor_is_wide && col == cursor_col_idx + 1));
            let is_hov = overlay
                .hovered_link
                .is_some_and(|h| h.contains_cell(vis_row_u16, cell.col));
            let style = effective_cell_style(&cell, is_cur, is_hov, theme);

            let style_matches = active_run.as_ref().is_some_and(|run| {
                run.style == style && run.hyperlink_uri.as_deref() == cell.hyperlink_uri
            });
            if !style_matches {
                if let Some(prev) = active_run.take() {
                    prev.flush(row_idx, row_y, grid_x, grid_right, scene, hit_rects);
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
                    fallback_quad_cols: Vec::new(),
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

                if cell.attrs.hidden {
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
                match classify_glyph_fallback(cell.ch) {
                    GlyphFallback::RenderedQuads => {
                        run.fallback_quad_cols.push((col, cell.ch));
                        run.text.push(' ');
                        let byte_end = run.text.len();
                        run.spans.push(CellGridSpan::new(
                            rel_col,
                            u16::from(cell_w),
                            byte_start as u32,
                            byte_end as u32,
                        ));
                        run.trimmed_text_len = run.text.len();
                        run.trimmed_spans_len = run.spans.len();
                        run.trimmed_end_col = col + usize::from(cell_w);
                    }
                    GlyphFallback::Substitute(sub) => {
                        run.text.push(sub);
                        let byte_end = run.text.len();
                        run.spans.push(CellGridSpan::new(
                            rel_col,
                            u16::from(cell_w),
                            byte_start as u32,
                            byte_end as u32,
                        ));
                        if sub != ' ' {
                            run.trimmed_text_len = run.text.len();
                            run.trimmed_spans_len = run.spans.len();
                            run.trimmed_end_col = col + usize::from(cell_w);
                        }
                    }
                    GlyphFallback::Native => {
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
            }
        });
        if let Some(prev) = active_run.take() {
            prev.flush(row_idx, row_y, grid_x, grid_right, scene, hit_rects);
        }

        if let Some(hov) = overlay.hovered_link {
            for &(seg_row, c0, c1) in &hov.segments {
                if seg_row == vis_row_u16 && c0 <= c1 {
                    let hx = grid_x + f64::from(c0) * TERM_CELL_WIDTH;
                    let hw = (f64::from(u32::from(c1 - c0) + 1) * TERM_CELL_WIDTH)
                        .min((grid_right - hx).max(0.0));
                    if hx < grid_right && hw > 0.0 {
                        scene.push_quad(
                            SceneQuad::new(
                                format!("term_link_hover_{row_idx}_{c0}"),
                                "decoration",
                                hx,
                                row_y + TERM_LINE_HEIGHT - 2.0,
                                hw,
                                1.5,
                                t.accent,
                            )
                            .with_z_layer(Z_PANEL),
                        );
                    }
                }
            }
        }

        if let Some(abs_row) = vt.visible_row_to_abs(row_idx) {
            if overlay.search.open && !overlay.search.matches.is_empty() {
                let start_idx = overlay
                    .search
                    .matches
                    .partition_point(|m| m.abs_row < abs_row);
                for m in &overlay.search.matches[start_idx..] {
                    if m.abs_row != abs_row {
                        break;
                    }
                    let mx = grid_x + f64::from(m.start_col) * TERM_CELL_WIDTH;
                    let mw = (f64::from(u32::from(m.end_col.saturating_sub(m.start_col)) + 1)
                        * TERM_CELL_WIDTH)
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
                            TERM_LINE_HEIGHT,
                            if is_active {
                                active_match_color
                            } else {
                                match_color
                            },
                        )
                        .with_z_layer(Z_PANEL);
                        if is_active {
                            quad = quad.with_border(t.accent, 1.0);
                        }
                        scene.push_quad(quad);
                    }
                }
            }

            if let Some(sel) = overlay.selection {
                let col_bounds = if overlay.selection_mode == SelectionMode::Block {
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
                            usize::from(vt.cols()).saturating_sub(1)
                        };
                        Some((c0, c1))
                    } else {
                        None
                    }
                };
                if let Some((c0, c1)) = col_bounds {
                    if c0 <= c1 {
                        let sel_x = grid_x + (c0 as f64) * TERM_CELL_WIDTH;
                        let sel_w = (((c1 - c0 + 1) as f64) * TERM_CELL_WIDTH)
                            .min((grid_right - sel_x).max(0.0));
                        if sel_x < grid_right && sel_w > 0.0 {
                            scene.push_quad(
                                SceneQuad::new(
                                    format!("terminal_sel_{row_idx}"),
                                    "decoration",
                                    sel_x,
                                    row_y,
                                    sel_w,
                                    TERM_LINE_HEIGHT,
                                    sel_color,
                                )
                                .with_z_layer(Z_PANEL),
                            );
                        }
                    }
                }
            }
        }

        if is_cursor_row {
            let cx = grid_x + (cursor_col_idx as f64) * TERM_CELL_WIDTH;
            push_cursor_quad(
                scene,
                CursorRenderParams {
                    cursor_x: cx,
                    cursor_y: row_y,
                    cursor_cols: if cursor_is_wide { 2.0 } else { 1.0 },
                    grid_right,
                    grid_bottom,
                    accent: t.accent,
                    viewport_focused,
                    shape: cursor_shape,
                },
            );
        }
        // Render inline IME preedit even when a TUI hides the hardware cursor (`?25l`).
        if live_cursor && row_idx == usize::from(cur_row) {
            if let Some(preedit) = overlay.ime_preedit {
                let cx = grid_x + (cursor_col_idx as f64) * TERM_CELL_WIDTH;
                append_ime_preedit(scene, preedit, cx, row_y, grid_right, theme);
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
    theme: &ResolvedTheme,
) {
    if preedit.is_empty() {
        return;
    }
    let avail_w = (grid_right - cursor_x).max(0.0);
    if avail_w < TERM_CELL_WIDTH {
        return;
    }
    let est_cols: usize = preedit
        .chars()
        .map(|c| if c.is_ascii() { 1 } else { 2 })
        .sum();
    let box_w = ((est_cols.max(1) as f64) * TERM_CELL_WIDTH).min(avail_w);
    let t = &theme.tokens;
    scene.push_quad(
        SceneQuad::new(
            "term_ime_preedit_bg",
            "decoration",
            cursor_x,
            cursor_y,
            box_w,
            TERM_LINE_HEIGHT,
            t.panel_2,
        )
        .with_border(t.accent, 1.0)
        .with_z_layer(Z_PANEL + 1),
    );
    let style = CellGridStyle::new(TERM_CELL_WIDTH as f32)
        .with_underline_style(UnderlineStyle::Single)
        .with_underline_color(Some(t.accent));
    scene.push_text(
        SceneText::cell_grid(
            "term_ime_preedit_text",
            Rect::new(cursor_x, cursor_y, box_w, TERM_LINE_HEIGHT),
            preedit.to_owned(),
            TERM_FONT_SIZE,
            false,
            t.text,
            style,
        )
        .with_z_layer(Z_PANEL + 1),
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
    let z = Z_PANEL + 2;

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
    use crate::terminal_vt::{AlacrittyVt, MAX_VIEWER_SCROLLBACK_LINES};
    use crate::DisplayMode;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn surface_80x24() -> Result<OwOMetalSurface<AlacrittyVt>, TerminalError> {
        let mut s = OwOMetalSurface::new(AlacrittyVt::new(40, 10)?);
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
        // Enter alternate screen with ?1007h (enabled by default in AlacrittyVt).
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
        let mut surface = OwOMetalSurface::new(AlacrittyVt::new(24, 6)?);
        surface.set_grid_content_rect(Rect::new(0.0, 0.0, 300.0, 200.0));
        let mut events = Vec::new();
        // Fill past MAX_VIEWER_SCROLLBACK_LINES (4000).
        let mut batch = String::new();
        for i in 0..4_020 {
            use std::fmt::Write;
            let _ = writeln!(&mut batch, "evict-{i:05}\r");
        }
        surface.feed_bytes(batch.as_bytes(), FeedMode::Live, &mut events);
        assert_eq!(surface.vt().scrollback_len(), MAX_VIEWER_SCROLLBACK_LINES);

        // Select row 20 inside scrollback.
        surface.set_selection(TerminalSelection {
            anchor: (20, 0),
            focus: (20, 10),
        });
        let before = surface
            .selected_text()
            .ok_or("expected initial selected row")?;
        assert!(before.starts_with("evict-"), "got {before}");

        // Push 10 more lines -> ring evicts 10 lines; selection must track the same text!
        let mut more = String::new();
        for i in 4_020..4_030 {
            use std::fmt::Write;
            let _ = writeln!(&mut more, "evict-{i:05}\r");
        }
        surface.feed_bytes(more.as_bytes(), FeedMode::Live, &mut events);
        assert_eq!(surface.selected_text().as_deref(), Some(before.as_str()));

        // Push 30 more lines -> original row 20 (shifted to 10) is evicted off the top -> clears cleanly!
        let mut flush = String::new();
        for i in 4_030..4_060 {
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
        // 1. Eviction tracking works on an 80-column terminal capped by 4 MiB (< 4,000 lines).
        let mut wide = OwOMetalSurface::new(AlacrittyVt::new(80, 10)?);
        wide.set_grid_content_rect(Rect::new(0.0, 0.0, 720.0, 260.0));
        let mut events = Vec::new();
        let mut fill = String::new();
        for i in 0..2_400 {
            use std::fmt::Write;
            let _ = writeln!(&mut fill, "wide-evict-{i:05}\r");
        }
        wide.feed_bytes(fill.as_bytes(), FeedMode::Live, &mut events);
        let cap = wide.vt().scrollback_len();
        assert!(cap > 100 && cap < 4_000, "expected 80-col byte cap < 4000, got {cap}");
        wide.set_selection(TerminalSelection {
            anchor: (15, 0),
            focus: (15, 15),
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
        let mut link_s = OwOMetalSurface::new(AlacrittyVt::new(16, 6)?);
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
