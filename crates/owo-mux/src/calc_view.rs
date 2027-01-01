//! Native 120Hz Metal `SessionKind::Calc` split-gutter editor and view state (`#711`).
//!
//! Deliberately avoids [`crate::text_editor::TextEditor`] (which lacks scroll offset, re-wraps
//! from byte 0, lacks `SceneText::cell_grid`, and resets caret to EOF on `set_text`).
//!
//! Zero shadow math (`RULE-027`): every evaluated line value, error diagnostic, and KPI
//! originates exclusively from `owo-calcd` over `owod.sock`. When `owod` disconnects or daemon
//! launch fails, cached state is marked read-only (`stale == true`), a banner is displayed, and
//! all local edits fail closed with zero local disk bypass.

use std::collections::BTreeMap;

use owo_ctl::LayoutRect;
use serde_json::{Map, Value};

use crate::palette::ResolvedTheme;
use crate::render_target::{
    contrast_fallback, push_pixel_scrollbar, CellGridStyle, ColorRgba, PixelScrollbarParams, Rect,
    RenderScene, SceneQuad, SceneText, TextAlign, UnderlineStyle, Z_PANEL,
};
use crate::terminal_surface::{main_frame_rect, telemetry_frame_rect};

/// Canonical left-rail session ID prefix for `SessionKind::Calc` tiles.
pub const CALC_SESSION_ID_PREFIX: &str = "calc:";

/// Canonical `StateTable` key published by `owo-calcd`.
pub const CALC_STATUS_STATE_KEY: &str = "calc.status";

/// Default workbook ID when opening `owo-calcd` without an explicit ID.
pub const DEFAULT_CALC_WB_ID: &str = "scratch";

/// Default tab ID created on first workbook open.
pub const DEFAULT_CALC_TAB_ID: &str = "main";

/// Maximum UTF-8 byte length of one `.mmd` tab (mirrors `apps/owo-calc/src/core/limits.rs`).
pub const CALC_MAX_TAB_BYTES: usize = 65_536;

/// Maximum logical line count of one `.mmd` tab (mirrors `apps/owo-calc/src/core/limits.rs`).
pub const CALC_MAX_TAB_LINES: usize = 512;

/// Maximum `StateTable` JSON payload size accepted for `calc.*` deltas (`4 KiB`).
pub const CALC_STATE_MAX_BYTES: usize = 4_096;

/// Maximum simultaneous workbooks tracked in `SurfaceRegistry`.
pub const MAX_CALC_VIEWS: usize = 32;

/// Minimum WCAG 2.1 AA normal-text contrast ratio enforced across all Calc semantic pairs.
pub const CALC_WCAG_AA_MIN_CONTRAST: f64 = 4.5;

/// Editor monospace font size in logical points (`0xProto` scale from Figma `5:2`).
pub const CALC_EDITOR_FONT_SIZE: f64 = 13.0;

/// Editor line height in logical points.
pub const CALC_EDITOR_LINE_HEIGHT: f64 = 22.0;

/// Monospace cell advance for `0xProto` at `13.0px` logical size.
pub const CALC_EDITOR_CELL_ADVANCE: f32 = 7.8;

/// Line-number gutter width in logical points.
const CALC_LINE_NUM_GUTTER_W: f64 = 44.0;

/// Top offline banner height in logical points when `owod` is disconnected or launch failed.
const CALC_OFFLINE_BANNER_H: f64 = 28.0;

/// Default visible editor line window before the first render/resize updates viewport metrics.
const DEFAULT_VISIBLE_LINES: usize = 28;

/// Default offline banner message when no custom reason is provided.
const DEFAULT_OFFLINE_BANNER_MSG: &str = "OFFLINE — owod disconnected (read-only; edits paused)";

/// Typed fail-closed reason why a local [`CalcEditorState`] mutation was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalcEditRejection {
    /// `owod` is disconnected (`stale == true`) or daemon launch failed: zero local disk bypass.
    OfflineStale,
    /// Resulting UTF-8 source exceeds [`CALC_MAX_TAB_BYTES`].
    ByteLimitExceeded { attempted: usize, max: usize },
    /// Resulting logical line count exceeds [`CALC_MAX_TAB_LINES`].
    LineLimitExceeded { attempted: usize, max: usize },
}

/// Outcome of reconciling an authoritative `calc.tab_get` snapshot into [`CalcEditorState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Snapshot applied (or identical echo accepted); caller should update `eval_lines`/`kpi`.
    Applied,
    /// Snapshot matched our in-flight optimistic edit (`tab_rev == base + 1`) while newer local
    /// keystrokes remain dirty; caller should update `eval_lines`/`kpi` and flush remaining edits.
    MatchedInFlight,
    /// Snapshot was strictly older or stale relative to local pending edits; caller must skip
    /// overwriting `eval_lines`/`kpi`.
    SkippedStale,
}

/// Authoritative evaluated result for a single 1-indexed `.mmd` line from `owo-calcd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalcLineResult {
    pub line: usize,
    pub value: Option<String>,
    pub error: Option<String>,
}

/// Tracks one optimistic local edit currently in flight to `owo-calcd` via `calc.tab_edit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCalcEdit {
    pub client_edit_seq: u64,
    pub base_tab_rev: u64,
    pub submitted_text: String,
}

/// WCAG-AA verified color set resolved for rendering the Calc split-gutter surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalcResolvedPalette {
    pub editor_bg: ColorRgba,
    pub gutter_bg: ColorRgba,
    pub strip_bg: ColorRgba,
    pub banner_bg: ColorRgba,
    pub border: ColorRgba,
    pub active_line_bg: ColorRgba,
    pub selection_bg: ColorRgba,
    pub editor_fg: ColorRgba,
    pub line_num_fg: ColorRgba,
    pub result_fg: ColorRgba,
    pub error_fg: ColorRgba,
    pub error_gutter_fg: ColorRgba,
    pub warn_fg: ColorRgba,
    pub banner_fg: ColorRgba,
    pub strip_fg: ColorRgba,
    pub strip_muted_fg: ColorRgba,
    pub strip_kpi_fg: ColorRgba,
    pub caret_fg: ColorRgba,
}

fn composite_over_opaque(fg: ColorRgba, bg: ColorRgba) -> ColorRgba {
    let a = f64::from(fg.a) / 255.0;
    let inv = 1.0 - a;
    let blend = |f: u8, b: u8| {
        (f64::from(f) * a + f64::from(b) * inv)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    ColorRgba::rgb(blend(fg.r, bg.r), blend(fg.g, bg.g), blend(fg.b, bg.b))
}

fn contrast_fallback_dual(
    preferred: ColorRgba,
    bg_a: ColorRgba,
    bg_b: ColorRgba,
    min_ratio: f64,
) -> ColorRgba {
    let first = contrast_fallback(preferred, bg_a, min_ratio);
    let second = contrast_fallback(first, bg_b, min_ratio);
    if crate::render_target::wcag_contrast_ratio(second, bg_a) >= min_ratio {
        second
    } else {
        let white = ColorRgba::rgb(0xFF, 0xFF, 0xFF);
        let black = ColorRgba::rgb(0x00, 0x00, 0x00);
        let w_min = crate::render_target::wcag_contrast_ratio(white, bg_a)
            .min(crate::render_target::wcag_contrast_ratio(white, bg_b));
        let b_min = crate::render_target::wcag_contrast_ratio(black, bg_a)
            .min(crate::render_target::wcag_contrast_ratio(black, bg_b));
        if w_min >= b_min { white } else { black }
    }
}

/// Resolves all Calc surface foreground colors through [`contrast_fallback`] (`>= 4.5:1`)
/// against their exact painted backgrounds (including alpha-composited `active_line_bg`)
/// so every shipped biome passes WCAG 2.1 AA.
#[must_use]
pub fn resolve_calc_palette(theme: &ResolvedTheme) -> CalcResolvedPalette {
    let t = &theme.tokens;
    let editor_bg = t.term_bg;
    let gutter_bg = t.panel;
    let strip_bg = t.panel;
    let banner_bg = t.panel_2;
    let active_line_bg = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 26);
    let active_line_eff = composite_over_opaque(active_line_bg, editor_bg);
    let selection_bg = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 64);

    CalcResolvedPalette {
        editor_bg,
        gutter_bg,
        strip_bg,
        banner_bg,
        border: t.border,
        active_line_bg,
        selection_bg,
        editor_fg: contrast_fallback_dual(t.text, editor_bg, active_line_eff, CALC_WCAG_AA_MIN_CONTRAST),
        line_num_fg: contrast_fallback_dual(t.muted, editor_bg, active_line_eff, CALC_WCAG_AA_MIN_CONTRAST),
        result_fg: contrast_fallback(t.ok, gutter_bg, CALC_WCAG_AA_MIN_CONTRAST),
        error_fg: contrast_fallback_dual(t.err, editor_bg, active_line_eff, CALC_WCAG_AA_MIN_CONTRAST),
        error_gutter_fg: contrast_fallback(t.err, gutter_bg, CALC_WCAG_AA_MIN_CONTRAST),
        warn_fg: contrast_fallback(t.warn, strip_bg, CALC_WCAG_AA_MIN_CONTRAST),
        banner_fg: contrast_fallback(t.warn, banner_bg, CALC_WCAG_AA_MIN_CONTRAST),
        strip_fg: contrast_fallback(t.text, strip_bg, CALC_WCAG_AA_MIN_CONTRAST),
        strip_muted_fg: contrast_fallback(t.muted, strip_bg, CALC_WCAG_AA_MIN_CONTRAST),
        strip_kpi_fg: contrast_fallback(t.ok, strip_bg, CALC_WCAG_AA_MIN_CONTRAST),
        caret_fg: contrast_fallback_dual(t.accent, editor_bg, active_line_eff, CALC_WCAG_AA_MIN_CONTRAST),
    }
}

/// Dedicated scrollable `.mmd` editor supporting up to 512 logical lines (`64 KiB`), O(1) line
/// indexing, caret/selection/scroll preservation across authoritative `owo-calcd` round-trips,
/// and fail-closed offline rejection when `stale == true`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalcEditorState {
    text: String,
    line_starts: Vec<usize>,
    caret_line: usize,
    caret_col: usize,
    selection_anchor: Option<(usize, usize)>,
    preferred_col: Option<usize>,
    scroll_top_line: usize,
    visible_lines: usize,
    authoritative_tab_rev: u64,
    authoritative_eval_rev: u64,
    client_edit_seq: u64,
    in_flight_edit: Option<PendingCalcEdit>,
    dirty: bool,
    stale: bool,
}

impl Default for CalcEditorState {
    fn default() -> Self {
        Self::new()
    }
}

