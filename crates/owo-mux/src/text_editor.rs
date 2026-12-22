//! Reusable pure text editor, word-wrap layout engine, and shell path formatter
//! (`OwO-Workshop/owo-core-v2#104`).
//!
//! Provides a single source of truth for:
//! - Space-boundary word wrapping with character-boundary fallback for oversized tokens
//! - Bidirectional `byte_offset <-> (visual_row, visual_col)` mapping
//! - Multi-line selection highlight spans (`selection_spans`)
//! - Standard macOS editing, cursor navigation, word/line selection, and click/drag operations
//! - Safe POSIX single-quote shell path formatting for native file drag-and-drop.

use std::ops::Range;

use crate::palette::ResolvedTheme;
use crate::render_target::{ColorRgba, Rect, RenderScene, SceneQuad, SceneText, TextAlign};

/// Clamps `idx` to a valid UTF-8 character boundary within `0..=s.len()`.
#[must_use]
pub fn clamp_utf8_cursor(s: &str, idx: usize) -> usize {
    let mut clamped = idx.min(s.len());
    while clamped > 0 && !s.is_char_boundary(clamped) {
        clamped -= 1;
    }
    clamped
}

const fn char_visual_width(ch: char) -> usize {
    if ch == '\t' {
        2
    } else {
        1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Word,
    Whitespace,
    Punct,
}

fn classify_char(ch: char) -> CharClass {
    if ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else if ch.is_whitespace() {
        CharClass::Whitespace
    } else {
        CharClass::Punct
    }
}

/// One wrapped visual row produced by [`WrappedLayout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedLine {
    /// Start byte offset in the source text (UTF-8 char boundary).
    pub byte_start: usize,
    /// Exclusive end byte offset of displayed text on this visual row.
    pub byte_end: usize,
    /// Exclusive byte offset where the next visual row begins (includes consumed newline or wrap space).
    pub next_byte_start: usize,
    /// Rendered display string for this visual row (with `\t` expanded to two spaces).
    pub display: String,
    /// Visual column count of `display` (`<= max_cols` unless a single tab when `max_cols == 1`).
    pub visual_cols: usize,
    /// `true` when this row ended via soft word/character wrap rather than a hard newline or EOF.
    pub soft_wrapped: bool,
    /// Ordered `(byte_offset, visual_col)` table for every character in `byte_start..byte_end`.
    char_map: Vec<(usize, usize)>,
}

impl WrappedLine {
    fn from_slice(
        text: &str,
        byte_start: usize,
        byte_end: usize,
        next_byte_start: usize,
        soft_wrapped: bool,
    ) -> Self {
        let slice = text.get(byte_start..byte_end).unwrap_or("");
        let mut display = String::with_capacity(slice.len());
        let mut char_map = Vec::with_capacity(slice.len());
        let mut col = 0usize;
        for (rel, ch) in slice.char_indices() {
            char_map.push((byte_start + rel, col));
            if ch == '\t' {
                display.push_str("  ");
                col += 2;
            } else {
                display.push(ch);
                col += 1;
            }
        }
        Self {
            byte_start,
            byte_end,
            next_byte_start,
            display,
            visual_cols: col,
            soft_wrapped,
            char_map,
        }
    }

    #[must_use]
    fn byte_to_col(&self, byte_offset: usize) -> usize {
        if byte_offset <= self.byte_start {
            return 0;
        }
        if byte_offset >= self.byte_end {
            return self.visual_cols;
        }
        let idx = self.char_map.partition_point(|&(b, _)| b < byte_offset);
        match self.char_map.get(idx) {
            Some(&(b, col)) if b == byte_offset => col,
            Some(_) => self
                .char_map
                .get(idx.saturating_sub(1))
                .map_or(0, |&(_, col)| col),
            None => self.visual_cols,
        }
    }

    #[must_use]
    fn col_to_byte(&self, target_col: usize) -> usize {
        if target_col == 0 || self.char_map.is_empty() {
            return self.byte_start;
        }
        if target_col >= self.visual_cols {
            return self.byte_end;
        }
        let idx = self.char_map.partition_point(|&(_, col)| col < target_col);
        self.char_map.get(idx).map_or(self.byte_end, |&(b, _)| b)
    }
}

/// Pure word-wrapped visual layout of a [`TextEditor`] buffer for a fixed `max_cols` budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedLayout {
    pub lines: Vec<WrappedLine>,
    pub max_cols: usize,
    source_len: usize,
}

impl WrappedLayout {
    /// Computes the wrapped visual layout for `text` within `max_cols` columns (clamped to `>= 1`).
    #[must_use]
    pub fn compute(text: &str, max_cols: usize) -> Self {
        let max_cols = max_cols.max(1);
        let paragraphs = split_paragraphs(text);
        let mut lines = Vec::with_capacity(paragraphs.len());

        for (para_start, para_end, next_para_start) in paragraphs {
            if para_start == para_end {
                lines.push(WrappedLine::from_slice(
                    text,
                    para_start,
                    para_end,
                    next_para_start,
                    false,
                ));
                continue;
            }

            let mut line_start = para_start;
            while line_start < para_end {
                let slice = text.get(line_start..para_end).unwrap_or("");
                let mut col = 0usize;
                let mut overflow_byte: Option<usize> = None;
                let mut last_space: Option<(usize, usize)> = None;

                for (rel, ch) in slice.char_indices() {
                    let abs = line_start + rel;
                    let ch_end = abs + ch.len_utf8();
                    let w = char_visual_width(ch);
                    if ch == ' ' && abs > line_start && col <= max_cols {
                        last_space = Some((abs, ch_end));
                    }
                    if col + w > max_cols {
                        if col == 0 {
                            overflow_byte = Some(ch_end);
                        } else {
                            overflow_byte = Some(abs);
                        }
                        break;
                    }
                    col += w;
                }

                let Some(hard_cut) = overflow_byte else {
                    lines.push(WrappedLine::from_slice(
                        text,
                        line_start,
                        para_end,
                        next_para_start,
                        false,
                    ));
                    break;
                };

                if let Some((sp_start, sp_end)) = last_space {
                    lines.push(WrappedLine::from_slice(
                        text, line_start, sp_start, sp_end, true,
                    ));
                    line_start = sp_end;
                    if line_start == para_end {
                        lines.push(WrappedLine::from_slice(
                            text,
                            para_end,
                            para_end,
                            next_para_start,
                            false,
                        ));
                        break;
                    }
                } else {
                    let is_end = hard_cut >= para_end;
                    let next_start = if is_end { next_para_start } else { hard_cut };
                    lines.push(WrappedLine::from_slice(
                        text, line_start, hard_cut, next_start, !is_end,
                    ));
                    line_start = hard_cut;
                }
            }
        }

        if lines.is_empty() {
            lines.push(WrappedLine::from_slice(text, 0, 0, 0, false));
        }

        Self {
            lines,
            max_cols,
            source_len: text.len(),
        }
    }