impl CalcEditorState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            text: String::new(),
            line_starts: vec![0],
            caret_line: 0,
            caret_col: 0,
            selection_anchor: None,
            preferred_col: None,
            scroll_top_line: 0,
            visible_lines: DEFAULT_VISIBLE_LINES,
            authoritative_tab_rev: 0,
            authoritative_eval_rev: 0,
            client_edit_seq: 0,
            in_flight_edit: None,
            dirty: false,
            stale: false,
        }
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn line_count(&self) -> usize {
        self.line_starts.len().max(1)
    }

    #[must_use]
    pub const fn caret_line(&self) -> usize {
        self.caret_line
    }

    #[must_use]
    pub const fn caret_col(&self) -> usize {
        self.caret_col
    }

    #[must_use]
    pub const fn caret(&self) -> (usize, usize) {
        (self.caret_line, self.caret_col)
    }

    #[must_use]
    pub const fn selection_anchor(&self) -> Option<(usize, usize)> {
        self.selection_anchor
    }

    #[must_use]
    pub const fn scroll_top_line(&self) -> usize {
        self.scroll_top_line
    }

    #[must_use]
    pub const fn authoritative_tab_rev(&self) -> u64 {
        self.authoritative_tab_rev
    }

    #[must_use]
    pub const fn authoritative_eval_rev(&self) -> u64 {
        self.authoritative_eval_rev
    }

    #[must_use]
    pub const fn client_edit_seq(&self) -> u64 {
        self.client_edit_seq
    }

    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[must_use]
    pub const fn is_stale(&self) -> bool {
        self.stale
    }

    #[must_use]
    pub fn in_flight_edit(&self) -> Option<&PendingCalcEdit> {
        self.in_flight_edit.as_ref()
    }

    /// Marks the editor stale (`owod` offline / launch failure) or live again.
    pub fn set_stale(&mut self, stale: bool) {
        self.stale = stale;
        if stale {
            self.in_flight_edit = None;
        }
    }

    /// Updates viewport line capacity and keeps `scroll_top_line` clamped.
    pub fn set_visible_lines(&mut self, visible_lines: usize) {
        self.visible_lines = visible_lines.max(1);
        self.scroll_top_line = self.scroll_top_line.min(self.max_scroll_top());
    }

    #[must_use]
    pub fn max_scroll_top(&self) -> usize {
        self.line_count().saturating_sub(self.visible_lines.max(1))
    }

    /// Returns the O(1) line slice (excluding trailing `\n`) for 0-indexed `line_idx`.
    #[must_use]
    pub fn line_str(&self, line_idx: usize) -> &str {
        let Some(&start) = self.line_starts.get(line_idx) else {
            return "";
        };
        let end = match self.line_starts.get(line_idx + 1) {
            Some(&next_start) => next_start.saturating_sub(1),
            None => self.text.len(),
        };
        self.text.get(start..end).unwrap_or("")
    }

    /// Returns the character length of 0-indexed `line_idx`.
    #[must_use]
    pub fn line_char_len(&self, line_idx: usize) -> usize {
        self.line_str(line_idx).chars().count()
    }

    /// Maps `(line, col)` to its exact UTF-8 byte offset inside `self.text`.
    #[must_use]
    pub fn byte_offset_for(&self, line: usize, col: usize) -> usize {
        let clamped_line = line.min(self.line_count().saturating_sub(1));
        let start = self.line_starts.get(clamped_line).copied().unwrap_or(0);
        let slice = self.line_str(clamped_line);
        let rel = slice
            .char_indices()
            .nth(col)
            .map_or(slice.len(), |(idx, _)| idx);
        start.saturating_add(rel).min(self.text.len())
    }

    /// Maps a byte offset inside `self.text` back to `(line, col)`.
    #[must_use]
    pub fn line_col_for_byte(&self, byte_offset: usize) -> (usize, usize) {
        let clamped = clamp_char_boundary(&self.text, byte_offset);
        let idx = match self.line_starts.binary_search(&clamped) {
            Ok(exact) => exact,
            Err(insert_pos) => insert_pos.saturating_sub(1),
        };
        let start = self.line_starts.get(idx).copied().unwrap_or(0);
        let col = self
            .text
            .get(start..clamped)
            .map_or(0, |prefix| prefix.chars().count());
        (idx, col)
    }

    /// Returns the ordered `(start_byte, end_byte)` selection range when non-empty.
    #[must_use]
    pub fn selection_byte_range(&self) -> Option<(usize, usize)> {
        let (al, ac) = self.selection_anchor?;
        let a = self.byte_offset_for(al, ac);
        let b = self.byte_offset_for(self.caret_line, self.caret_col);
        if a == b {
            None
        } else if a < b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    /// Returns the ordered `((start_line, start_col), (end_line, end_col))` selection endpoints.
    #[must_use]
    pub fn selection_line_col_range(&self) -> Option<((usize, usize), (usize, usize))> {
        let (start, end) = self.selection_byte_range()?;
        Some((self.line_col_for_byte(start), self.line_col_for_byte(end)))
    }

    /// Returns the selected text slice, if any.
    #[must_use]
    pub fn selected_text(&self) -> Option<&str> {
        let (start, end) = self.selection_byte_range()?;
        self.text.get(start..end)
    }

    /// Selects the entire buffer without mutating text.
    pub fn select_all(&mut self) {
        self.selection_anchor = Some((0, 0));
        let last_line = self.line_count().saturating_sub(1);
        self.caret_line = last_line;
        self.caret_col = self.line_char_len(last_line);
        self.preferred_col = None;
    }

    /// Places the caret at `(line, col)` clamped to document bounds and ensures visibility.
    pub fn set_caret(&mut self, line: usize, col: usize, extend_selection: bool) {
        if extend_selection {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some((self.caret_line, self.caret_col));
            }
        } else {
            self.selection_anchor = None;
        }
        let max_line = self.line_count().saturating_sub(1);
        self.caret_line = line.min(max_line);
        self.caret_col = col.min(self.line_char_len(self.caret_line));
        self.preferred_col = None;
        self.ensure_caret_visible();
    }

    /// Scrolls the viewport vertically by `delta_lines` (positive scrolls down, negative scrolls up).
    /// Remains permitted while `stale == true` so users can inspect cached sheets offline.
    pub fn scroll_by_lines(&mut self, delta_lines: isize) {
        let max_top = self.max_scroll_top();
        let next = if delta_lines >= 0 {
            self.scroll_top_line
                .saturating_add(delta_lines as usize)
                .min(max_top)
        } else {
            self.scroll_top_line
                .saturating_sub(delta_lines.unsigned_abs())
        };
        self.scroll_top_line = next;
    }

    /// Adjusts `scroll_top_line` minimally so `caret_line` is inside the visible viewport.
    pub fn ensure_caret_visible(&mut self) {
        let vis = self.visible_lines.max(1);
        if self.caret_line < self.scroll_top_line {
            self.scroll_top_line = self.caret_line;
        } else if self.caret_line >= self.scroll_top_line.saturating_add(vis) {
            self.scroll_top_line = self.caret_line.saturating_add(1).saturating_sub(vis);
        }
        self.scroll_top_line = self.scroll_top_line.min(self.max_scroll_top());
    }

    pub fn move_left(&mut self, extend_selection: bool) {
        if !extend_selection {
            if let Some((start, _)) = self.selection_byte_range() {
                let (l, c) = self.line_col_for_byte(start);
                self.caret_line = l;
                self.caret_col = c;
                self.selection_anchor = None;
                self.preferred_col = None;
                self.ensure_caret_visible();
                return;
            }
        }
        self.update_anchor_for_move(extend_selection);
        if self.caret_col > 0 {
            self.caret_col -= 1;
        } else if self.caret_line > 0 {
            self.caret_line -= 1;
            self.caret_col = self.line_char_len(self.caret_line);
        }
        self.preferred_col = None;
        self.ensure_caret_visible();
    }

    pub fn move_right(&mut self, extend_selection: bool) {
        if !extend_selection {
            if let Some((_, end)) = self.selection_byte_range() {
                let (l, c) = self.line_col_for_byte(end);
                self.caret_line = l;
                self.caret_col = c;
                self.selection_anchor = None;
                self.preferred_col = None;
                self.ensure_caret_visible();
                return;
            }
        }
        self.update_anchor_for_move(extend_selection);
        let line_len = self.line_char_len(self.caret_line);
        if self.caret_col < line_len {
            self.caret_col += 1;
        } else if self.caret_line + 1 < self.line_count() {
            self.caret_line += 1;
            self.caret_col = 0;
        }
        self.preferred_col = None;
        self.ensure_caret_visible();
    }

    pub fn move_up(&mut self, extend_selection: bool) {
        self.update_anchor_for_move(extend_selection);
        let pref = self.preferred_col.unwrap_or(self.caret_col);
        self.preferred_col = Some(pref);
        if self.caret_line > 0 {
            self.caret_line -= 1;
            self.caret_col = pref.min(self.line_char_len(self.caret_line));
        } else {
            self.caret_col = 0;
        }
        self.ensure_caret_visible();
    }

    pub fn move_down(&mut self, extend_selection: bool) {
        self.update_anchor_for_move(extend_selection);
        let pref = self.preferred_col.unwrap_or(self.caret_col);
        self.preferred_col = Some(pref);
        if self.caret_line + 1 < self.line_count() {
            self.caret_line += 1;
            self.caret_col = pref.min(self.line_char_len(self.caret_line));
        } else {
            self.caret_col = self.line_char_len(self.caret_line);
        }
        self.ensure_caret_visible();
    }

    pub fn move_line_start(&mut self, extend_selection: bool) {
        self.update_anchor_for_move(extend_selection);
        self.caret_col = 0;
        self.preferred_col = None;
        self.ensure_caret_visible();
    }

    pub fn move_line_end(&mut self, extend_selection: bool) {
        self.update_anchor_for_move(extend_selection);
        self.caret_col = self.line_char_len(self.caret_line);
        self.preferred_col = None;
        self.ensure_caret_visible();
    }

    pub fn move_doc_start(&mut self, extend_selection: bool) {
        self.update_anchor_for_move(extend_selection);
        self.caret_line = 0;
        self.caret_col = 0;
        self.preferred_col = None;
        self.ensure_caret_visible();
    }

    pub fn move_doc_end(&mut self, extend_selection: bool) {
        self.update_anchor_for_move(extend_selection);
        let last = self.line_count().saturating_sub(1);
        self.caret_line = last;
        self.caret_col = self.line_char_len(last);
        self.preferred_col = None;
        self.ensure_caret_visible();
    }

    pub fn page_up(&mut self, extend_selection: bool) {
        self.update_anchor_for_move(extend_selection);
        let step = self.visible_lines.max(1);
        let pref = self.preferred_col.unwrap_or(self.caret_col);
        self.preferred_col = Some(pref);
        self.caret_line = self.caret_line.saturating_sub(step);
        self.caret_col = pref.min(self.line_char_len(self.caret_line));
        self.scroll_top_line = self.scroll_top_line.saturating_sub(step);
        self.ensure_caret_visible();
    }

    pub fn page_down(&mut self, extend_selection: bool) {
        self.update_anchor_for_move(extend_selection);
        let step = self.visible_lines.max(1);
        let pref = self.preferred_col.unwrap_or(self.caret_col);
        self.preferred_col = Some(pref);
        let max_line = self.line_count().saturating_sub(1);
        self.caret_line = self.caret_line.saturating_add(step).min(max_line);
        self.caret_col = pref.min(self.line_char_len(self.caret_line));
        self.scroll_top_line = self
            .scroll_top_line
            .saturating_add(step)
            .min(self.max_scroll_top());
        self.ensure_caret_visible();
    }

    /// Inserts sanitized UTF-8 text at the caret (replacing any active selection), enforcing
    /// `stale == false`, `CALC_MAX_TAB_BYTES`, and `CALC_MAX_TAB_LINES` fail-closed.
    pub fn insert_str(&mut self, raw: &str) -> Result<u64, CalcEditRejection> {
        if self.stale {
            return Err(CalcEditRejection::OfflineStale);
        }
        let clean = normalize_editor_input(raw);
        // Forbidden-only input (e.g. a lone bidi control or ANSI escape) is a no-op and must not
        // destroy an active selection.
        if clean.is_empty() {
            return Ok(self.client_edit_seq);
        }
        let (replace_start, replace_end) = self.selection_byte_range().unwrap_or_else(|| {
            let pos = self.byte_offset_for(self.caret_line, self.caret_col);
            (pos, pos)
        });

        let mut candidate = String::with_capacity(
            self.text
                .len()
                .saturating_sub(replace_end - replace_start)
                .saturating_add(clean.len()),
        );
        candidate.push_str(&self.text[..replace_start]);
        candidate.push_str(&clean);
        candidate.push_str(&self.text[replace_end..]);

        validate_calc_limits(&candidate)?;

        let new_caret_byte = replace_start.saturating_add(clean.len());
        self.commit_local_buffer(candidate, new_caret_byte);
        Ok(self.client_edit_seq)
    }

    /// Inserts a newline (`\n`) at the caret, enforcing fail-closed offline & cap guards.
    pub fn insert_newline(&mut self) -> Result<u64, CalcEditRejection> {
        self.insert_str("\n")
    }

    /// Deletes the active selection or the character immediately preceding the caret.
    pub fn backspace(&mut self) -> Result<u64, CalcEditRejection> {
        if self.stale {
            return Err(CalcEditRejection::OfflineStale);
        }
        if let Some((start, end)) = self.selection_byte_range() {
            let mut candidate = String::with_capacity(self.text.len() - (end - start));
            candidate.push_str(&self.text[..start]);
            candidate.push_str(&self.text[end..]);
            self.commit_local_buffer(candidate, start);
            return Ok(self.client_edit_seq);
        }
        let caret_byte = self.byte_offset_for(self.caret_line, self.caret_col);
        if caret_byte == 0 {
            return Ok(self.client_edit_seq);
        }
        let prev_byte = self.text[..caret_byte]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx);
        let mut candidate = String::with_capacity(self.text.len() - (caret_byte - prev_byte));
        candidate.push_str(&self.text[..prev_byte]);
        candidate.push_str(&self.text[caret_byte..]);
        self.commit_local_buffer(candidate, prev_byte);
        Ok(self.client_edit_seq)
    }

    /// Deletes the active selection or the character immediately after the caret.
    pub fn delete_forward(&mut self) -> Result<u64, CalcEditRejection> {
        if self.stale {
            return Err(CalcEditRejection::OfflineStale);
        }
        if let Some((start, end)) = self.selection_byte_range() {
            let mut candidate = String::with_capacity(self.text.len() - (end - start));
            candidate.push_str(&self.text[..start]);
            candidate.push_str(&self.text[end..]);
            self.commit_local_buffer(candidate, start);
            return Ok(self.client_edit_seq);
        }
        let caret_byte = self.byte_offset_for(self.caret_line, self.caret_col);
        if caret_byte >= self.text.len() {
            return Ok(self.client_edit_seq);
        }
        let next_len = self.text[caret_byte..]
            .chars()
            .next()
            .map_or(0, char::len_utf8);
        let next_byte = caret_byte.saturating_add(next_len);
        let mut candidate = String::with_capacity(self.text.len() - next_len);
        candidate.push_str(&self.text[..caret_byte]);
        candidate.push_str(&self.text[next_byte..]);
        self.commit_local_buffer(candidate, caret_byte);
        Ok(self.client_edit_seq)
    }

    /// Cuts the active selection, returning the removed text (fail-closed when `stale == true`).
    pub fn cut_selection(&mut self) -> Result<Option<String>, CalcEditRejection> {
        if self.stale {
            return Err(CalcEditRejection::OfflineStale);
        }
        let Some((start, end)) = self.selection_byte_range() else {
            return Ok(None);
        };
        let removed = self.text[start..end].to_owned();
        let mut candidate = String::with_capacity(self.text.len() - (end - start));
        candidate.push_str(&self.text[..start]);
        candidate.push_str(&self.text[end..]);
        self.commit_local_buffer(candidate, start);
        Ok(Some(removed))
    }

    /// Marks the current dirty local text as in flight to `owo-calcd` if no RPC is already pending.
    pub fn begin_in_flight_edit(&mut self) -> Option<PendingCalcEdit> {
        if self.stale || !self.dirty || self.in_flight_edit.is_some() {
            return None;
        }
        let pending = PendingCalcEdit {
            client_edit_seq: self.client_edit_seq,
            base_tab_rev: self.authoritative_tab_rev,
            submitted_text: self.text.clone(),
        };
        self.in_flight_edit = Some(pending.clone());
        Some(pending)
    }

    /// Clears a matching in-flight edit record after an RPC rejection, timeout, or transport drop.
    pub fn clear_in_flight_edit(&mut self, client_edit_seq: u64) {
        if self
            .in_flight_edit
            .as_ref()
            .is_some_and(|p| p.client_edit_seq == client_edit_seq)
        {
            self.in_flight_edit = None;
        }
    }

    /// Reconciles an authoritative `calc.tab_edit` acknowledgement against local optimistic edits
    /// **without ever clobbering `(caret_line, caret_col)`, `selection_anchor`, or `scroll_top_line`**.
    ///
    /// Returns `true` when `tab_rev >= authoritative_tab_rev` (fresh ack), `false` if stale.
    pub fn reconcile_tab_edit_ack(
        &mut self,
        ack_client_edit_seq: u64,
        tab_rev: u64,
        eval_rev: u64,
    ) -> bool {
        if tab_rev < self.authoritative_tab_rev {
            return false;
        }
        self.authoritative_tab_rev = tab_rev;
        self.authoritative_eval_rev = eval_rev;
        if self
            .in_flight_edit
            .as_ref()
            .is_some_and(|p| p.client_edit_seq <= ack_client_edit_seq)
        {
            self.in_flight_edit = None;
        }
        if ack_client_edit_seq >= self.client_edit_seq {
            self.dirty = false;
        }
        true
    }

    /// Reconciles an authoritative `calc.tab_get` snapshot (`source_text`, `tab_rev`, `eval_rev`)
    /// from `owo-calcd` while preserving `(caret_line, caret_col)` and `scroll_top_line`.
    ///
    /// - When `force_replace` is `true` (tab switch, initial hydrate, or post-disconnect/conflict
    ///   resync), replaces local text cleanly even if the target tab has a smaller `tab_rev`.
    /// - When an interleaved `tab_get` echoes our in-flight edit (`tab_rev == base + 1` and
    ///   `normalized == pending.submitted_text`) while newer local keystrokes exist, advances
    ///   `authoritative_tab_rev` and clears `in_flight_edit` WITHOUT dropping those keystrokes!
    /// - Echoes matching `self.text` advance revision metadata without touching caret or scroll.
    pub fn reconcile_tab_get(
        &mut self,
        source_text: &str,
        tab_rev: u64,
        eval_rev: u64,
        force_replace: bool,
    ) -> ReconcileOutcome {
        let normalized = clamp_authoritative_source(source_text);

        if !force_replace {
            if tab_rev < self.authoritative_tab_rev {
                return ReconcileOutcome::SkippedStale;
            }
            // Interleaved tab_get echo of our own in-flight edit while user typed newer keystrokes:
            // treat as an ack for `pending.client_edit_seq` without discarding newer local edits.
            if let Some(pending) = self.in_flight_edit.as_ref() {
                if tab_rev == pending.base_tab_rev.saturating_add(1)
                    && normalized == pending.submitted_text
                {
                    let ack_seq = pending.client_edit_seq;
                    self.authoritative_tab_rev = tab_rev;
                    self.authoritative_eval_rev = eval_rev;
                    self.in_flight_edit = None;
                    if ack_seq >= self.client_edit_seq {
                        self.dirty = false;
                        return ReconcileOutcome::Applied;
                    }
                    return ReconcileOutcome::MatchedInFlight;
                }
            }
            if (self.dirty || self.in_flight_edit.is_some())
                && tab_rev == self.authoritative_tab_rev
            {
                return ReconcileOutcome::SkippedStale;
            }
        }

        let unchanged = normalized == self.text;
        self.authoritative_tab_rev = tab_rev;
        self.authoritative_eval_rev = eval_rev;

        if unchanged {
            if force_replace || self.in_flight_edit.is_none() {
                self.dirty = false;
                if force_replace {
                    self.in_flight_edit = None;
                }
            }
            return ReconcileOutcome::Applied;
        }

        // Preserve caret & scroll cleanly inside the new document bounds (never jump to EOF).
        let saved_line = self.caret_line;
        let saved_col = self.caret_col;
        let saved_scroll = self.scroll_top_line;
        self.text = normalized;
        self.line_starts = build_line_starts(&self.text);
        self.dirty = false;
        self.in_flight_edit = None;
        self.selection_anchor = None;
        self.preferred_col = None;

        let max_line = self.line_count().saturating_sub(1);
        self.caret_line = saved_line.min(max_line);
        self.caret_col = saved_col.min(self.line_char_len(self.caret_line));
        self.scroll_top_line = saved_scroll.min(self.max_scroll_top());
        ReconcileOutcome::Applied
    }

    fn update_anchor_for_move(&mut self, extend_selection: bool) {
        if extend_selection {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some((self.caret_line, self.caret_col));
            }
        } else {
            self.selection_anchor = None;
        }
    }

    fn commit_local_buffer(&mut self, next_text: String, next_caret_byte: usize) {
        self.text = next_text;
        self.line_starts = build_line_starts(&self.text);
        let (line, col) = self.line_col_for_byte(next_caret_byte);
        self.caret_line = line;
        self.caret_col = col;
        self.selection_anchor = None;
        self.preferred_col = None;
        self.client_edit_seq = self.client_edit_seq.saturating_add(1);
        self.dirty = true;
        self.ensure_caret_visible();
    }
}