    #[must_use]
    pub fn lines(&self) -> &[WrappedLine] {
        &self.lines
    }

    #[must_use]
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Maps a byte offset in the source buffer to `(visual_row, visual_col)`.
    #[must_use]
    pub fn byte_to_visual(&self, byte_offset: usize) -> (usize, usize) {
        let clamped = byte_offset.min(self.source_len);
        for (row_idx, line) in self.lines.iter().enumerate() {
            if clamped >= line.byte_start && clamped < line.byte_end {
                return (row_idx, line.byte_to_col(clamped));
            }
            if clamped == line.byte_end {
                let continues_immediately = self
                    .lines
                    .get(row_idx + 1)
                    .is_some_and(|next| next.byte_start == clamped);
                if !continues_immediately {
                    return (row_idx, line.visual_cols);
                }
            } else if clamped > line.byte_end && clamped < line.next_byte_start {
                return (row_idx, line.visual_cols);
            }
        }
        let last_idx = self.lines.len().saturating_sub(1);
        let last_cols = self.lines.get(last_idx).map_or(0, |l| l.visual_cols);
        (last_idx, last_cols)
    }

    /// Maps a `(visual_row, visual_col)` position back to a valid UTF-8 byte offset.
    #[must_use]
    pub fn visual_to_byte(&self, visual_row: usize, visual_col: usize) -> usize {
        let row_idx = visual_row.min(self.lines.len().saturating_sub(1));
        self.lines
            .get(row_idx)
            .map_or(0, |line| line.col_to_byte(visual_col))
    }

    /// Computes `(visual_row, start_col, end_col)` highlight spans for a byte selection range.
    #[must_use]
    pub fn selection_spans(&self, range: Range<usize>) -> Vec<(usize, usize, usize)> {
        let sel_start = range.start.min(self.source_len);
        let sel_end = range.end.min(self.source_len);
        if sel_start >= sel_end {
            return Vec::new();
        }
        let mut spans = Vec::new();
        for (row_idx, line) in self.lines.iter().enumerate() {
            if sel_start < line.byte_end && sel_end > line.byte_start {
                let s = sel_start.max(line.byte_start);
                let e = sel_end.min(line.byte_end);
                let start_col = line.byte_to_col(s);
                let end_col = line.byte_to_col(e);
                if end_col > start_col {
                    spans.push((row_idx, start_col, end_col));
                }
            } else if line.soft_wrapped
                && line.next_byte_start > line.byte_end
                && sel_start == line.byte_end
                && sel_end == line.next_byte_start
                && line.visual_cols < self.max_cols
            {
                spans.push((
                    row_idx,
                    line.visual_cols,
                    (line.visual_cols + 1).min(self.max_cols),
                ));
            }
        }
        spans
    }
}

fn split_paragraphs(text: &str) -> Vec<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                let next = if bytes.get(i + 1) == Some(&b'\n') {
                    i + 2
                } else {
                    i + 1
                };
                out.push((start, i, next));
                i = next;
                start = next;
            }
            b'\n' => {
                let next = i + 1;
                out.push((start, i, next));
                i = next;
                start = next;
            }
            _ => i += 1,
        }
    }
    out.push((start, text.len(), text.len()));
    out
}

/// Pure, reusable UTF-8 multi-line text editor with selection, word-wrap layout, and macOS navigation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextEditor {
    text: String,
    cursor: usize,
    anchor: Option<usize>,
    preferred_col: Option<usize>,
}