/// Live state for one `SessionKind::Calc` workbook projected in `owo-mux`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalcViewState {
    pub wb_id: String,
    pub workbook_title: String,
    pub active_tab_id: String,
    pub active_tab_title: String,
    pub workbook_rev: u64,
    pub active_kpi: Option<String>,
    pub error_count: u64,
    pub editor: CalcEditorState,
    pub eval_lines: BTreeMap<usize, CalcLineResult>,
    pub content_trust: Option<String>,
    pub stale: bool,
    pub offline_banner_message: Option<String>,
    pub launch_error: Option<String>,
    pub hydrated: bool,
    needs_force_resync: bool,
}

impl Default for CalcViewState {
    fn default() -> Self {
        Self::new(DEFAULT_CALC_WB_ID)
    }
}

impl CalcViewState {
    #[must_use]
    pub fn new(wb_id: impl Into<String>) -> Self {
        let id = wb_id.into();
        let clean_id = sanitize_calc_single_line(&id);
        let clean_id = if clean_id.is_empty() {
            DEFAULT_CALC_WB_ID.to_owned()
        } else {
            clean_id
        };
        Self {
            workbook_title: clean_id.clone(),
            wb_id: clean_id,
            active_tab_id: DEFAULT_CALC_TAB_ID.to_owned(),
            active_tab_title: DEFAULT_CALC_TAB_ID.to_owned(),
            workbook_rev: 0,
            active_kpi: None,
            error_count: 0,
            editor: CalcEditorState::new(),
            eval_lines: BTreeMap::new(),
            content_trust: None,
            stale: false,
            offline_banner_message: None,
            launch_error: None,
            hydrated: false,
            needs_force_resync: false,
        }
    }

    /// Canonical left-rail session ID (`"calc:<wb_id>"`).
    #[must_use]
    pub fn session_id(&self) -> String {
        format!("{CALC_SESSION_ID_PREFIX}{}", self.wb_id)
    }

    /// Requests a force-resync on the next authoritative `calc.tab_get` (used after disconnect,
    /// timeout, or CAS conflict).
    pub fn mark_needs_force_resync(&mut self) {
        self.needs_force_resync = true;
    }

    /// Marks cached state stale (`owod` disconnected) or clears staleness on reconnect.
    pub fn set_stale(&mut self, stale: bool, reason: Option<String>) {
        self.stale = stale;
        if stale {
            if self.editor.is_dirty() || self.editor.in_flight_edit().is_some() {
                self.needs_force_resync = true;
            }
            self.editor.set_stale(true);
            let clean = reason
                .as_deref()
                .map(sanitize_calc_single_line)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_OFFLINE_BANNER_MSG.to_owned());
            self.offline_banner_message = Some(clean);
        } else {
            self.offline_banner_message = None;
            if self.launch_error.is_none() {
                self.editor.set_stale(false);
            }
        }
    }

    /// Records or clears a daemon launch failure (drives Left Rail `SessionStatus::Error` red pip
    /// and makes the editor fail closed while failed).
    pub fn set_launch_error(&mut self, err: Option<String>) {
        self.launch_error = err
            .as_deref()
            .map(sanitize_calc_single_line)
            .filter(|s| !s.is_empty());
        if self.launch_error.is_some() {
            self.editor.set_stale(true);
        } else if !self.stale {
            self.editor.set_stale(false);
        }
    }

    /// Applies a bounded `calc.status` `StateTable` payload.
    ///
    /// Returns `true` when `owo-mux` should fetch authoritative tab source & evaluated lines
    /// via `calc.tab_get` (first hydrate, tab switch, post-disconnect resync, or external
    /// `tab_rev`/`eval_rev` advance). Suppresses redundant `TabGet` when `tab_rev` matches
    /// our own in-flight `calc.tab_edit`.
    pub fn apply_status_payload(&mut self, payload: &Map<String, Value>) -> bool {
        self.set_launch_error(None);
        let prev_tab_id = self.active_tab_id.clone();

        if let Some(wb_id) = non_empty_str(payload, "active_wb_id")
            .or_else(|| non_empty_str(payload, "wb_id"))
        {
            self.wb_id = sanitize_calc_single_line(wb_id);
        }
        if let Some(title) = non_empty_str(payload, "active_wb_title")
            .or_else(|| non_empty_str(payload, "title"))
        {
            self.workbook_title = sanitize_calc_single_line(title);
        } else if self.workbook_title.is_empty() {
            self.workbook_title = self.wb_id.clone();
        }
        if let Some(tab_id) = non_empty_str(payload, "active_tab_id") {
            self.active_tab_id = sanitize_calc_single_line(tab_id);
        }
        if let Some(tab_title) = non_empty_str(payload, "active_tab_title") {
            self.active_tab_title = sanitize_calc_single_line(tab_title);
        }
        if let Some(wb_rev) = payload.get("workbook_rev").and_then(Value::as_u64) {
            self.workbook_rev = wb_rev;
        }
        if let Some(err_count) = payload.get("error_count").and_then(Value::as_u64) {
            self.error_count = err_count;
        }
        if let Some(kpi_val) = payload.get("active_kpi") {
            self.active_kpi = kpi_val
                .as_str()
                .map(sanitize_calc_single_line)
                .filter(|s| !s.is_empty());
        }

        let incoming_tab_rev = payload.get("tab_rev").and_then(Value::as_u64).unwrap_or(0);
        let incoming_eval_rev = payload.get("eval_rev").and_then(Value::as_u64).unwrap_or(0);
        let has_open_wb = payload
            .get("active_wb_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_open_wb {
            return false;
        }

        let tab_changed = self.active_tab_id != prev_tab_id;
        if tab_changed {
            self.needs_force_resync = true;
        }

        // Suppress redundant `calc.tab_get` when `owo-calcd` broadcasts `calc.status` immediately
        // before replying to our own in-flight `calc.tab_edit` on the same tab.
        let expected_from_in_flight = !tab_changed
            && !self.needs_force_resync
            && self.hydrated
            && self
                .editor
                .in_flight_edit()
                .is_some_and(|p| incoming_tab_rev == p.base_tab_rev.saturating_add(1));
        if expected_from_in_flight {
            return false;
        }

        !self.hydrated
            || tab_changed
            || self.needs_force_resync
            || incoming_tab_rev > self.editor.authoritative_tab_rev()
            || incoming_eval_rev > self.editor.authoritative_eval_rev()
    }

    /// Applies an authoritative `calc.workbook_open` reply.
    pub fn apply_workbook_open_payload(&mut self, payload: &Map<String, Value>) {
        self.set_launch_error(None);
        let prev_tab = self.active_tab_id.clone();
        if let Some(wb_id) = non_empty_str(payload, "wb_id") {
            self.wb_id = sanitize_calc_single_line(wb_id);
        }
        if let Some(title) = non_empty_str(payload, "title") {
            self.workbook_title = sanitize_calc_single_line(title);
        }
        if let Some(tab_id) = non_empty_str(payload, "active_tab_id") {
            self.active_tab_id = sanitize_calc_single_line(tab_id);
        }
        if let Some(tab_title) = non_empty_str(payload, "active_tab_title") {
            self.active_tab_title = sanitize_calc_single_line(tab_title);
        }
        if let Some(wb_rev) = payload.get("workbook_rev").and_then(Value::as_u64) {
            self.workbook_rev = wb_rev;
        }
        if self.active_tab_id != prev_tab || !self.hydrated {
            self.needs_force_resync = true;
        }
    }

    /// Applies an authoritative `calc.tab_get` reply cleanly without clobbering caret or scroll.
    ///
    /// Returns `true` when newer local optimistic edits remain dirty after matching an in-flight
    /// echo and should be flushed immediately.
    pub fn apply_tab_get_payload(&mut self, payload: &Map<String, Value>) -> bool {
        self.set_launch_error(None);
        let incoming_tab_id = non_empty_str(payload, "tab_id")
            .map(sanitize_calc_single_line)
            .filter(|s| !s.is_empty());
        let was_hydrated = self.hydrated;
        let tab_changed = incoming_tab_id
            .as_deref()
            .is_some_and(|id| id != self.active_tab_id);
        let tab_rev = payload
            .get("tab_rev")
            .and_then(Value::as_u64)
            .unwrap_or(self.editor.authoritative_tab_rev());
        let eval_rev = payload
            .get("eval_rev")
            .and_then(Value::as_u64)
            .unwrap_or(self.editor.authoritative_eval_rev());
        let force_replace = tab_changed || self.needs_force_resync || !self.hydrated;

        let outcome = if let Some(source) = payload.get("source_text").and_then(Value::as_str) {
            self.editor
                .reconcile_tab_get(source, tab_rev, eval_rev, force_replace)
        } else if force_replace || tab_rev >= self.editor.authoritative_tab_rev() {
            ReconcileOutcome::Applied
        } else {
            ReconcileOutcome::SkippedStale
        };

        if outcome == ReconcileOutcome::SkippedStale {
            return false;
        }

        // On first hydrate of a `mathmd/1` sheet with YAML frontmatter, place the initial caret
        // right after the closing `---` fence so immediate typing writes into the sheet body
        // instead of corrupting the frontmatter header. Subsequent reconciliations preserve caret.
        if !was_hydrated && self.editor.caret() == (0, 0) {
            if let Some((line, col)) = first_body_caret_after_frontmatter(&self.editor) {
                self.editor.set_caret(line, col, false);
            }
        }

        if let Some(wb_id) = non_empty_str(payload, "wb_id") {
            self.wb_id = sanitize_calc_single_line(wb_id);
        }
        if let Some(tab_id) = incoming_tab_id {
            self.active_tab_id = tab_id;
        }
        if let Some(title) = non_empty_str(payload, "title") {
            self.active_tab_title = sanitize_calc_single_line(title);
        }
        if let Some(wb_rev) = payload.get("workbook_rev").and_then(Value::as_u64) {
            self.workbook_rev = wb_rev;
        }
        self.apply_eval_fields(payload);
        if let Some(trust) = non_empty_str(payload, "content_trust") {
            self.content_trust = Some(sanitize_calc_single_line(trust));
        }
        self.hydrated = true;
        self.needs_force_resync = false;
        outcome == ReconcileOutcome::MatchedInFlight && self.editor.is_dirty()
    }

    /// Applies an authoritative `calc.tab_edit` acknowledgement without clobbering caret or scroll.
    pub fn apply_tab_edit_ack(&mut self, client_edit_seq: u64, payload: &Map<String, Value>) {
        self.set_launch_error(None);
        let incoming_tab_id = non_empty_str(payload, "tab_id").map(sanitize_calc_single_line);
        if incoming_tab_id
            .as_deref()
            .is_some_and(|id| id != self.active_tab_id)
        {
            self.editor.clear_in_flight_edit(client_edit_seq);
            return;
        }
        let tab_rev = payload
            .get("tab_rev")
            .and_then(Value::as_u64)
            .unwrap_or(self.editor.authoritative_tab_rev());
        let eval_rev = payload
            .get("eval_rev")
            .and_then(Value::as_u64)
            .unwrap_or(self.editor.authoritative_eval_rev());
        if !self
            .editor
            .reconcile_tab_edit_ack(client_edit_seq, tab_rev, eval_rev)
        {
            return;
        }
        if let Some(wb_rev) = payload.get("workbook_rev").and_then(Value::as_u64) {
            self.workbook_rev = wb_rev;
        }
        self.apply_eval_fields(payload);
        self.hydrated = true;
        self.needs_force_resync = false;
    }

    /// O(log n) lookup of the authoritative result entry for 1-based `line_no`, if any.
    #[must_use]
    pub fn eval_for_line(&self, line_no: usize) -> Option<&CalcLineResult> {
        self.eval_lines.get(&line_no)
    }

    fn apply_eval_fields(&mut self, payload: &Map<String, Value>) {
        if let Some(lines) = payload.get("lines").and_then(Value::as_array) {
            self.eval_lines.clear();
            for item in lines.iter().take(CALC_MAX_TAB_LINES) {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(line) = obj
                    .get("line")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .filter(|&n| (1..=CALC_MAX_TAB_LINES).contains(&n))
                else {
                    continue;
                };
                let value = obj
                    .get("value")
                    .and_then(Value::as_str)
                    .map(sanitize_calc_single_line)
                    .filter(|s| !s.is_empty());
                let error = obj
                    .get("error")
                    .and_then(Value::as_str)
                    .map(sanitize_calc_single_line)
                    .filter(|s| !s.is_empty());
                self.eval_lines
                    .insert(line, CalcLineResult { line, value, error });
            }
        }
        if let Some(kpi_val) = payload.get("kpi") {
            self.active_kpi = kpi_val
                .as_str()
                .map(sanitize_calc_single_line)
                .filter(|s| !s.is_empty());
        }
        if let Some(err_count) = payload.get("error_count").and_then(Value::as_u64) {
            self.error_count = err_count;
        }
    }
}