impl TextEditor {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            anchor: None,
            preferred_col: None,
        }
    }

    #[must_use]
    pub fn with_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self {
            text,
            cursor,
            anchor: None,
            preferred_col: None,
        }
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.text.len()
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    #[must_use]
    pub const fn anchor(&self) -> Option<usize> {
        self.anchor
    }

    /// Returns the active non-empty selection byte range, or `None` if no range is selected.
    #[must_use]
    pub fn selection_range(&self) -> Option<Range<usize>> {
        let anchor = clamp_utf8_cursor(&self.text, self.anchor?);
        let cursor = clamp_utf8_cursor(&self.text, self.cursor);
        if anchor == cursor {
            None
        } else if anchor < cursor {
            Some(anchor..cursor)
        } else {
            Some(cursor..anchor)
        }
    }

    #[must_use]
    pub fn has_selection(&self) -> bool {
        self.selection_range().is_some()
    }

    /// Returns the currently selected slice, if any.
    #[must_use]
    pub fn selected_text(&self) -> Option<&str> {
        let range = self.selection_range()?;
        self.text.get(range)
    }

    /// Replaces the entire buffer, moving the cursor to the end and clearing any selection.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.len();
        self.anchor = None;
        self.preferred_col = None;
    }

    /// Clears the buffer and resets cursor/selection state.
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
        self.preferred_col = None;
    }

    /// Takes ownership of the current buffer, resetting the editor to empty.
    pub fn take_text(&mut self) -> String {
        self.cursor = 0;
        self.anchor = None;
        self.preferred_col = None;
        std::mem::take(&mut self.text)
    }

    /// Moves the cursor to `byte_offset` (clamped to a valid UTF-8 boundary) and clears selection.
    pub fn set_cursor(&mut self, byte_offset: usize) {
        self.cursor = clamp_utf8_cursor(&self.text, byte_offset);
        self.anchor = None;
        self.preferred_col = None;
    }

    /// Clears any active selection without moving the cursor.
    pub fn clear_selection(&mut self) -> bool {
        self.anchor.take().is_some()
    }

    /// Computes the wrapped visual layout for `max_cols` columns.
    #[must_use]
    pub fn layout(&self, max_cols: usize) -> WrappedLayout {
        WrappedLayout::compute(&self.text, max_cols)
    }

    fn delete_selection_inner(&mut self) -> Option<String> {
        let range = self.selection_range()?;
        let removed = self.text.drain(range.clone()).collect::<String>();
        self.cursor = range.start;
        self.anchor = None;
        self.preferred_col = None;
        Some(removed)
    }

    fn update_cursor(&mut self, next: usize, extend_selection: bool) {
        let clamped = clamp_utf8_cursor(&self.text, next);
        if extend_selection {
            if self.anchor.is_none() {
                self.anchor = Some(clamp_utf8_cursor(&self.text, self.cursor));
            }
            self.cursor = clamped;
            if self.anchor == Some(self.cursor) {
                self.anchor = None;
            }
        } else {
            self.cursor = clamped;
            self.anchor = None;
        }
    }

    /// Inserts `s` at the cursor, replacing any active selection first.
    pub fn insert_str(&mut self, s: &str) {
        let had_selection = self.delete_selection_inner().is_some();
        if s.is_empty() {
            if had_selection {
                self.preferred_col = None;
            }
            return;
        }
        let pos = clamp_utf8_cursor(&self.text, self.cursor);
        self.text.insert_str(pos, s);
        self.cursor = pos + s.len();
        self.anchor = None;
        self.preferred_col = None;
    }

    /// Inserts a single character at the cursor, replacing any active selection first.
    pub fn insert_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        self.insert_str(ch.encode_utf8(&mut buf));
    }

    /// Deletes the active selection or the single UTF-8 character immediately before the cursor.
    pub fn backspace(&mut self) -> bool {
        if self.delete_selection_inner().is_some() {
            return true;
        }
        let pos = clamp_utf8_cursor(&self.text, self.cursor);
        if let Some((prev, _)) = self
            .text
            .get(..pos)
            .and_then(|s| s.char_indices().next_back())
        {
            self.text.drain(prev..pos);
            self.cursor = prev;
            self.preferred_col = None;
            return true;
        }
        false
    }

    /// Deletes the active selection or the single UTF-8 character immediately after the cursor.
    pub fn delete_forward(&mut self) -> bool {
        if self.delete_selection_inner().is_some() {
            return true;
        }
        let pos = clamp_utf8_cursor(&self.text, self.cursor);
        if let Some(ch) = self.text.get(pos..).and_then(|s| s.chars().next()) {
            self.text.drain(pos..pos + ch.len_utf8());
            self.cursor = pos;
            self.preferred_col = None;
            return true;
        }
        false
    }

    /// Deletes the active selection or the previous word (`Option+Backspace`).
    pub fn delete_word_backward(&mut self) -> bool {
        if self.delete_selection_inner().is_some() {
            return true;
        }
        let pos = clamp_utf8_cursor(&self.text, self.cursor);
        let prev = prev_word_boundary(&self.text, pos);
        if prev < pos {
            self.text.drain(prev..pos);
            self.cursor = prev;
            self.preferred_col = None;
            return true;
        }
        false
    }

    /// Deletes the active selection or from the cursor back to the current visual line start (`Cmd+Backspace`).
    pub fn delete_to_line_start(&mut self, max_cols: usize) -> bool {
        if self.delete_selection_inner().is_some() {
            return true;
        }
        let pos = clamp_utf8_cursor(&self.text, self.cursor);
        let layout = self.layout(max_cols);
        let (row, _) = layout.byte_to_visual(pos);
        let line_start = layout.lines.get(row).map_or(0, |l| l.byte_start);
        if line_start < pos {
            self.text.drain(line_start..pos);
            self.cursor = line_start;
            self.preferred_col = None;
            return true;
        }
        false
    }

    /// Cuts and returns the active selection, if any (`Cmd+X`).
    pub fn cut_selection(&mut self) -> Option<String> {
        self.delete_selection_inner()
    }

    /// Moves one character left (collapsing selection to its start when `!extend_selection`).
    pub fn move_left(&mut self, extend_selection: bool) {
        self.preferred_col = None;
        if !extend_selection {
            if let Some(range) = self.selection_range() {
                self.cursor = range.start;
                self.anchor = None;
                return;
            }
        }
        let pos = clamp_utf8_cursor(&self.text, self.cursor);
        let next = self
            .text
            .get(..pos)
            .and_then(|s| s.char_indices().next_back())
            .map_or(pos, |(idx, _)| idx);
        self.update_cursor(next, extend_selection);
    }

    /// Moves one character right (collapsing selection to its end when `!extend_selection`).
    pub fn move_right(&mut self, extend_selection: bool) {
        self.preferred_col = None;
        if !extend_selection {
            if let Some(range) = self.selection_range() {
                self.cursor = range.end;
                self.anchor = None;
                return;
            }
        }
        let pos = clamp_utf8_cursor(&self.text, self.cursor);
        let next = self
            .text
            .get(pos..)
            .and_then(|s| s.chars().next())
            .map_or(pos, |ch| pos + ch.len_utf8());
        self.update_cursor(next, extend_selection);
    }

    /// Moves left by one word boundary (`Option+Left` / `Option+Shift+Left`).
    pub fn move_word_left(&mut self, extend_selection: bool) {
        self.preferred_col = None;
        let base = if !extend_selection {
            self.selection_range().map_or(self.cursor, |r| r.start)
        } else {
            self.cursor
        };
        let next = prev_word_boundary(&self.text, clamp_utf8_cursor(&self.text, base));
        self.update_cursor(next, extend_selection);
    }

    /// Moves right by one word boundary (`Option+Right` / `Option+Shift+Right`).
    pub fn move_word_right(&mut self, extend_selection: bool) {
        self.preferred_col = None;
        let base = if !extend_selection {
            self.selection_range().map_or(self.cursor, |r| r.end)
        } else {
            self.cursor
        };
        let next = next_word_boundary(&self.text, clamp_utf8_cursor(&self.text, base));
        self.update_cursor(next, extend_selection);
    }

    /// Moves to the start of the current wrapped visual line (`Cmd+Left` / `Home`).
    pub fn move_line_start(&mut self, max_cols: usize, extend_selection: bool) {
        self.preferred_col = None;
        let layout = self.layout(max_cols);
        let (row, _) = layout.byte_to_visual(self.cursor);
        let target = layout.lines.get(row).map_or(0, |l| l.byte_start);
        self.update_cursor(target, extend_selection);
    }

    /// Moves to the end of the current wrapped visual line (`Cmd+Right` / `End`).
    pub fn move_line_end(&mut self, max_cols: usize, extend_selection: bool) {
        self.preferred_col = None;
        let layout = self.layout(max_cols);
        let (row, _) = layout.byte_to_visual(self.cursor);
        let target = layout
            .lines
            .get(row)
            .map_or(self.text.len(), |l| l.byte_end);
        self.update_cursor(target, extend_selection);
    }

    /// Moves to the very start of the buffer (`Cmd+Up`).
    pub fn move_doc_start(&mut self, extend_selection: bool) {
        self.preferred_col = None;
        self.update_cursor(0, extend_selection);
    }

    /// Moves to the very end of the buffer (`Cmd+Down`).
    pub fn move_doc_end(&mut self, extend_selection: bool) {
        self.preferred_col = None;
        let end = self.text.len();
        self.update_cursor(end, extend_selection);
    }

    /// Moves up one wrapped visual row, preserving `preferred_col`.
    ///
    /// Returns `false` when already on visual row `0` (so a caller may step composer history).
    pub fn move_up(&mut self, max_cols: usize, extend_selection: bool) -> bool {
        let layout = self.layout(max_cols);
        let (row, col) = layout.byte_to_visual(self.cursor);
        if row == 0 {
            if extend_selection && self.cursor > 0 {
                self.preferred_col = None;
                self.update_cursor(0, true);
                return true;
            }
            return false;
        }
        let target_col = self.preferred_col.unwrap_or(col);
        let next = layout.visual_to_byte(row - 1, target_col);
        self.update_cursor(next, extend_selection);
        self.preferred_col = Some(target_col);
        true
    }

    /// Moves down one wrapped visual row, preserving `preferred_col`.
    ///
    /// Returns `false` when already on the last visual row (so a caller may step composer history).
    pub fn move_down(&mut self, max_cols: usize, extend_selection: bool) -> bool {
        let layout = self.layout(max_cols);
        let (row, col) = layout.byte_to_visual(self.cursor);
        let last_row = layout.lines.len().saturating_sub(1);
        if row >= last_row {
            if extend_selection && self.cursor < self.text.len() {
                self.preferred_col = None;
                let end = self.text.len();
                self.update_cursor(end, true);
                return true;
            }
            return false;
        }
        let target_col = self.preferred_col.unwrap_or(col);
        let next = layout.visual_to_byte(row + 1, target_col);
        self.update_cursor(next, extend_selection);
        self.preferred_col = Some(target_col);
        true
    }

    /// Selects the entire buffer (`Cmd+A`).
    pub fn select_all(&mut self) {
        self.preferred_col = None;
        if self.text.is_empty() {
            self.anchor = None;
            self.cursor = 0;
        } else {
            self.anchor = Some(0);
            self.cursor = self.text.len();
        }
    }

    /// Selects the contiguous word/whitespace/punctuation token around `byte_offset` (double-click).
    pub fn select_word_at(&mut self, byte_offset: usize) {
        self.preferred_col = None;
        if self.text.is_empty() {
            self.anchor = None;
            self.cursor = 0;
            return;
        }
        let pos = clamp_utf8_cursor(&self.text, byte_offset);
        let (pivot_start, pivot_ch) =
            if let Some(ch) = self.text.get(pos..).and_then(|s| s.chars().next()) {
                (pos, ch)
            } else if let Some((idx, ch)) = self
                .text
                .get(..pos)
                .and_then(|s| s.char_indices().next_back())
            {
                (idx, ch)
            } else {
                return;
            };
        let target_class = classify_char(pivot_ch);
        let mut start = pivot_start;
        if let Some(before) = self.text.get(..pivot_start) {
            for (idx, ch) in before.char_indices().rev() {
                if classify_char(ch) == target_class {
                    start = idx;
                } else {
                    break;
                }
            }
        }
        let mut end = pivot_start + pivot_ch.len_utf8();
        if let Some(after) = self.text.get(end..) {
            for (rel, ch) in after.char_indices() {
                if classify_char(ch) == target_class {
                    end = pivot_start + pivot_ch.len_utf8() + rel + ch.len_utf8();
                } else {
                    break;
                }
            }
        }
        if start < end {
            self.anchor = Some(start);
            self.cursor = end;
        } else {
            self.anchor = None;
            self.cursor = start;
        }
    }

    /// Selects the wrapped visual line containing `byte_offset` (triple-click).
    pub fn select_line_at(&mut self, byte_offset: usize, max_cols: usize) {
        self.preferred_col = None;
        let layout = self.layout(max_cols);
        let (row, _) = layout.byte_to_visual(clamp_utf8_cursor(&self.text, byte_offset));
        let Some(line) = layout.lines.get(row) else {
            return;
        };
        if line.byte_start < line.byte_end {
            self.anchor = Some(line.byte_start);
            self.cursor = line.byte_end;
        } else {
            self.anchor = None;
            self.cursor = line.byte_start;
        }
    }

    /// Jumps the caret to `(visual_row, visual_col)`, extending selection if `extend_selection` is `true`.
    pub fn click_at(
        &mut self,
        visual_row: usize,
        visual_col: usize,
        max_cols: usize,
        extend_selection: bool,
    ) {
        self.preferred_col = None;
        let layout = self.layout(max_cols);
        let target = layout.visual_to_byte(visual_row, visual_col);
        self.update_cursor(target, extend_selection);
    }

    /// Extends the active mouse-drag selection from the current anchor/cursor to `(visual_row, visual_col)`.
    pub fn drag_to(&mut self, visual_row: usize, visual_col: usize, max_cols: usize) {
        self.preferred_col = None;
        let layout = self.layout(max_cols);
        let target = layout.visual_to_byte(visual_row, visual_col);
        self.update_cursor(target, true);
    }
}

fn prev_word_boundary(text: &str, pos: usize) -> usize {
    let mut cur = clamp_utf8_cursor(text, pos);
    let Some(prefix) = text.get(..cur) else {
        return 0;
    };
    let mut chars = prefix.char_indices().rev().peekable();
    // Skip non-word characters first (spaces, slashes, punctuation).
    while let Some(&(idx, ch)) = chars.peek() {
        if classify_char(ch) == CharClass::Word {
            break;
        }
        cur = idx;
        let _ = chars.next();
    }
    // Then skip contiguous word characters.
    while let Some(&(idx, ch)) = chars.peek() {
        if classify_char(ch) != CharClass::Word {
            break;
        }
        cur = idx;
        let _ = chars.next();
    }
    cur
}

fn next_word_boundary(text: &str, pos: usize) -> usize {
    let base = clamp_utf8_cursor(text, pos);
    let Some(suffix) = text.get(base..) else {
        return text.len();
    };
    let mut cur = base;
    let mut chars = suffix.char_indices().peekable();
    // Skip non-word characters first.
    while let Some(&(rel, ch)) = chars.peek() {
        if classify_char(ch) == CharClass::Word {
            break;
        }
        cur = base + rel + ch.len_utf8();
        let _ = chars.next();
    }
    // Then skip contiguous word characters.
    while let Some(&(rel, ch)) = chars.peek() {
        if classify_char(ch) != CharClass::Word {
            break;
        }
        cur = base + rel + ch.len_utf8();
        let _ = chars.next();
    }
    cur
}