/// Extracts a valid Calc workbook ID from a `calc.*` `StateTable` key and optional payload.
///
/// Returns `None` when `owo-calcd` is online with zero open workbooks (`active_wb_id: null`)
/// so `SurfaceRegistry` never spawns a phantom `calc:scratch` tile before `calc.workbook_open`.
#[must_use]
pub fn extract_calc_wb_id(key: &str, payload: Option<&Map<String, Value>>) -> Option<String> {
    if let Some(p) = payload {
        if let Some(id) = non_empty_str(p, "active_wb_id")
            .or_else(|| non_empty_str(p, "wb_id"))
            .or_else(|| non_empty_str(p, "id"))
        {
            let clean = sanitize_calc_single_line(id);
            if !clean.is_empty() && clean.len() <= 64 {
                return Some(clean);
            }
        }
        if matches!(p.get("active_wb_id"), Some(Value::Null)) {
            return None;
        }
    }
    let trimmed = key.trim();
    if let Some(rest) = trimmed.strip_prefix("calc.status.") {
        let clean = sanitize_calc_single_line(rest);
        if !clean.is_empty() && clean.len() <= 64 {
            return Some(clean);
        }
    }
    None
}

/// Computes the split-gutter geometry inside `pane` so rendering and mouse hit-testing stay aligned.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalcPaneGeometry {
    pub main_rect: Rect,
    pub banner_rect: Option<Rect>,
    pub line_num_rect: Rect,
    pub editor_rect: Rect,
    pub gutter_rect: Rect,
    pub strip_rect: Rect,
    pub visible_lines: usize,
}

#[must_use]
pub fn compute_calc_pane_geometry(pane: Rect, show_banner: bool) -> CalcPaneGeometry {
    let main_rect = main_frame_rect(pane);
    let strip_rect = telemetry_frame_rect(pane);
    let (banner_rect, body_rect) = if show_banner && main_rect.height > CALC_OFFLINE_BANNER_H + 32.0
    {
        (
            Some(Rect::new(
                main_rect.x + 1.0,
                main_rect.y + 1.0,
                (main_rect.width - 2.0).max(0.0),
                CALC_OFFLINE_BANNER_H,
            )),
            Rect::new(
                main_rect.x + 1.0,
                main_rect.y + 1.0 + CALC_OFFLINE_BANNER_H,
                (main_rect.width - 2.0).max(0.0),
                (main_rect.height - 2.0 - CALC_OFFLINE_BANNER_H).max(0.0),
            ),
        )
    } else {
        (
            None,
            Rect::new(
                main_rect.x + 1.0,
                main_rect.y + 1.0,
                (main_rect.width - 2.0).max(0.0),
                (main_rect.height - 2.0).max(0.0),
            ),
        )
    };

    let line_num_w = CALC_LINE_NUM_GUTTER_W.min((body_rect.width * 0.2).max(0.0));
    let remaining_w = (body_rect.width - line_num_w - 1.0).max(0.0);
    let editor_w = (remaining_w * 0.62).floor();
    let gutter_w = (remaining_w - editor_w).max(0.0);

    let line_num_rect = Rect::new(body_rect.x, body_rect.y, line_num_w, body_rect.height);
    let editor_rect = Rect::new(
        body_rect.x + line_num_w,
        body_rect.y,
        editor_w,
        body_rect.height,
    );
    let gutter_rect = Rect::new(
        editor_rect.right() + 1.0,
        body_rect.y,
        gutter_w,
        body_rect.height,
    );
    let pad_y = 8.0;
    let usable_h = (body_rect.height - pad_y * 2.0).max(CALC_EDITOR_LINE_HEIGHT);
    let visible_lines = ((usable_h / CALC_EDITOR_LINE_HEIGHT).floor() as usize).max(1);

    CalcPaneGeometry {
        main_rect,
        banner_rect,
        line_num_rect,
        editor_rect,
        gutter_rect,
        strip_rect,
        visible_lines,
    }
}

/// Maps a logical click `(x, y)` inside the Calc pane to a 0-indexed `(line, col)` caret position.
#[must_use]
pub fn calc_hit_point_to_caret(
    pane: Rect,
    view: &CalcViewState,
    x: f64,
    y: f64,
) -> Option<(usize, usize)> {
    if !rect_is_finite(pane) || !x.is_finite() || !y.is_finite() {
        return None;
    }
    let show_banner = view.stale || view.launch_error.is_some();
    let geom = compute_calc_pane_geometry(pane, show_banner);
    if !rect_contains(geom.editor_rect, x, y) {
        return None;
    }
    let rel_y = (y - (geom.editor_rect.y + 8.0)).max(0.0);
    let row_in_view = (rel_y / CALC_EDITOR_LINE_HEIGHT).floor() as usize;
    let line = view
        .editor
        .scroll_top_line()
        .saturating_add(row_in_view)
        .min(view.editor.line_count().saturating_sub(1));
    let rel_x = (x - (geom.editor_rect.x + 10.0)).max(0.0);
    let col = (rel_x / f64::from(CALC_EDITOR_CELL_ADVANCE)).round() as usize;
    Some((line, col.min(view.editor.line_char_len(line))))
}

/// Appends the native Metal `SessionKind::Calc` split-gutter scene:
/// - **ZERO** horizontal center tab bar (`0` `calc_center_tab_*` quads/rects).
/// - Left expression pane + right result gutter rendered via [`SceneText::cell_grid`]
///   (`0xProto` ligatures `->`, `!=`, `<=`, `>=` enabled natively by `raster.rs`).
/// - [`UnderlineStyle::Curly`] on lines carrying authoritative `owo-calcd` errors.
/// - WCAG 2.1 AA `>= 4.5:1` contrast enforced on every text color via [`resolve_calc_palette`].
/// - Explicit offline banner (`calc_offline_banner`) when `stale == true` or daemon launch failed.
pub fn append_calc_center_scene(
    pane: Rect,
    view: Option<&CalcViewState>,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    if !rect_is_finite(pane) || pane.width <= 0.0 || pane.height <= 0.0 {
        return;
    }
    let show_banner = view.is_some_and(|v| v.stale || v.launch_error.is_some());
    let geom = compute_calc_pane_geometry(pane, show_banner);
    let pal = resolve_calc_palette(theme);

    if !rect_is_finite(geom.main_rect)
        || geom.main_rect.width <= 0.0
        || geom.main_rect.height <= 0.0
    {
        return;
    }

    hit_rects.push(LayoutRect {
        id: "calc_viewport".to_owned(),
        kind: Some("viewport".to_owned()),
        x: geom.main_rect.x,
        y: geom.main_rect.y,
        width: geom.main_rect.width,
        height: geom.main_rect.height,
        extra: Default::default(),
    });
    hit_rects.push(LayoutRect {
        id: "calc_editor_viewport".to_owned(),
        kind: Some("viewport".to_owned()),
        x: geom.editor_rect.x,
        y: geom.editor_rect.y,
        width: geom.editor_rect.width,
        height: geom.editor_rect.height,
        extra: Default::default(),
    });
    hit_rects.push(LayoutRect {
        id: "calc_result_gutter".to_owned(),
        kind: Some("panel".to_owned()),
        x: geom.gutter_rect.x,
        y: geom.gutter_rect.y,
        width: geom.gutter_rect.width,
        height: geom.gutter_rect.height,
        extra: Default::default(),
    });

    // Main outer frame + split-gutter backgrounds.
    scene.push_quad(
        SceneQuad::new(
            "calc_viewport_bg",
            "panel",
            geom.main_rect.x,
            geom.main_rect.y,
            geom.main_rect.width,
            geom.main_rect.height,
            pal.editor_bg,
        )
        .with_border(pal.border, theme.tokens.border_px.max(1.0))
        .with_z_layer(Z_PANEL),
    );
    scene.push_quad(
        SceneQuad::new(
            "calc_result_gutter_bg",
            "panel",
            geom.gutter_rect.x,
            geom.gutter_rect.y,
            geom.gutter_rect.width,
            geom.gutter_rect.height,
            pal.gutter_bg,
        )
        .with_z_layer(Z_PANEL),
    );
    scene.push_quad(
        SceneQuad::new(
            "calc_gutter_divider",
            "divider",
            geom.editor_rect.right(),
            geom.editor_rect.y,
            1.0,
            geom.editor_rect.height,
            pal.border,
        )
        .with_z_layer(Z_PANEL),
    );

    // Optional fail-closed offline / daemon-error banner.
    if let (Some(banner_rect), Some(v)) = (geom.banner_rect, view) {
        let banner_text = if let Some(ref err) = v.launch_error {
            format!("DAEMON ERROR — {err} (Cmd+N x2 to retry)")
        } else {
            v.offline_banner_message
                .clone()
                .unwrap_or_else(|| DEFAULT_OFFLINE_BANNER_MSG.to_owned())
        };
        hit_rects.push(LayoutRect {
            id: "calc_offline_banner".to_owned(),
            kind: Some("banner".to_owned()),
            x: banner_rect.x,
            y: banner_rect.y,
            width: banner_rect.width,
            height: banner_rect.height,
            extra: Default::default(),
        });
        scene.push_quad(
            SceneQuad::new(
                "calc_offline_banner_bg",
                "banner",
                banner_rect.x,
                banner_rect.y,
                banner_rect.width,
                banner_rect.height,
                pal.banner_bg,
            )
            .with_border(pal.border, 1.0)
            .with_z_layer(Z_PANEL + 1),
        );
        scene.push_text(
            SceneText::new(
                "calc_offline_banner_text",
                Rect::new(
                    banner_rect.x + 10.0,
                    banner_rect.y + 4.0,
                    (banner_rect.width - 20.0).max(0.0),
                    (banner_rect.height - 8.0).max(0.0),
                ),
                banner_text,
                11.0,
                true,
                pal.banner_fg,
                TextAlign::Left,
            )
            .with_z_layer(Z_PANEL + 1),
        );
    }

    if let Some(v) = view {
        let total_lines = v.editor.line_count();
        let top = v
            .editor
            .scroll_top_line()
            .min(total_lines.saturating_sub(1));
        let end = top.saturating_add(geom.visible_lines).min(total_lines);
        let base_y = geom.editor_rect.y + 8.0;
        let text_pad_x = 10.0;
        let expr_x = geom.editor_rect.x + text_pad_x;
        let expr_w = (geom.editor_rect.width - text_pad_x * 2.0).max(0.0);
        let result_x = geom.gutter_rect.x + 10.0;
        let result_w = (geom.gutter_rect.width - 20.0).max(0.0);
        let base_cell_style = CellGridStyle::new(CALC_EDITOR_CELL_ADVANCE);
        let selection_range = v.editor.selection_line_col_range();

        for (vis_idx, line_idx) in (top..end).enumerate() {
            let row_y = base_y + (vis_idx as f64) * CALC_EDITOR_LINE_HEIGHT;
            let line_no = line_idx + 1;
            let line_text = v.editor.line_str(line_idx);
            let eval_entry = v.eval_for_line(line_no);
            let has_error = eval_entry.and_then(|e| e.error.as_deref()).is_some();

            if line_idx == v.editor.caret_line() {
                scene.push_quad(
                    SceneQuad::new(
                        "calc_active_line_bg",
                        "highlight",
                        geom.line_num_rect.x,
                        row_y,
                        geom.line_num_rect.width + geom.editor_rect.width,
                        CALC_EDITOR_LINE_HEIGHT,
                        pal.active_line_bg,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }

            // Paint selection highlight quad when this line intersects an active selection.
            if let Some(((sl, sc), (el, ec))) = selection_range {
                if line_idx >= sl && line_idx <= el && expr_w > 0.0 {
                    let line_chars = line_text.chars().count();
                    let col_start = if line_idx == sl { sc } else { 0 };
                    let col_end = if line_idx == el {
                        ec
                    } else {
                        line_chars.saturating_add(1)
                    };
                    if col_end > col_start {
                        let sel_x = expr_x + (col_start as f64) * f64::from(CALC_EDITOR_CELL_ADVANCE);
                        let raw_w =
                            ((col_end - col_start) as f64) * f64::from(CALC_EDITOR_CELL_ADVANCE);
                        let max_w = (geom.editor_rect.right() - sel_x).max(0.0);
                        let sel_w = raw_w.min(max_w);
                        if sel_w > 0.0 {
                            scene.push_quad(
                                SceneQuad::new(
                                    format!("calc_selection_{line_no}"),
                                    "selection",
                                    sel_x,
                                    row_y + 1.0,
                                    sel_w,
                                    CALC_EDITOR_LINE_HEIGHT - 2.0,
                                    pal.selection_bg,
                                )
                                .with_z_layer(Z_PANEL),
                            );
                        }
                    }
                }
            }

            // Line number column.
            scene.push_text(
                SceneText::new(
                    format!("calc_linenum_{line_no}"),
                    Rect::new(
                        geom.line_num_rect.x + 4.0,
                        row_y + 2.0,
                        (geom.line_num_rect.width - 10.0).max(0.0),
                        CALC_EDITOR_LINE_HEIGHT - 4.0,
                    ),
                    line_no.to_string(),
                    11.0,
                    false,
                    pal.line_num_fg,
                    TextAlign::Right,
                )
                .with_z_layer(Z_PANEL + 1),
            );

            // Expression line rendered via `SceneText::cell_grid` (`0xProto` ligatures enabled).
            if !line_text.is_empty() && expr_w > 0.0 {
                let style = if has_error {
                    base_cell_style
                        .with_underline_style(UnderlineStyle::Curly)
                        .with_underline_color(Some(pal.error_fg))
                } else {
                    base_cell_style
                };
                scene.push_text(
                    SceneText::cell_grid(
                        format!("calc_line_{line_no}"),
                        Rect::new(expr_x, row_y + 2.0, expr_w, CALC_EDITOR_LINE_HEIGHT - 4.0),
                        line_text,
                        CALC_EDITOR_FONT_SIZE,
                        false,
                        pal.editor_fg,
                        style,
                    )
                    .with_z_layer(Z_PANEL + 1),
                );
            }

            // Authoritative `owo-calcd` result or error in right gutter (`SceneText::cell_grid`).
            if let Some(entry) = eval_entry {
                if let Some(ref val) = entry.value {
                    if result_w > 0.0 {
                        scene.push_text(
                            SceneText::cell_grid(
                                format!("calc_result_{line_no}"),
                                Rect::new(
                                    result_x,
                                    row_y + 2.0,
                                    result_w,
                                    CALC_EDITOR_LINE_HEIGHT - 4.0,
                                ),
                                val,
                                CALC_EDITOR_FONT_SIZE,
                                true,
                                pal.result_fg,
                                base_cell_style,
                            )
                            .with_z_layer(Z_PANEL + 1),
                        );
                    }
                } else if let Some(ref err_msg) = entry.error {
                    if result_w > 0.0 {
                        let err_style = base_cell_style
                            .with_underline_style(UnderlineStyle::Curly)
                            .with_underline_color(Some(pal.error_gutter_fg));
                        scene.push_text(
                            SceneText::cell_grid(
                                format!("calc_error_{line_no}"),
                                Rect::new(
                                    result_x,
                                    row_y + 2.0,
                                    result_w,
                                    CALC_EDITOR_LINE_HEIGHT - 4.0,
                                ),
                                format!("! {err_msg}"),
                                CALC_EDITOR_FONT_SIZE,
                                false,
                                pal.error_gutter_fg,
                                err_style,
                            )
                            .with_z_layer(Z_PANEL + 1),
                        );
                    }
                }
            }
        }

        // Caret quad when caret line lies inside the visible window and surface is writable.
        if v.editor.caret_line() >= top
            && v.editor.caret_line() < end
            && !v.stale
            && v.launch_error.is_none()
        {
            let vis_row = v.editor.caret_line() - top;
            let caret_x =
                expr_x + (v.editor.caret_col() as f64) * f64::from(CALC_EDITOR_CELL_ADVANCE);
            let caret_y = base_y + (vis_row as f64) * CALC_EDITOR_LINE_HEIGHT + 3.0;
            if caret_x < geom.editor_rect.right() - 2.0 {
                scene.push_quad(
                    SceneQuad::new(
                        "calc_editor_caret",
                        "caret",
                        caret_x,
                        caret_y,
                        2.0,
                        CALC_EDITOR_LINE_HEIGHT - 6.0,
                        pal.caret_fg,
                    )
                    .with_z_layer(Z_PANEL + 2),
                );
            }
        }

        // Scrollbar when document exceeds visible lines.
        if total_lines > geom.visible_lines {
            let _ = push_pixel_scrollbar(
                scene,
                "calc_editor_scrollbar",
                PixelScrollbarParams {
                    track_rect: Rect::new(
                        geom.gutter_rect.x,
                        geom.gutter_rect.y + 4.0,
                        (geom.gutter_rect.width - 2.0).max(0.0),
                        (geom.gutter_rect.height - 8.0).max(0.0),
                    ),
                    total: total_lines as f64,
                    visible: geom.visible_lines as f64,
                    offset: top as f64,
                    border: pal.border,
                    thumb: pal.caret_fg,
                    is_pixel: theme.is_pixel(),
                    z_layer: Z_PANEL + 2,
                },
            );
        }
    } else {
        scene.push_text(
            SceneText::new(
                "calc_waiting_placeholder",
                geom.editor_rect,
                "Waiting for owo-calcd...",
                13.0,
                false,
                pal.line_num_fg,
                TextAlign::Center,
            )
            .with_z_layer(Z_PANEL + 1),
        );
    }

    // Bottom 30px status strip.
    if geom.strip_rect.width > 0.0 && geom.strip_rect.height > 0.0 {
        hit_rects.push(LayoutRect {
            id: "calc_status_strip".to_owned(),
            kind: Some("telemetry".to_owned()),
            x: geom.strip_rect.x,
            y: geom.strip_rect.y,
            width: geom.strip_rect.width,
            height: geom.strip_rect.height,
            extra: Default::default(),
        });
        scene.push_quad(
            SceneQuad::new(
                "calc_status_strip_bg",
                "panel",
                geom.strip_rect.x,
                geom.strip_rect.y,
                geom.strip_rect.width,
                geom.strip_rect.height,
                pal.strip_bg,
            )
            .with_border(pal.border, 1.0)
            .with_z_layer(Z_PANEL),
        );

        let (left_label, meta_label, err_badge, kpi_label) = if let Some(v) = view {
            let status_tag = if v.stale {
                "OFFLINE"
            } else if v.launch_error.is_some() {
                "ERROR"
            } else if v.editor.is_dirty() {
                "SYNCING"
            } else {
                "CALC"
            };
            let left = format!("{status_tag} · {} / {}", v.workbook_title, v.active_tab_title);
            let meta = format!(
                "rev {} · Ln {}, Col {}",
                v.editor.authoritative_tab_rev(),
                v.editor.caret_line() + 1,
                v.editor.caret_col() + 1,
            );
            let errs = (v.error_count > 0).then(|| format!("{} err", v.error_count));
            let kpi = v
                .active_kpi
                .as_deref()
                .map(|k| format!("= {k}"))
                .unwrap_or_default();
            (left, meta, errs, kpi)
        } else {
            (
                "CALC · offline".to_owned(),
                String::new(),
                None,
                String::new(),
            )
        };

        scene.push_text(
            SceneText::new(
                "calc_status_left",
                Rect::new(
                    geom.strip_rect.x + 10.0,
                    geom.strip_rect.y,
                    (geom.strip_rect.width * 0.34).max(0.0),
                    geom.strip_rect.height,
                ),
                left_label,
                11.0,
                true,
                pal.strip_fg,
                TextAlign::Left,
            )
            .with_z_layer(Z_PANEL + 1),
        );

        if !meta_label.is_empty() {
            scene.push_text(
                SceneText::new(
                    "calc_status_meta",
                    Rect::new(
                        geom.strip_rect.x + geom.strip_rect.width * 0.36,
                        geom.strip_rect.y,
                        (geom.strip_rect.width * 0.28).max(0.0),
                        geom.strip_rect.height,
                    ),
                    meta_label,
                    11.0,
                    false,
                    pal.strip_muted_fg,
                    TextAlign::Left,
                )
                .with_z_layer(Z_PANEL + 1),
            );
        }

        if let Some(badge) = err_badge {
            scene.push_text(
                SceneText::new(
                    "calc_status_errors",
                    Rect::new(
                        geom.strip_rect.x + geom.strip_rect.width * 0.66,
                        geom.strip_rect.y,
                        84.0_f64.min((geom.strip_rect.width * 0.16).max(0.0)),
                        geom.strip_rect.height,
                    ),
                    badge,
                    11.0,
                    true,
                    pal.warn_fg,
                    TextAlign::Left,
                )
                .with_z_layer(Z_PANEL + 1),
            );
        }

        if !kpi_label.is_empty() {
            scene.push_text(
                SceneText::new(
                    "calc_status_kpi",
                    Rect::new(
                        geom.strip_rect.x + geom.strip_rect.width * 0.72,
                        geom.strip_rect.y,
                        (geom.strip_rect.width * 0.28 - 10.0).max(0.0),
                        geom.strip_rect.height,
                    ),
                    kpi_label,
                    11.0,
                    true,
                    pal.strip_kpi_fg,
                    TextAlign::Right,
                )
                .with_z_layer(Z_PANEL + 1),
            );
        }
    }
}

/// Returns the first body `(line, col)` immediately after a closed leading `---` YAML
/// frontmatter block, or `None` when the tab does not begin with a closed frontmatter block.
fn first_body_caret_after_frontmatter(editor: &CalcEditorState) -> Option<(usize, usize)> {
    if editor.line_str(0).trim() != "---" {
        return None;
    }
    let close_idx = (1..editor.line_count()).find(|&idx| editor.line_str(idx).trim() == "---")?;
    let body_line = close_idx + 1;
    if body_line < editor.line_count() {
        Some((body_line, 0))
    } else {
        Some((close_idx, editor.line_char_len(close_idx)))
    }
}

/// Strips ANSI escapes, C0/C1 controls, bidi overrides/isolates, zero-width/BOM, and
/// Unicode Tag / Variation Selector Supplement characters from single-line Calc metadata.
#[must_use]
pub fn sanitize_calc_single_line(raw: &str) -> String {
    let stripped = owo_ctl::strip_ansi(raw);
    stripped
        .chars()
        .filter(|&ch| !is_forbidden_calc_char(ch, false))
        .collect()
}

fn is_forbidden_calc_char(ch: char, allow_newline_tab: bool) -> bool {
    if allow_newline_tab && matches!(ch, '\n' | '\t') {
        return false;
    }
    ch.is_control()
        || matches!(
            ch,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{E0000}'..='\u{E007F}'
                | '\u{E0100}'..='\u{E01EF}'
        )
}

fn normalize_editor_input(raw: &str) -> String {
    let stripped = owo_ctl::strip_ansi(raw);
    let mut out = String::with_capacity(stripped.len());
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else if !is_forbidden_calc_char(ch, true) {
            out.push(ch);
        }
    }
    out
}

fn clamp_authoritative_source(raw: &str) -> String {
    let clean = normalize_editor_input(raw);
    let mut byte_end = clean.len().min(CALC_MAX_TAB_BYTES);
    while byte_end > 0 && !clean.is_char_boundary(byte_end) {
        byte_end -= 1;
    }
    let bounded_bytes = &clean[..byte_end];
    if bounded_bytes.lines().count() <= CALC_MAX_TAB_LINES {
        return bounded_bytes.to_owned();
    }
    let mut kept = String::with_capacity(bounded_bytes.len());
    for (idx, line) in bounded_bytes.lines().take(CALC_MAX_TAB_LINES).enumerate() {
        if idx > 0 {
            kept.push('\n');
        }
        kept.push_str(line);
    }
    kept
}

fn validate_calc_limits(candidate: &str) -> Result<(), CalcEditRejection> {
    if candidate.len() > CALC_MAX_TAB_BYTES {
        return Err(CalcEditRejection::ByteLimitExceeded {
            attempted: candidate.len(),
            max: CALC_MAX_TAB_BYTES,
        });
    }
    let line_count = candidate.lines().count();
    if line_count > CALC_MAX_TAB_LINES {
        return Err(CalcEditRejection::LineLimitExceeded {
            attempted: line_count,
            max: CALC_MAX_TAB_LINES,
        });
    }
    Ok(())
}

fn build_line_starts(text: &str) -> Vec<usize> {
    let mut starts = Vec::with_capacity(64);
    starts.push(0);
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn clamp_char_boundary(text: &str, mut byte_idx: usize) -> usize {
    if byte_idx >= text.len() {
        return text.len();
    }
    while byte_idx > 0 && !text.is_char_boundary(byte_idx) {
        byte_idx -= 1;
    }
    byte_idx
}

fn non_empty_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn rect_is_finite(rect: Rect) -> bool {
    rect.x.is_finite() && rect.y.is_finite() && rect.width.is_finite() && rect.height.is_finite()
}

fn rect_contains(rect: Rect, x: f64, y: f64) -> bool {
    x >= rect.x && x <= rect.right() && y >= rect.y && y <= rect.bottom()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::PaletteRegistry;
    use crate::render_target::wcag_contrast_ratio;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn calc_editor_512_lines_scroll_and_reconcile_never_clobbers_caret() -> TestResult {
        let mut ed = CalcEditorState::new();
        ed.set_visible_lines(20);
        let sheet = (1..=512)
            .map(|i| format!("row_{i} = {i} + 1"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            ed.reconcile_tab_get(&sheet, 1, 1, true),
            ReconcileOutcome::Applied
        );
        assert_eq!(ed.line_count(), 512);

        ed.set_caret(120, 4, false);
        assert_eq!(ed.caret(), (120, 4));
        let scroll_before = ed.scroll_top_line();
        assert!(scroll_before > 0);

        // Local optimistic edit at line 120 col 4 -> caret advances to col 5.
        let seq = ed.insert_str("x").map_err(|e| format!("{e:?}"))?;
        assert_eq!(ed.caret(), (120, 5));
        assert!(ed.begin_in_flight_edit().is_some());

        // Authoritative tab_rev echo arrives: caret MUST stay at (120, 5), NEVER jump to EOF!
        assert!(ed.reconcile_tab_edit_ack(seq, 2, 2));
        assert_eq!(ed.caret(), (120, 5));
        assert_eq!(ed.scroll_top_line(), scroll_before);
        assert!(!ed.is_dirty());

        // Identical tab_get echo at line 120 col 4 preserves caret & scroll exactly.
        ed.set_caret(120, 4, false);
        let current_text = ed.text().to_owned();
        assert_eq!(
            ed.reconcile_tab_get(&current_text, 2, 2, false),
            ReconcileOutcome::Applied
        );
        assert_eq!(ed.caret(), (120, 4));
        assert_eq!(ed.scroll_top_line(), scroll_before);

        // 513th logical line fails closed without mutating buffer or caret.
        let before_fail_text = ed.text().to_owned();
        assert_eq!(
            ed.insert_newline(),
            Err(CalcEditRejection::LineLimitExceeded {
                attempted: 513,
                max: CALC_MAX_TAB_LINES,
            })
        );
        assert_eq!(ed.text(), before_fail_text);
        assert_eq!(ed.caret(), (120, 4));

        // 512-line sheet WITH trailing newline matches owo-calcd's str::lines().count() == 512.
        let with_trailing_nl = format!("{sheet}\n");
        assert_eq!(
            ed.reconcile_tab_get(&with_trailing_nl, 3, 3, true),
            ReconcileOutcome::Applied
        );
        assert_eq!(ed.text(), with_trailing_nl);
        Ok(())
    }

    #[test]
    fn rapid_typing_interleaved_tab_get_tab_switch_stale_reply_and_disconnect_resync() -> TestResult
    {
        // (a) Rapid 2-keystroke typing with interleaved tab_get echo of edit #1 preserves keystroke #2.
        let mut ed = CalcEditorState::new();
        ed.reconcile_tab_get("", 0, 0, true);
        let seq1 = ed.insert_str("a").map_err(|e| format!("{e:?}"))?;
        let pending = ed.begin_in_flight_edit().ok_or("pending")?;
        assert_eq!(pending.client_edit_seq, seq1);
        let seq2 = ed.insert_str("b").map_err(|e| format!("{e:?}"))?;
        assert!(seq2 > seq1);
        assert_eq!(ed.text(), "ab");

        // Interleaved tab_get returns edit #1 ("a", rev=1) before ResOk(seq1).
        let outcome = ed.reconcile_tab_get("a", 1, 1, false);
        assert_eq!(outcome, ReconcileOutcome::MatchedInFlight);
        assert_eq!(ed.text(), "ab", "keystroke #2 MUST NOT be dropped");
        assert_eq!(ed.authoritative_tab_rev(), 1);
        assert!(ed.is_dirty());
        assert!(ed.in_flight_edit().is_none());
        let pending2 = ed.begin_in_flight_edit().ok_or("pending2")?;
        assert_eq!(pending2.base_tab_rev, 1);
        assert_eq!(pending2.submitted_text, "ab");

        // (b) Tab switch rev 10 -> rev 0 applies cleanly without deadlock.
        let mut view = CalcViewState::new("scratch");
        let tab_a = serde_json::json!({
            "wb_id": "scratch", "tab_id": "tab_a", "title": "Tab A",
            "source_text": "10 + 1", "tab_rev": 10, "eval_rev": 10, "workbook_rev": 1,
            "kpi": "11", "error_count": 0, "content_trust": "untrusted_data",
            "lines": [{"line": 1, "value": "11"}]
        });
        view.apply_tab_get_payload(tab_a.as_object().ok_or("obj")?);
        assert_eq!(view.active_tab_id, "tab_a");
        assert_eq!(view.editor.authoritative_tab_rev(), 10);

        let tab_b = serde_json::json!({
            "wb_id": "scratch", "tab_id": "tab_b", "title": "Tab B",
            "source_text": "2 + 2", "tab_rev": 0, "eval_rev": 0, "workbook_rev": 2,
            "kpi": "4", "error_count": 0, "content_trust": "untrusted_data",
            "lines": [{"line": 1, "value": "4"}]
        });
        view.apply_tab_get_payload(tab_b.as_object().ok_or("obj")?);
        assert_eq!(view.active_tab_id, "tab_b");
        assert_eq!(view.editor.text(), "2 + 2");
        assert_eq!(view.editor.authoritative_tab_rev(), 0);
        assert_eq!(view.active_kpi.as_deref(), Some("4"));

        // (c) Stale older tab_get / tab_edit ack preserves newer eval_lines & kpi.
        let newer = serde_json::json!({
            "wb_id": "scratch", "tab_id": "tab_b", "title": "Tab B",
            "source_text": "9 * 9", "tab_rev": 5, "eval_rev": 5, "workbook_rev": 3,
            "kpi": "81", "error_count": 0, "content_trust": "untrusted_data",
            "lines": [{"line": 1, "value": "81"}]
        });
        view.apply_tab_get_payload(newer.as_object().ok_or("obj")?);
        let stale = serde_json::json!({
            "wb_id": "scratch", "tab_id": "tab_b", "title": "Tab B",
            "source_text": "1 + 1", "tab_rev": 2, "eval_rev": 2, "workbook_rev": 1,
            "kpi": "2", "error_count": 1, "content_trust": "untrusted_data",
            "lines": [{"line": 1, "error": "stale err"}]
        });
        view.apply_tab_get_payload(stale.as_object().ok_or("obj")?);
        assert_eq!(view.editor.text(), "9 * 9");
        assert_eq!(view.active_kpi.as_deref(), Some("81"));
        assert_eq!(view.error_count, 0);
        assert_eq!(
            view.eval_for_line(1).and_then(|e| e.value.as_deref()),
            Some("81")
        );

        // (d) Disconnect while dirty -> reconnect resync replaces local uncommitted draft cleanly.
        let _ = view.editor.insert_str(" + 1").map_err(|e| format!("{e:?}"))?;
        assert!(view.editor.is_dirty());
        view.set_stale(true, Some("owod down".to_owned()));
        view.set_stale(false, None);
        view.apply_tab_get_payload(newer.as_object().ok_or("obj")?);
        assert_eq!(view.editor.text(), "9 * 9");
        assert!(!view.editor.is_dirty());
        Ok(())
    }

    #[test]
    fn move_left_and_right_collapse_forward_and_inverted_selections() -> TestResult {
        let mut ed = CalcEditorState::new();
        ed.reconcile_tab_get("alpha\nbeta", 1, 1, true);

        // Forward selection (0,1)..(1,3) -> move_left(false) collapses to (0,1).
        ed.set_caret(0, 1, false);
        ed.set_caret(1, 3, true);
        assert_eq!(ed.selected_text(), Some("lpha\nbet"));
        ed.move_left(false);
        assert_eq!(ed.caret(), (0, 1));
        assert!(ed.selection_anchor().is_none());

        // Inverted selection (1,3)..(0,1) -> move_right(false) collapses to (1,3).
        ed.set_caret(1, 3, false);
        ed.set_caret(0, 1, true);
        assert_eq!(ed.selected_text(), Some("lpha\nbet"));
        ed.move_right(false);
        assert_eq!(ed.caret(), (1, 3));
        assert!(ed.selection_anchor().is_none());
        Ok(())
    }

    #[test]
    fn ansi_csi_osc_bidi_and_tags_stripped_without_clobbering_selection() -> TestResult {
        let mut ed = CalcEditorState::new();
        ed.reconcile_tab_get("keep", 1, 1, true);
        ed.select_all();

        // Forbidden-only input must NOT destroy active selection.
        let seq_before = ed.client_edit_seq();
        let seq_after = ed
            .insert_str("\u{202E}\u{E0041}\x1b[31m\x1b]0;evil\x07")
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(seq_after, seq_before);
        assert_eq!(ed.text(), "keep");
        assert_eq!(ed.selected_text(), Some("keep"));

        // Dirty mixed paste strips CSI/OSC parameter fragments while preserving π € ÷.
        ed.set_caret(0, 4, false);
        let _ = ed
            .insert_str(" \x1b[31mπ\x1b[0m \x1b]0;title\x07€ ÷\u{202E}\u{E0041}")
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(ed.text(), "keep π € ÷");
        assert!(!ed.text().contains("[31m"));
        assert!(!ed.text().contains("]0;"));

        // Offline banner sanitizes ANSI/bidi/tags too.
        let mut view = CalcViewState::new("scratch");
        view.set_stale(true, Some("\x1b[31m\u{202E}\u{E0041}offline!".to_owned()));
        assert_eq!(view.offline_banner_message.as_deref(), Some("offline!"));
        Ok(())
    }

    #[test]
    fn calc_editor_offline_stale_rejects_all_edits_fail_closed() {
        let mut ed = CalcEditorState::new();
        ed.reconcile_tab_get("a = 1 + 2\nb = prev * 3", 1, 1, true);
        ed.set_caret(0, 2, false);
        ed.set_stale(true);

        assert_eq!(ed.insert_str("9"), Err(CalcEditRejection::OfflineStale));
        assert_eq!(ed.insert_newline(), Err(CalcEditRejection::OfflineStale));
        assert_eq!(ed.backspace(), Err(CalcEditRejection::OfflineStale));
        assert_eq!(ed.delete_forward(), Err(CalcEditRejection::OfflineStale));
        assert_eq!(ed.cut_selection(), Err(CalcEditRejection::OfflineStale));
        assert_eq!(ed.text(), "a = 1 + 2\nb = prev * 3");
        assert_eq!(ed.client_edit_seq(), 0);

        // Scrolling remains allowed while offline so cached sheet stays readable.
        ed.set_visible_lines(1);
        ed.scroll_by_lines(1);
        assert_eq!(ed.scroll_top_line(), 1);
    }

    #[test]
    fn calc_palette_enforces_wcag_aa_across_minimal_schemes() {
        let reg = PaletteRegistry::new();
        for scheme in [
            "slate-dark",
            "graphite",
            "paper-light",
            "nord-clean",
            "high-contrast",
        ] {
            let theme = reg.resolve(scheme);
            let pal = resolve_calc_palette(&theme);
            let active_eff = composite_over_opaque(pal.active_line_bg, pal.editor_bg);
            for (label, fg, bg) in [
                ("editor_fg/editor_bg", pal.editor_fg, pal.editor_bg),
                ("editor_fg/active_line", pal.editor_fg, active_eff),
                ("line_num_fg/editor_bg", pal.line_num_fg, pal.editor_bg),
                ("line_num_fg/active_line", pal.line_num_fg, active_eff),
                ("result_fg/gutter_bg", pal.result_fg, pal.gutter_bg),
                ("error_fg/editor_bg", pal.error_fg, pal.editor_bg),
                ("error_fg/active_line", pal.error_fg, active_eff),
                ("error_gutter_fg/gutter_bg", pal.error_gutter_fg, pal.gutter_bg),
                ("warn_fg/strip_bg", pal.warn_fg, pal.strip_bg),
                ("banner_fg/banner_bg", pal.banner_fg, pal.banner_bg),
                ("strip_fg/strip_bg", pal.strip_fg, pal.strip_bg),
                ("strip_muted_fg/strip_bg", pal.strip_muted_fg, pal.strip_bg),
                ("strip_kpi_fg/strip_bg", pal.strip_kpi_fg, pal.strip_bg),
                ("caret_fg/editor_bg", pal.caret_fg, pal.editor_bg),
            ] {
                let ratio = wcag_contrast_ratio(fg, bg);
                assert!(
                    ratio >= CALC_WCAG_AA_MIN_CONTRAST,
                    "scheme '{scheme}' pair {label} contrast {ratio:.2} < 4.5"
                );
            }
        }
    }

    #[test]
    fn calc_scene_uses_cell_grid_curly_underline_selection_zero_center_tabs_and_guards_nan(
    ) -> TestResult {
        let reg = PaletteRegistry::new();
        let theme = reg.resolve("nord-clean");
        let mut view = CalcViewState::new("scratch");
        let payload = serde_json::json!({
            "wb_id": "scratch",
            "tab_id": "main",
            "title": "main",
            "source_text": "a -> b != c <= d >= e\nbad_var + 1",
            "tab_rev": 1,
            "eval_rev": 1,
            "workbook_rev": 1,
            "kpi": "42",
            "error_count": 1,
            "content_trust": "untrusted_data",
            "lines": [
                {"line": 1, "value": "42"},
                {"line": 2, "error": "unknown variable"}
            ]
        });
        view.apply_tab_get_payload(payload.as_object().ok_or("payload obj")?);
        view.editor.select_all();

        // Non-finite pane & hit point fail closed cleanly (zero quads emitted).
        let mut nan_scene = RenderScene::new(
            1000,
            700,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut nan_hits = Vec::new();
        append_calc_center_scene(
            Rect::new(f64::NAN, 0.0, 784.0, 818.0),
            Some(&view),
            &theme,
            &mut nan_scene,
            &mut nan_hits,
        );
        assert!(nan_scene.quads.is_empty());
        assert!(nan_hits.is_empty());
        assert!(calc_hit_point_to_caret(Rect::new(0.0, 0.0, 784.0, 818.0), &view, f64::NAN, 10.0).is_none());

        let mut scene = RenderScene::new(
            1000,
            700,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        append_calc_center_scene(
            Rect::new(0.0, 0.0, 784.0, 818.0),
            Some(&view),
            &theme,
            &mut scene,
            &mut hits,
        );

        // Zero center tab bar rects or quads.
        assert!(!hits.iter().any(|r| r.id.starts_with("calc_center_tab_")));
        assert!(!scene.quads.iter().any(|q| q.id.starts_with("calc_center_tab_")));

        // Selection highlight quads painted for selected lines.
        assert!(scene.quads.iter().any(|q| q.id == "calc_selection_1"));
        assert!(scene.quads.iter().any(|q| q.id == "calc_selection_2"));

        // Expression & result lines use SceneText::cell_grid (`0xProto` ligatures enabled).
        let line1 = scene.texts.iter().find(|t| t.id == "calc_line_1");
        assert!(line1.is_some_and(|t| t.cell_grid_style().is_some_and(|s| !s.disable_ligatures)));
        let result1 = scene.texts.iter().find(|t| t.id == "calc_result_1");
        assert!(result1.is_some_and(|t| t.cell_grid_style().is_some()));

        // Line 2 error carries UnderlineStyle::Curly.
        let line2 = scene.texts.iter().find(|t| t.id == "calc_line_2");
        assert!(line2.is_some_and(|t| t
            .cell_grid_style()
            .is_some_and(|s| s.underline_style == UnderlineStyle::Curly)));
        Ok(())
    }

    #[test]
    fn initial_hydrate_places_caret_after_mathmd_frontmatter_without_moving_on_resync()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut view = CalcViewState::new("scratch");
        let fm_source = "---\nowo: mathmd/1\ntitle: \"Sheet 1\"\n---\n";
        let payload = serde_json::json!({
            "wb_id": "scratch",
            "tab_id": "main",
            "title": "Sheet 1",
            "source_text": fm_source,
            "tab_rev": 0,
            "eval_rev": 0,
            "workbook_rev": 0,
            "error_count": 0,
            "lines": []
        })
        .as_object()
        .cloned()
        .ok_or("payload obj")?;

        let _ = view.apply_tab_get_payload(&payload);
        assert_eq!(
            view.editor.caret(),
            (4, 0),
            "initial hydrate must position caret on body line after closing '---' fence"
        );
        assert_eq!(view.active_tab_title, "Sheet 1");

        // Typing immediately appends cleanly into the body rather than corrupting line 0 `---`.
        let _ = view
            .editor
            .insert_str("x = 21 * 2")
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(
            view.editor.text(),
            "---\nowo: mathmd/1\ntitle: \"Sheet 1\"\n---\nx = 21 * 2"
        );
        assert_eq!(view.editor.caret(), (4, 10));

        // Subsequent tab_get while caret is inside frontmatter (e.g. user editing line 2) must NOT jump.
        view.editor.set_caret(2, 7, false);
        let updated = serde_json::json!({
            "wb_id": "scratch",
            "tab_id": "main",
            "title": "Sheet 1",
            "source_text": "---\nowo: mathmd/1\ntitle: \"Sheet 1\"\n---\nx = 21 * 2",
            "tab_rev": 1,
            "eval_rev": 1,
            "workbook_rev": 1,
            "kpi": "42",
            "error_count": 0,
            "lines": [{"line": 5, "value": "42"}]
        })
        .as_object()
        .cloned()
        .ok_or("updated obj")?;
        let _ = view.apply_tab_get_payload(&updated);
        assert_eq!(
            view.editor.caret(),
            (2, 7),
            "subsequent reconcile must preserve user caret even inside frontmatter"
        );
        Ok(())
    }
}