fn is_shell_safe_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'@' | b':' | b'+' | b'-')
}

/// Normalized payload extracted from a native macOS drag-and-drop operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DroppedPayload {
    /// Local filesystem paths (`public.file-url`), POSIX shell-quoted and space-joined.
    LocalFiles(Vec<String>),
    /// Remote URLs (`public.url`: `sftp://...`, `ssh://...`, `https://...`, etc.).
    RemoteUrls(Vec<String>),
    /// Plain text or remote/local paths (`public.utf8-plain-text`: `host:/path`, `/path`, or text).
    PlainText(String),
}

/// Formatted drag-and-drop text ready to insert into the composer or write to an attached PTY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedDrop {
    pub text: String,
    /// `true` for file paths and remote URLs (separates with a leading space in non-empty composer).
    pub is_path_like: bool,
    pub item_count: usize,
}

/// Selects the highest-priority non-empty drag-and-drop payload, strictly preferring local file
/// URLs over remote URLs and plain text.
#[must_use]
pub fn resolve_dropped_payload(
    local_files: Vec<String>,
    remote_urls: Vec<String>,
    plain_text: Option<String>,
) -> Option<DroppedPayload> {
    let files: Vec<String> = local_files.into_iter().filter(|p| !p.is_empty()).collect();
    if !files.is_empty() {
        return Some(DroppedPayload::LocalFiles(files));
    }

    let urls: Vec<String> = remote_urls
        .into_iter()
        .flat_map(|raw| {
            sanitize_dropped_text(&raw)
                .lines()
                .map(|line| line.trim().to_owned())
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
        })
        .collect();
    if !urls.is_empty() {
        return Some(DroppedPayload::RemoteUrls(urls));
    }

    plain_text.and_then(|raw| {
        let sanitized = sanitize_dropped_text(&raw);
        if sanitized.trim().is_empty() {
            None
        } else {
            Some(DroppedPayload::PlainText(sanitized))
        }
    })
}

/// Formats a [`DroppedPayload`] for clean insertion into the composer or active PTY.
#[must_use]
pub fn format_dropped_payload(payload: &DroppedPayload) -> Option<FormattedDrop> {
    match payload {
        DroppedPayload::LocalFiles(paths) => {
            if paths.is_empty() {
                return None;
            }
            let text = format_dropped_file_paths(paths);
            if text.is_empty() {
                return None;
            }
            Some(FormattedDrop {
                text,
                is_path_like: true,
                item_count: paths.len(),
            })
        }
        DroppedPayload::RemoteUrls(urls) => {
            let normalized: Vec<String> = urls
                .iter()
                .map(|u| sanitize_dropped_text(u))
                .map(|u| u.trim().to_owned())
                .filter(|u| !u.is_empty())
                .map(|u| decode_file_url(&u).unwrap_or(u))
                .collect();
            if normalized.is_empty() {
                return None;
            }
            let text = format_dropped_file_paths(&normalized);
            Some(FormattedDrop {
                text,
                is_path_like: true,
                item_count: normalized.len(),
            })
        }
        DroppedPayload::PlainText(raw) => {
            let sanitized = sanitize_dropped_text(raw);
            if sanitized.trim().is_empty() {
                return None;
            }
            let non_empty_lines: Vec<&str> = sanitized
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            if !non_empty_lines.is_empty() {
                let mut normalized_items = Vec::with_capacity(non_empty_lines.len());
                let mut all_paths_or_urls = true;
                for line in &non_empty_lines {
                    if let Some(norm) = normalize_path_or_url_line(line) {
                        normalized_items.push(norm);
                    } else {
                        all_paths_or_urls = false;
                        break;
                    }
                }
                if all_paths_or_urls {
                    let text = format_dropped_file_paths(&normalized_items);
                    return Some(FormattedDrop {
                        text,
                        is_path_like: true,
                        item_count: normalized_items.len(),
                    });
                }
            }
            // Strip trailing newlines so dropping a single-line snippet into an attached PTY
            // never auto-executes before the user presses Enter.
            let cleaned = sanitized.trim_end_matches('\n');
            if cleaned.trim().is_empty() {
                return None;
            }
            Some(FormattedDrop {
                text: cleaned.to_owned(),
                is_path_like: false,
                item_count: 1,
            })
        }
    }
}

fn sanitize_dropped_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else if ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[must_use]
pub fn decode_file_url(url: &str) -> Option<String> {
    let prefix = url.get(..7)?;
    if !prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = url.get(7..)?;
    let path_part = if rest
        .get(..10)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("localhost/"))
    {
        format!("/{}", &rest[10..])
    } else if rest.starts_with('/') {
        rest.to_owned()
    } else {
        return None;
    };
    // Reject macOS file-reference URLs (`file:///.file/id=...`); they are not POSIX paths.
    if path_part.starts_with("/.file/id=") {
        return None;
    }
    let bytes = path_part.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                decode_hex_nibble(bytes[i + 1]),
                decode_hex_nibble(bytes[i + 2]),
            ) {
                let byte = (hi << 4) | lo;
                if !byte.is_ascii_control() {
                    decoded.push(byte);
                }
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded).ok().filter(|p| !p.is_empty())
}

/// Decodes one or more newline-delimited `file://` URLs (ignoring macOS file-reference URLs
/// and blank lines) into POSIX filesystem paths without touching the filesystem.
#[must_use]
pub fn extract_file_url_paths(raw: &str) -> Vec<String> {
    sanitize_dropped_text(raw)
        .lines()
        .filter_map(|line| decode_file_url(line.trim()))
        .collect()
}

fn is_remote_host_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'@' | b'[' | b']')
}

fn normalize_path_or_url_line(line: &str) -> Option<String> {
    if let Some(local_path) = decode_file_url(line) {
        return Some(local_path);
    }

    if let Some(scheme_end) = line.find("://") {
        let scheme = &line[..scheme_end];
        let rest = &line[scheme_end + 3..];
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if valid_scheme && !rest.is_empty() {
            let allows_remote_spaces = matches!(
                scheme.to_ascii_lowercase().as_str(),
                "sftp" | "ssh" | "scp" | "rsync" | "ftp" | "ftps" | "smb" | "afp" | "nfs"
            );
            if allows_remote_spaces || !line.chars().any(char::is_whitespace) {
                return Some(line.to_owned());
            }
        }
    }

    // Remote SCP/rsync path syntax: `host:/path`, `user@host:/path`, `[::1]:/path`, or `host:~/path`.
    let colon_idx = if let Some(after_bracket) = line.strip_prefix('[') {
        after_bracket.find("]:").map(|rel| rel + 2)
    } else {
        line.find(':')
    };
    if let Some(colon) = colon_idx {
        let host = &line[..colon];
        let remote_path = &line[colon + 1..];
        let bracketed_ipv6 = host.starts_with('[') && host.ends_with(']');
        let valid_host = !host.is_empty()
            && host
                .bytes()
                .all(|b| is_remote_host_byte(b) || (bracketed_ipv6 && b == b':'))
            && host.bytes().any(|b| b.is_ascii_alphanumeric());
        if valid_host && (remote_path.starts_with('/') || remote_path.starts_with("~/")) {
            return Some(line.to_owned());
        }
    }

    // Absolute POSIX path: require a second `/` when spaces are present so slash commands
    // like `/status check` remain unquoted plain text.
    if line.starts_with('/') && line.len() > 1 {
        let has_ws = line.chars().any(char::is_whitespace);
        if !has_ws || line[1..].contains('/') {
            return Some(line.to_owned());
        }
    }

    None
}

/// Formats dropped filesystem paths for POSIX shell input, single-quoting any path containing
/// spaces or shell metacharacters (with `'\''` escaping) while leaving safe paths unquoted.
#[must_use]
pub fn format_dropped_file_paths(paths: &[String]) -> String {
    let mut out = String::new();
    for (idx, path) in paths.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if !path.is_empty() && path.bytes().all(is_shell_safe_byte) {
            out.push_str(path);
        } else {
            out.push('\'');
            for ch in path.chars() {
                if ch == '\'' {
                    out.push_str("'\\''");
                } else {
                    out.push(ch);
                }
            }
            out.push('\'');
        }
    }
    out
}

/// Layout parameters for rendering a reusable [`TextEditor`] inside modals or side panels.
#[derive(Debug, Clone, Copy)]
pub struct TextEditorRenderSpec<'a> {
    pub id_prefix: &'a str,
    pub placeholder: &'a str,
    pub rect: Rect,
    pub font_size: f64,
    pub line_height: f64,
    pub cell_width: f64,
    pub max_visible_lines: usize,
    pub focused: bool,
    pub z_layer: u8,
}

/// Computes `(layout, start_row, end_row, max_cols)` for a [`TextEditor`] inside `text_w`.
#[must_use]
pub fn text_editor_visible_window(
    editor: &TextEditor,
    text_w: f64,
    cell_width: f64,
    max_visible_lines: usize,
) -> (WrappedLayout, usize, usize, usize) {
    let max_cols = ((text_w.max(0.0) / cell_width.max(1.0)).floor() as usize).max(1);
    let max_lines = max_visible_lines.max(1);
    let layout = editor.layout(max_cols);
    let total = layout.line_count();
    let (caret_row, _) = layout.byte_to_visual(editor.cursor());
    let end_row = if total <= max_lines {
        total
    } else {
        (caret_row + 1).max(max_lines).min(total)
    };
    let start_row = end_row.saturating_sub(max_lines);
    (layout, start_row, end_row, max_cols)
}

/// Maps a logical viewport point inside `text_rect` to `(visual_row, visual_col, max_cols)`.
#[must_use]
pub fn text_editor_point_to_visual(
    editor: &TextEditor,
    text_rect: Rect,
    line_height: f64,
    cell_width: f64,
    max_visible_lines: usize,
    pt: (f64, f64),
) -> (usize, usize, usize) {
    let (layout, start_row, _end_row, max_cols) =
        text_editor_visible_window(editor, text_rect.width, cell_width, max_visible_lines);
    let rel_row = if pt.1 <= text_rect.y || line_height <= 0.0 {
        0
    } else {
        ((pt.1 - text_rect.y) / line_height).floor() as usize
    };
    let vis_row = (start_row + rel_row).min(layout.line_count().saturating_sub(1));
    let vis_col = if pt.0 <= text_rect.x || cell_width <= 0.0 {
        0
    } else {
        ((pt.0 - text_rect.x) / cell_width).round() as usize
    };
    (vis_row, vis_col, max_cols)
}

/// Renders wrapped multi-line text, selection highlights, placeholder, and caret for any
/// [`TextEditor`] (shared by Helper modal and Contextual Agent inputs).
pub fn append_text_editor_visuals(
    editor: &TextEditor,
    spec: &TextEditorRenderSpec<'_>,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
) {
    let t = &theme.tokens;
    let text_x = spec.rect.x;
    let text_y = spec.rect.y;
    let text_w = spec.rect.width;
    let text_bottom = spec.rect.bottom();
    let text_right = spec.rect.right();
    if text_w < 8.0 || spec.rect.height < 8.0 {
        return;
    }

    if editor.is_empty() {
        scene.push_text(SceneText {
            id: spec.id_prefix.to_owned(),
            x: text_x,
            y: text_y,
            width: text_w,
            height: spec.line_height.min(spec.rect.height),
            text: spec.placeholder.to_owned(),
            font_size: spec.font_size,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: spec.z_layer,
        });
        if spec.focused {
            let caret_h = (spec.line_height - 3.0).clamp(8.0, spec.rect.height);
            scene.push_quad(
                SceneQuad::new(
                    format!("{}_caret", spec.id_prefix),
                    "decoration",
                    text_x,
                    text_y + 1.5,
                    2.0,
                    caret_h,
                    t.accent,
                )
                .with_z_layer(spec.z_layer),
            );
        }
        return;
    }

    let (layout, start_row, end_row, _max_cols) =
        text_editor_visible_window(editor, text_w, spec.cell_width, spec.max_visible_lines);

    if let Some(sel_range) = editor.selection_range() {
        let sel_color = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 90);
        for (vrow, start_col, end_col) in layout.selection_spans(sel_range) {
            if vrow < start_row || vrow >= end_row || end_col <= start_col {
                continue;
            }
            let vis_idx = vrow - start_row;
            let sel_y = text_y + (vis_idx as f64) * spec.line_height + 1.0;
            if sel_y + 6.0 > text_bottom {
                break;
            }
            let sel_x = text_x + (start_col as f64) * spec.cell_width;
            let sel_w = (((end_col - start_col) as f64) * spec.cell_width)
                .min((text_right - sel_x).max(0.0));
            let sel_h = (spec.line_height - 2.0).min((text_bottom - sel_y).max(0.0));
            if sel_w > 0.0 && sel_h > 0.0 {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_sel_{vis_idx}", spec.id_prefix),
                        "decoration",
                        sel_x,
                        sel_y,
                        sel_w,
                        sel_h,
                        sel_color,
                    )
                    .with_z_layer(spec.z_layer),
                );
            }
        }
    }

    let visible = layout.lines().get(start_row..end_row).unwrap_or_default();
    for (idx, line) in visible.iter().enumerate() {
        let line_y = text_y + (idx as f64) * spec.line_height;
        if line_y + 6.0 > text_bottom {
            break;
        }
        scene.push_text(SceneText {
            id: if idx == 0 {
                spec.id_prefix.to_owned()
            } else {
                format!("{}_{idx}", spec.id_prefix)
            },
            x: text_x,
            y: line_y,
            width: text_w,
            height: spec.line_height,
            text: line.display.clone(),
            font_size: spec.font_size,
            bold: false,
            color: t.text,
            align: TextAlign::Left,
            z_layer: spec.z_layer,
        });
    }

    if spec.focused {
        let (caret_row, caret_col) = layout.byte_to_visual(editor.cursor());
        let max_vis_idx = spec.max_visible_lines.saturating_sub(1);
        let vis_row = caret_row.saturating_sub(start_row).min(max_vis_idx);
        let caret_x =
            (text_x + (caret_col as f64) * spec.cell_width).min((text_right - 2.0).max(text_x));
        let caret_y = text_y + (vis_row as f64) * spec.line_height + 1.5;
        let caret_h = (spec.line_height - 3.0).clamp(8.0, (text_bottom - caret_y).max(0.0));
        if caret_y + 6.0 <= text_bottom && caret_h > 0.0 {
            scene.push_quad(
                SceneQuad::new(
                    format!("{}_caret", spec.id_prefix),
                    "decoration",
                    caret_x,
                    caret_y,
                    2.0,
                    caret_h,
                    t.accent,
                )
                .with_z_layer(spec.z_layer),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_wrap_breaks_at_spaces_respects_newlines_and_falls_back_on_long_words() {
        let ed = TextEditor::with_text("hello world\nshort\nabcdefghijklmno");
        let layout = ed.layout(10);
        let texts: Vec<&str> = layout.lines().iter().map(|l| l.display.as_str()).collect();
        assert_eq!(
            texts,
            vec!["hello", "world", "short", "abcdefghij", "klmno"]
        );
        for line in layout.lines() {
            assert!(
                line.visual_cols <= 10,
                "wrapped line '{}' exceeded max_cols 10",
                line.display
            );
        }
    }

    #[test]
    fn bidirectional_mapping_handles_wrapped_lines_unicode_and_tabs() {
        let ed = TextEditor::with_text("echo ⌘✓\n\tword wrap test");
        let layout = ed.layout(10);
        // Line 0: "echo ⌘✓" (7 cols)
        // Line 1: "  word" (6 cols, tab=2)
        // Line 2: "wrap test" (9 cols)
        let texts: Vec<&str> = layout.lines().iter().map(|l| l.display.as_str()).collect();
        assert_eq!(texts, vec!["echo ⌘✓", "  word", "wrap test"]);

        for (byte_idx, _) in ed.text().char_indices() {
            let (r, c) = layout.byte_to_visual(byte_idx);
            let roundtrip = layout.visual_to_byte(r, c);
            assert!(
                ed.text().is_char_boundary(roundtrip),
                "roundtrip byte {roundtrip} must be a valid char boundary"
            );
        }
        let end_vis = layout.byte_to_visual(ed.len());
        assert_eq!(end_vis, (2, 9));
        assert_eq!(layout.visual_to_byte(2, 99), ed.len());
    }

    #[test]
    fn editing_navigation_and_selection_operations_work_end_to_end() {
        let mut ed = TextEditor::with_text("alpha beta gamma");
        ed.move_word_left(false);
        assert_eq!(ed.cursor(), 11); // start of "gamma"
        ed.move_word_left(true);
        assert_eq!(ed.selected_text(), Some("beta "));
        ed.insert_str("DELTA ");
        assert_eq!(ed.text(), "alpha DELTA gamma");
        assert!(!ed.has_selection());

        ed.select_all();
        assert_eq!(ed.selected_text(), Some("alpha DELTA gamma"));
        assert_eq!(ed.cut_selection().as_deref(), Some("alpha DELTA gamma"));
        assert!(ed.is_empty());

        ed.insert_str("one two three four");
        ed.delete_word_backward();
        assert_eq!(ed.text(), "one two three ");
        ed.delete_to_line_start(40);
        assert_eq!(ed.text(), "");
    }

    #[test]
    fn vertical_navigation_preserves_preferred_col_and_signals_edges() {
        let mut ed = TextEditor::with_text("abcdefg\nhi\njklmnop");
        // Cursor at end of line 2 (col 7)
        assert_eq!(ed.layout(20).byte_to_visual(ed.cursor()), (2, 7));
        assert!(!ed.move_down(20, false));
        assert!(ed.move_up(20, false));
        assert_eq!(ed.layout(20).byte_to_visual(ed.cursor()), (1, 2)); // clamped to "hi"
        assert!(ed.move_up(20, false));
        assert_eq!(ed.layout(20).byte_to_visual(ed.cursor()), (0, 7)); // restored col 7!
        assert!(!ed.move_up(20, false));
    }

    #[test]
    fn selection_spans_double_click_triple_click_and_drag() {
        let mut ed = TextEditor::with_text("hello world again");
        let layout = ed.layout(11);
        assert_eq!(layout.line_count(), 2);
        ed.select_word_at(7);
        assert_eq!(ed.selected_text(), Some("world"));
        ed.select_line_at(7, 11);
        assert_eq!(ed.selected_text(), Some("hello world"));

        ed.click_at(0, 6, 11, false);
        ed.drag_to(1, 3, 11);
        assert_eq!(ed.selected_text(), Some("world aga"));
        let sel = ed.selection_range();
        assert!(sel.is_some());
        if let Some(range) = sel {
            assert_eq!(layout.selection_spans(range), vec![(0, 6, 11), (1, 0, 3)]);
        }
    }

    #[test]
    fn format_dropped_file_paths_quotes_only_unsafe_paths() {
        assert_eq!(format_dropped_file_paths(&[]), "");
        assert_eq!(
            format_dropped_file_paths(&["/tmp/foo_bar-1.0/test.rs".into()]),
            "/tmp/foo_bar-1.0/test.rs"
        );
        assert_eq!(
            format_dropped_file_paths(&[
                "/tmp/my file (1).png".into(),
                "/tmp/it's here.txt".into(),
                "/tmp/simple.log".into(),
            ]),
            "'/tmp/my file (1).png' '/tmp/it'\\''s here.txt' /tmp/simple.log"
        );
    }

    #[test]
    fn resolve_dropped_payload_prefers_local_files_over_urls_and_text() {
        let chosen = resolve_dropped_payload(
            vec!["/tmp/local file.txt".into()],
            vec!["sftp://dev@box/srv/remote.log".into()],
            Some("plain fallback".into()),
        );
        assert_eq!(
            chosen,
            Some(DroppedPayload::LocalFiles(vec![
                "/tmp/local file.txt".into()
            ]))
        );

        let url_chosen = resolve_dropped_payload(
            Vec::new(),
            vec!["  sftp://dev@box/srv/remote.log  ".into()],
            Some("plain fallback".into()),
        );
        assert_eq!(
            url_chosen,
            Some(DroppedPayload::RemoteUrls(vec![
                "sftp://dev@box/srv/remote.log".into()
            ]))
        );

        let text_chosen =
            resolve_dropped_payload(Vec::new(), Vec::new(), Some("host:/var/log/app.log".into()));
        assert_eq!(
            text_chosen,
            Some(DroppedPayload::PlainText("host:/var/log/app.log".into()))
        );

        assert_eq!(
            resolve_dropped_payload(Vec::new(), Vec::new(), Some("  \r\n\t ".into())),
            None
        );
    }

    #[test]
    fn format_dropped_payload_handles_remote_urls_host_paths_file_urls_and_plain_text() {
        let sftp = format_dropped_payload(&DroppedPayload::RemoteUrls(vec![
            "sftp://deploy@prod.example.com/var/log/app.log".into(),
            "ssh://dev@10.0.0.5:2222/srv/my repo".into(),
            "https://example.com/search?q=a&b=1".into(),
            "file:///tmp/hello%20world.txt".into(),
        ]));
        assert_eq!(
            sftp,
            Some(FormattedDrop {
                text: "sftp://deploy@prod.example.com/var/log/app.log 'ssh://dev@10.0.0.5:2222/srv/my repo' 'https://example.com/search?q=a&b=1' '/tmp/hello world.txt'".into(),
                is_path_like: true,
                item_count: 4,
            })
        );

        let remote_path = format_dropped_payload(&DroppedPayload::PlainText(
            "prod-box:/var/log/nginx.log\nubuntu@10.0.0.5:/srv/my report.pdf\n".into(),
        ));
        assert_eq!(
            remote_path,
            Some(FormattedDrop {
                text: "prod-box:/var/log/nginx.log 'ubuntu@10.0.0.5:/srv/my report.pdf'".into(),
                is_path_like: true,
                item_count: 2,
            })
        );

        let abs_path =
            format_dropped_payload(&DroppedPayload::PlainText("/var/tmp/report (1).txt".into()));
        assert_eq!(
            abs_path,
            Some(FormattedDrop {
                text: "'/var/tmp/report (1).txt'".into(),
                is_path_like: true,
                item_count: 1,
            })
        );
        let slash_cmd =
            format_dropped_payload(&DroppedPayload::PlainText("/status check\r\n".into()));
        assert_eq!(
            slash_cmd,
            Some(FormattedDrop {
                text: "/status check".into(),
                is_path_like: false,
                item_count: 1,
            })
        );

        let plain = format_dropped_payload(&DroppedPayload::PlainText(
            "cargo test \x1b[31m--workspace\0\n".into(),
        ));
        assert_eq!(
            plain,
            Some(FormattedDrop {
                text: "cargo test [31m--workspace".into(),
                is_path_like: false,
                item_count: 1,
            })
        );

        // Multi-byte UTF-8 whose byte 7 falls mid-char must never panic in `decode_file_url`.
        let utf8_plain = format_dropped_payload(&DroppedPayload::PlainText("éééé".into()));
        assert_eq!(
            utf8_plain,
            Some(FormattedDrop {
                text: "éééé".into(),
                is_path_like: false,
                item_count: 1,
            })
        );

        // IPv6 bracketed host:/path, CR-delimited URLs, and percent-encoded control bytes in file://.
        let ipv6 =
            format_dropped_payload(&DroppedPayload::PlainText("[::1]:/srv/my file.txt".into()));
        assert_eq!(
            ipv6,
            Some(FormattedDrop {
                text: "'[::1]:/srv/my file.txt'".into(),
                is_path_like: true,
                item_count: 1,
            })
        );
        let cr_urls =
            resolve_dropped_payload(Vec::new(), vec!["sftp://a/1\rsftp://b/2".into()], None);
        assert_eq!(
            cr_urls,
            Some(DroppedPayload::RemoteUrls(vec![
                "sftp://a/1".into(),
                "sftp://b/2".into(),
            ]))
        );
        let crafted_file = format_dropped_payload(&DroppedPayload::RemoteUrls(vec![
            "file:///tmp/safe%1B%0A%00name.txt".into(),
        ]));
        assert_eq!(
            crafted_file,
            Some(FormattedDrop {
                text: "/tmp/safename.txt".into(),
                is_path_like: true,
                item_count: 1,
            })
        );
    }

    #[test]
    fn dropped_nonexistent_downloads_path_formats_without_touching_filesystem() {
        let path = "/nonexistent/Downloads/Screenshot 2026-12-21.png";
        let payload = resolve_dropped_payload(vec![path.to_owned()], Vec::new(), None);
        assert_eq!(
            payload,
            Some(DroppedPayload::LocalFiles(vec![path.to_owned()]))
        );
        let formatted = payload.as_ref().and_then(format_dropped_payload);
        assert_eq!(
            formatted,
            Some(FormattedDrop {
                text: "'/nonexistent/Downloads/Screenshot 2026-12-21.png'".to_owned(),
                is_path_like: true,
                item_count: 1,
            })
        );
        assert_eq!(
            decode_file_url("file:///nonexistent/Downloads/Screenshot%202026-12-21.png"),
            Some(path.to_owned())
        );
        assert_eq!(decode_file_url("file:///.file/id=6571367.12345678"), None);
    }
}
