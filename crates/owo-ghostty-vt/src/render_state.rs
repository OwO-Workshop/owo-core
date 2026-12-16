//! Safe `Send + !Sync` RAII [`GhosttyRenderState`] and `!Send + !Sync` lifetime-checked iterators
//! ([`RowIterator<'a>`], [`CellIterator<'a>`], [`RenderImageIterator<'a>`]) over
//! `<ghostty/vt/render.h>`.

use std::ffi::{c_int, c_void};
use std::marker::PhantomData;
use std::ptr;

use crate::kitty_graphics::{ImageLayer, KittyPlacementKind};
use crate::osc::validate_hyperlink_uri;
use crate::sys;
use crate::terminal::GhosttyTerminal;
use crate::{
    check_result, CellAttrs, CellView, CursorShape, CursorState, Rgb, UnderlineStyle, VtColor,
    VtDamage, VtError, VtLineDamage,
};

/// Global dirty state reported by [`GhosttyRenderState::dirty`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenderDirty {
    Clean,
    Partial,
    Full,
}

impl RenderDirty {
    fn from_raw(raw: sys::GhosttyRenderStateDirty) -> Self {
        match raw {
            sys::GHOSTTY_RENDER_STATE_DIRTY_FALSE => Self::Clean,
            sys::GHOSTTY_RENDER_STATE_DIRTY_PARTIAL => Self::Partial,
            _ => Self::Full,
        }
    }
}

/// Snapshot of an image placement ready to draw from [`GhosttyRenderState::image_placements`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderImagePlacement {
    pub image_id: u32,
    pub image_generation: u64,
    pub placement_id: u32,
    pub kind: KittyPlacementKind,
    pub layer: ImageLayer,
    pub z_index: i32,
    pub viewport_col: i32,
    pub viewport_row: i32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub cell_offset_x: u32,
    pub cell_offset_y: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
}

/// Snapshot of colors held by a [`GhosttyRenderState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderColors {
    pub background: Rgb,
    pub foreground: Rgb,
    pub cursor: Option<Rgb>,
    pub palette: [Rgb; 256],
}

/// Row-local selection range in inclusive column coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowSelectionRange {
    pub start_col: u16,
    pub end_col: u16,
}

/// Safe `Send + !Sync` RAII handle to `GhosttyRenderState`.
///
/// All row, cell, and image iterators borrow `&self`, making it impossible at compile time to
/// call [`Self::update`] while any iterator is still alive.
pub struct GhosttyRenderState {
    raw: sys::GhosttyRenderState,
    _not_send_sync: PhantomData<*mut ()>,
}

// SAFETY: `GhosttyRenderState` exclusively owns its heap-allocated C handle (`ghostty_render_state_new`)
// with zero thread-local state. Moving ownership across threads is safe; `!Sync` is preserved via
// `PhantomData<*mut ()>` so concurrent shared access across threads remains forbidden.
unsafe impl Send for GhosttyRenderState {}

impl GhosttyRenderState {
    pub fn new() -> Result<Self, VtError> {
        let mut raw: sys::GhosttyRenderState = ptr::null_mut();
        // SAFETY: NULL selects Ghostty's default allocator; out-pointer is valid.
        check_result(unsafe { sys::ghostty_render_state_new(ptr::null(), &mut raw) })?;
        Ok(Self {
            raw,
            _not_send_sync: PhantomData,
        })
    }

    /// Updates this render state snapshot from `terminal`, consuming terminal dirty state.
    ///
    /// Requires `&mut GhosttyTerminal` because `ghostty_render_state_update` mutates `terminal`'s
    /// internal dirty bits and may decompress scrollback pages.
    pub fn update(&mut self, terminal: &mut GhosttyTerminal) -> Result<(), VtError> {
        self.update_raw(terminal.raw())
    }

    pub(crate) fn update_raw(&mut self, terminal: sys::GhosttyTerminal) -> Result<(), VtError> {
        // SAFETY: Both handles are live and exclusively borrowed (`&mut self`, `&mut GhosttyTerminal`),
        // guaranteeing no iterators currently borrow `self`.
        check_result(unsafe { sys::ghostty_render_state_update(self.raw, terminal) })
    }

    /// Marks global and per-row dirty flags as consumed.
    pub fn clean(&mut self) -> Result<(), VtError> {
        // SAFETY: `self.raw` is live and exclusively borrowed.
        check_result(unsafe { sys::ghostty_render_state_clean(self.raw) })
    }

    #[must_use]
    pub fn cols(&self) -> u16 {
        self.get_val(sys::GHOSTTY_RENDER_STATE_DATA_COLS)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn rows(&self) -> u16 {
        self.get_val(sys::GHOSTTY_RENDER_STATE_DATA_ROWS)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn dirty(&self) -> RenderDirty {
        self.get_val::<sys::GhosttyRenderStateDirty>(sys::GHOSTTY_RENDER_STATE_DATA_DIRTY)
            .map_or(RenderDirty::Full, RenderDirty::from_raw)
    }

    #[must_use]
    pub fn image_placements_generation(&self) -> u64 {
        self.get_val(sys::GHOSTTY_RENDER_STATE_DATA_IMAGE_PLACEMENTS_GENERATION)
            .unwrap_or(0)
    }

    /// Reads the render state's active foreground, background, optional cursor, and 256-color palette.
    pub fn colors(&self) -> Result<RenderColors, VtError> {
        let mut raw = sys::GhosttyRenderStateColors::default();
        // SAFETY: Sized struct initialized with exact `size_of::<GhosttyRenderStateColors>()`.
        check_result(unsafe {
            sys::ghostty_render_state_get(
                self.raw,
                sys::GHOSTTY_RENDER_STATE_DATA_COLORS,
                (&raw mut raw).cast::<c_void>(),
            )
        })?;
        let palette = std::array::from_fn(|i| Rgb::from_raw(raw.palette[i]));
        Ok(RenderColors {
            background: Rgb::from_raw(raw.background),
            foreground: Rgb::from_raw(raw.foreground),
            cursor: raw.cursor_has_value.then(|| Rgb::from_raw(raw.cursor)),
            palette,
        })
    }

    /// Reads the cursor snapshot captured in the most recent [`Self::update`].
    ///
    /// Aligns `CursorState::wide` with [`GhosttyTerminal::cursor`] (`true` when the cell under
    /// the cursor is a 2-column wide character head).
    pub fn cursor(&self) -> Result<CursorState, VtError> {
        let mut raw = sys::GhosttyRenderStateCursor::default();
        // SAFETY: Sized struct initialized with exact `size_of::<GhosttyRenderStateCursor>()`.
        check_result(unsafe {
            sys::ghostty_render_state_get(
                self.raw,
                sys::GHOSTTY_RENDER_STATE_DATA_CURSOR,
                (&raw mut raw).cast::<c_void>(),
            )
        })?;
        let shape = cursor_style_to_owo(raw.visual_style);
        let visible = raw.visible && raw.viewport_has_value && shape != CursorShape::Hidden;
        let row = if raw.viewport_has_value {
            raw.viewport_y
        } else {
            0
        };
        let col = if raw.viewport_has_value {
            raw.viewport_x
        } else {
            0
        };
        let wide = raw.viewport_has_value && self.is_viewport_cell_wide(col, row);
        Ok(CursorState {
            row,
            col,
            shape,
            visible,
            wide,
            blinking: raw.blinking,
        })
    }

    fn is_viewport_cell_wide(&self, col: u16, row: u16) -> bool {
        let Ok(mut riter) = self.row_iterator() else {
            return false;
        };
        let mut cur_y = 0u16;
        while riter.advance() {
            if cur_y == row {
                let Ok(cells) = riter.cells() else {
                    return false;
                };
                // SAFETY: `cells.raw` is populated; selects `col` directly in O(1).
                if unsafe { sys::ghostty_render_state_row_cells_select(cells.raw, col) }
                    != sys::GHOSTTY_SUCCESS
                {
                    return false;
                }
                let mut raw_cell: sys::GhosttyCell = 0;
                // SAFETY: Positioned on `col`; out-pointer matches `GhosttyCell*`.
                let rc = unsafe {
                    sys::ghostty_render_state_row_cells_get(
                        cells.raw,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW,
                        (&raw mut raw_cell).cast::<c_void>(),
                    )
                };
                return rc == sys::GHOSTTY_SUCCESS && cell_width_from_raw(raw_cell) == 2;
            }
            cur_y = cur_y.saturating_add(1);
        }
        false
    }

    /// Creates a lifetime-checked [`RowIterator<'_>`] over every captured viewport row.
    pub fn row_iterator(&self) -> Result<RowIterator<'_>, VtError> {
        RowIterator::new(self)
    }

    /// Collects current viewport damage (converting Ghostty dirty state into Seam-1 [`VtDamage`]).
    pub fn collect_damage(&self) -> Result<VtDamage, VtError> {
        match self.dirty() {
            RenderDirty::Clean => Ok(VtDamage::Partial(Vec::new())),
            RenderDirty::Full => Ok(VtDamage::Full),
            RenderDirty::Partial => {
                let cols = self.cols();
                let right_col = cols.saturating_sub(1);
                let mut iter = self.row_iterator()?;
                let mut lines = Vec::new();
                while let Some(row_y) = iter.next_dirty() {
                    lines.push(VtLineDamage {
                        row: row_y,
                        left_col: 0,
                        right_col,
                    });
                }
                Ok(VtDamage::Partial(lines))
            }
        }
    }

    /// Single-pass `O(rows * cols)` visitor over every captured viewport row and cell.
    ///
    /// Prefer this (or [`Self::row_iterator`]) for full-frame rendering over repeated calls to
    /// [`Self::visit_visible_row`].
    pub fn visit_visible_rows(
        &self,
        terminal: Option<&GhosttyTerminal>,
        f: &mut dyn FnMut(usize, CellView<'_>),
    ) -> Result<(), VtError> {
        let cols = usize::from(self.cols());
        let mut row_iter = self.row_iterator()?;
        let mut vis_row = 0usize;
        while row_iter.advance() {
            let wrapped = row_iter.is_wrapped();
            let mut cell_iter = row_iter.cells()?;
            cell_iter.visit_all(cols, wrapped, vis_row as u32, terminal, &mut |cell| {
                f(vis_row, cell);
            });
            vis_row += 1;
        }
        Ok(())
    }

    /// Visits every cell in a single 0-based visible row `vis_row` with zero-copy borrowed slices.
    ///
    /// Note: walks rows `0..=vis_row` per call (`O(rows^2)` if called inside a `0..rows` loop);
    /// use [`Self::visit_visible_rows`] or [`Self::row_iterator`] for full-frame rendering.
    pub fn visit_visible_row(
        &self,
        vis_row: usize,
        terminal: Option<&GhosttyTerminal>,
        f: &mut dyn FnMut(CellView<'_>),
    ) -> Result<bool, VtError> {
        let rows = usize::from(self.rows());
        let cols = usize::from(self.cols());
        if vis_row >= rows {
            return Ok(false);
        }

        let mut row_iter = self.row_iterator()?;
        let mut current = 0usize;
        while row_iter.advance() {
            if current == vis_row {
                let wrapped = row_iter.is_wrapped();
                let mut cell_iter = row_iter.cells()?;
                cell_iter.visit_all(cols, wrapped, vis_row as u32, terminal, f);
                return Ok(true);
            }
            current += 1;
        }
        Ok(false)
    }

    /// Returns a lifetime-checked iterator over image placements captured by the last [`Self::update`].
    pub fn image_iterator(&self) -> Result<RenderImageIterator<'_>, VtError> {
        RenderImageIterator::new(self)
    }

    /// Collects all render-state image placements sorted in draw order (`layer`, then `z_index`).
    pub fn image_placements(&self) -> Result<Vec<RenderImagePlacement>, VtError> {
        let mut iter = self.image_iterator()?;
        let mut out = Vec::new();
        while let Some(item) = iter.next_placement() {
            out.push(item);
        }
        out.sort_by_key(|p| (p.layer, p.z_index));
        Ok(out)
    }

    fn get_val<T: Default>(&self, key: sys::GhosttyRenderStateData) -> Option<T> {
        let mut val = T::default();
        // SAFETY: Caller matches `T` to `key` per `<ghostty/vt/render.h>`.
        let rc = unsafe {
            sys::ghostty_render_state_get(self.raw, key, (&raw mut val).cast::<c_void>())
        };
        (rc == sys::GHOSTTY_SUCCESS).then_some(val)
    }
}

impl Drop for GhosttyRenderState {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated by `ghostty_render_state_new`.
        unsafe { sys::ghostty_render_state_free(self.raw) };
    }
}

/// Lifetime-checked iterator over rows in a [`GhosttyRenderState`].
pub struct RowIterator<'a> {
    raw: sys::GhosttyRenderStateRowIterator,
    _state: PhantomData<&'a GhosttyRenderState>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> RowIterator<'a> {
    fn new(state: &'a GhosttyRenderState) -> Result<Self, VtError> {
        let mut raw: sys::GhosttyRenderStateRowIterator = ptr::null_mut();
        // SAFETY: NULL selects default allocator; out-pointer is valid.
        check_result(unsafe { sys::ghostty_render_state_row_iterator_new(ptr::null(), &mut raw) })?;

        // SAFETY: Populates `raw` with borrowed iteration state into `state` (valid for `'a`).
        if let Err(err) = check_result(unsafe {
            sys::ghostty_render_state_get(
                state.raw,
                sys::GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                (&raw mut raw).cast::<c_void>(),
            )
        }) {
            // SAFETY: Free allocated iterator handle before returning error.
            unsafe { sys::ghostty_render_state_row_iterator_free(raw) };
            return Err(err);
        }

        Ok(Self {
            raw,
            _state: PhantomData,
            _not_send_sync: PhantomData,
        })
    }

    pub fn advance(&mut self) -> bool {
        // SAFETY: `self.raw` is populated and `state` is immutably borrowed for `'a`.
        unsafe { sys::ghostty_render_state_row_iterator_next(self.raw) }
    }

    pub fn next_dirty(&mut self) -> Option<u16> {
        let mut y = 0u16;
        // SAFETY: `self.raw` is populated and out-pointer is valid.
        if unsafe { sys::ghostty_render_state_row_iterator_next_dirty(self.raw, &mut y) } {
            Some(y)
        } else {
            None
        }
    }

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.get_val(sys::GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn is_wrapped(&self) -> bool {
        let Some(raw_row): Option<sys::GhosttyRow> =
            self.get_val(sys::GHOSTTY_RENDER_STATE_ROW_DATA_RAW)
        else {
            return false;
        };
        let mut wrapped = false;
        // SAFETY: Out-pointer matches `bool*`.
        let rc = unsafe {
            sys::ghostty_row_get(
                raw_row,
                sys::GHOSTTY_ROW_DATA_WRAP,
                (&raw mut wrapped).cast::<c_void>(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && wrapped
    }

    #[must_use]
    pub fn viewport_y(&self) -> Option<i32> {
        self.get_val(sys::GHOSTTY_RENDER_STATE_ROW_DATA_VIEWPORT_Y)
    }

    #[must_use]
    pub fn selection(&self) -> Option<RowSelectionRange> {
        let mut sel = sys::GhosttyRenderStateRowSelection::default();
        // SAFETY: Sized struct initialized with exact `size_of::<GhosttyRenderStateRowSelection>()`.
        let rc = unsafe {
            sys::ghostty_render_state_row_get(
                self.raw,
                sys::GHOSTTY_RENDER_STATE_ROW_DATA_SELECTION,
                (&raw mut sel).cast::<c_void>(),
            )
        };
        (rc == sys::GHOSTTY_SUCCESS).then_some(RowSelectionRange {
            start_col: sel.start_x,
            end_col: sel.end_x,
        })
    }

    pub fn cells(&self) -> Result<CellIterator<'_>, VtError> {
        CellIterator::new(self)
    }

    fn get_val<T: Default>(&self, key: sys::GhosttyRenderStateRowData) -> Option<T> {
        let mut val = T::default();
        // SAFETY: Caller matches `T` to `key` per `<ghostty/vt/render.h>`.
        let rc = unsafe {
            sys::ghostty_render_state_row_get(self.raw, key, (&raw mut val).cast::<c_void>())
        };
        (rc == sys::GHOSTTY_SUCCESS).then_some(val)
    }
}

impl Drop for RowIterator<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated by `ghostty_render_state_row_iterator_new`.
        unsafe { sys::ghostty_render_state_row_iterator_free(self.raw) };
    }
}

/// Lifetime-checked iterator over cells of one row in a [`GhosttyRenderState`].
pub struct CellIterator<'a> {
    raw: sys::GhosttyRenderStateRowCells,
    _row: PhantomData<&'a RowIterator<'a>>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> CellIterator<'a> {
    fn new(row: &'a RowIterator<'_>) -> Result<Self, VtError> {
        let mut raw: sys::GhosttyRenderStateRowCells = ptr::null_mut();
        // SAFETY: NULL selects default allocator; out-pointer is valid.
        check_result(unsafe { sys::ghostty_render_state_row_cells_new(ptr::null(), &mut raw) })?;

        // SAFETY: Populates `raw` with cell state borrowed from `row` for lifetime `'a`.
        if let Err(err) = check_result(unsafe {
            sys::ghostty_render_state_row_get(
                row.raw,
                sys::GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,
                (&raw mut raw).cast::<c_void>(),
            )
        }) {
            // SAFETY: Free allocated handle before returning error.
            unsafe { sys::ghostty_render_state_row_cells_free(raw) };
            return Err(err);
        }

        Ok(Self {
            raw,
            _row: PhantomData,
            _not_send_sync: PhantomData,
        })
    }

    pub fn advance(&mut self) -> bool {
        // SAFETY: `self.raw` is populated and parent row/state are borrowed for `'a`.
        unsafe { sys::ghostty_render_state_row_cells_next(self.raw) }
    }

    fn get_val<T: Default>(&self, key: sys::GhosttyRenderStateRowCellsData) -> Option<T> {
        let mut val = T::default();
        // SAFETY: Caller matches `T` to `key` per `<ghostty/vt/render.h>`.
        let rc = unsafe {
            sys::ghostty_render_state_row_cells_get(self.raw, key, (&raw mut val).cast::<c_void>())
        };
        (rc == sys::GHOSTTY_SUCCESS).then_some(val)
    }

    /// Visits every cell in the row sequentially, invoking `f` with zero-copy slices.
    pub fn visit_all(
        &mut self,
        cols: usize,
        row_wrapped: bool,
        viewport_row: u32,
        terminal: Option<&GhosttyTerminal>,
        f: &mut dyn FnMut(CellView<'_>),
    ) {
        let mut col: u16 = 0;
        let mut stack_cps = [0u32; 16];
        let mut heap_cps: Vec<u32> = Vec::new();
        let mut zw_buf: Vec<char> = Vec::new();
        let mut uri_buf: Vec<u8> = Vec::new();

        while self.advance() {
            let raw_cell: sys::GhosttyCell = self
                .get_val(sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW)
                .unwrap_or(0);
            let width = cell_width_from_raw(raw_cell);
            let style: sys::GhosttyStyle = self
                .get_val(sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE)
                .unwrap_or_default();
            let resolved_fg = self
                .get_val::<sys::GhosttyColorRgb>(sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR)
                .map(Rgb::from_raw);
            let resolved_bg = self
                .get_val::<sys::GhosttyColorRgb>(sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR)
                .map(Rgb::from_raw);
            let selected = self
                .get_val::<bool>(sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_SELECTED)
                .unwrap_or(false);

            let cells_raw = self.raw;
            let (ch, zw_slice) = read_graphemes_with(
                &mut stack_cps,
                &mut heap_cps,
                &mut zw_buf,
                |ptr, cap, len| {
                    let mut cp_buf = sys::GhosttyCodepointBuffer { ptr, cap, len: 0 };
                    // SAFETY: `cells_raw` is positioned on a cell; `ptr` holds `cap` `u32` elements.
                    let rc = unsafe {
                        sys::ghostty_render_state_row_cells_get(
                            cells_raw,
                            sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF,
                            (&raw mut cp_buf).cast::<c_void>(),
                        )
                    };
                    *len = cp_buf.len;
                    rc
                },
            );

            let soft_wrap = row_wrapped && (usize::from(col) + 1 == cols);
            let attrs = decode_cell_attrs(raw_cell, &style, soft_wrap);
            let hyperlink_uri =
                resolve_cell_hyperlink(raw_cell, terminal, col, viewport_row, &mut uri_buf);

            f(CellView {
                col,
                width,
                ch,
                zerowidth: zw_slice,
                attrs,
                resolved_fg,
                resolved_bg,
                hyperlink_uri,
                selected,
            });
            col = col.saturating_add(1);
        }
    }
}

impl Drop for CellIterator<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated by `ghostty_render_state_row_cells_new`.
        unsafe { sys::ghostty_render_state_row_cells_free(self.raw) };
    }
}

/// Lifetime-checked iterator over image placements in a [`GhosttyRenderState`].
pub struct RenderImageIterator<'a> {
    raw: sys::GhosttyRenderStateImageIterator,
    _state: PhantomData<&'a GhosttyRenderState>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> RenderImageIterator<'a> {
    fn new(state: &'a GhosttyRenderState) -> Result<Self, VtError> {
        let mut raw: sys::GhosttyRenderStateImageIterator = ptr::null_mut();
        // SAFETY: NULL selects default allocator; out-pointer is valid.
        check_result(unsafe {
            sys::ghostty_render_state_image_iterator_new(ptr::null(), &mut raw)
        })?;

        // SAFETY: Populates `raw` with borrowed iteration state into `state` for lifetime `'a`.
        if let Err(err) = check_result(unsafe {
            sys::ghostty_render_state_get(
                state.raw,
                sys::GHOSTTY_RENDER_STATE_DATA_IMAGE_ITERATOR,
                (&raw mut raw).cast::<c_void>(),
            )
        }) {
            // SAFETY: Free handle before returning error.
            unsafe { sys::ghostty_render_state_image_iterator_free(raw) };
            return Err(err);
        }

        Ok(Self {
            raw,
            _state: PhantomData,
            _not_send_sync: PhantomData,
        })
    }

    fn get_val<T: Default>(&self, key: sys::GhosttyRenderStateImageData) -> Option<T> {
        let mut val = T::default();
        // SAFETY: Caller matches `T` to `key` per `<ghostty/vt/render.h>`.
        let rc = unsafe {
            sys::ghostty_render_state_image_get(self.raw, key, (&raw mut val).cast::<c_void>())
        };
        (rc == sys::GHOSTTY_SUCCESS).then_some(val)
    }

    /// Advances to the next supported image placement.
    pub fn next_placement(&mut self) -> Option<RenderImagePlacement> {
        // SAFETY: `self.raw` is populated and `state` is borrowed for `'a`.
        while unsafe { sys::ghostty_render_state_image_iterator_next(self.raw) } {
            let protocol: sys::GhosttyImageProtocol =
                self.get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_PROTOCOL)?;
            if protocol != sys::GHOSTTY_IMAGE_PROTOCOL_KITTY {
                continue;
            }

            let raw_kind: sys::GhosttyRenderStateKittyPlacementKind = self
                .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_KITTY_KIND)
                .unwrap_or(sys::GHOSTTY_RENDER_STATE_KITTY_PLACEMENT_KIND_FIXED);
            let raw_layer: sys::GhosttyImageLayer = self
                .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_LAYER)
                .unwrap_or(sys::GHOSTTY_IMAGE_LAYER_ABOVE_TEXT);

            return Some(RenderImagePlacement {
                image_id: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_ID)
                    .unwrap_or(0),
                image_generation: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_GENERATION)
                    .unwrap_or(0),
                placement_id: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_KITTY_PLACEMENT_ID)
                    .unwrap_or(0),
                kind: KittyPlacementKind::from_raw(raw_kind).unwrap_or(KittyPlacementKind::Fixed),
                layer: ImageLayer::from_raw(raw_layer).unwrap_or(ImageLayer::AboveText),
                z_index: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_Z)
                    .unwrap_or(0),
                viewport_col: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_COL)
                    .unwrap_or(0),
                viewport_row: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_ROW)
                    .unwrap_or(0),
                grid_cols: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_GRID_COLS)
                    .unwrap_or(0),
                grid_rows: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_GRID_ROWS)
                    .unwrap_or(0),
                cell_offset_x: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_X)
                    .unwrap_or(0),
                cell_offset_y: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_Y)
                    .unwrap_or(0),
                pixel_width: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_WIDTH)
                    .unwrap_or(0),
                pixel_height: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_HEIGHT)
                    .unwrap_or(0),
                source_x: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_X)
                    .unwrap_or(0),
                source_y: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_Y)
                    .unwrap_or(0),
                source_width: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_WIDTH)
                    .unwrap_or(0),
                source_height: self
                    .get_val(sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_HEIGHT)
                    .unwrap_or(0),
            });
        }
        None
    }
}

impl Drop for RenderImageIterator<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated by `ghostty_render_state_image_iterator_new`.
        unsafe { sys::ghostty_render_state_image_iterator_free(self.raw) };
    }
}

// ---- Shared decoding helpers ----

pub(crate) fn cursor_style_to_owo(raw: sys::GhosttyCursorStyle) -> CursorShape {
    match raw {
        sys::GHOSTTY_CURSOR_STYLE_BAR => CursorShape::Beam,
        sys::GHOSTTY_CURSOR_STYLE_UNDERLINE => CursorShape::Underline,
        sys::GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW => CursorShape::HollowBlock,
        _ => CursorShape::Block,
    }
}

pub(crate) fn cell_width_from_raw(raw_cell: sys::GhosttyCell) -> u8 {
    let mut wide: sys::GhosttyCellWide = sys::GHOSTTY_CELL_WIDE_NARROW;
    // SAFETY: `raw_cell` is a valid packed cell; out-pointer matches `GhosttyCellWide*`.
    let rc = unsafe {
        sys::ghostty_cell_get(
            raw_cell,
            sys::GHOSTTY_CELL_DATA_WIDE,
            (&raw mut wide).cast::<c_void>(),
        )
    };
    if rc != sys::GHOSTTY_SUCCESS {
        return 1;
    }
    match wide {
        sys::GHOSTTY_CELL_WIDE_WIDE => 2,
        sys::GHOSTTY_CELL_WIDE_SPACER_TAIL | sys::GHOSTTY_CELL_WIDE_SPACER_HEAD => 0,
        _ => 1,
    }
}

fn style_color_to_vt(color: sys::GhosttyStyleColor) -> Option<VtColor> {
    match color.tag {
        sys::GHOSTTY_STYLE_COLOR_PALETTE => {
            // SAFETY: `tag == PALETTE` selects the `palette` union arm.
            Some(VtColor::Indexed(unsafe { color.value.palette }))
        }
        sys::GHOSTTY_STYLE_COLOR_RGB => {
            // SAFETY: `tag == RGB` selects the `rgb` union arm.
            let rgb = unsafe { color.value.rgb };
            Some(VtColor::Rgb(Rgb::from_raw(rgb)))
        }
        _ => None,
    }
}

pub(crate) fn decode_cell_attrs(
    raw_cell: sys::GhosttyCell,
    style: &sys::GhosttyStyle,
    soft_wrap: bool,
) -> CellAttrs {
    let fg = style_color_to_vt(style.fg_color);
    let mut bg = style_color_to_vt(style.bg_color);
    if bg.is_none() {
        let mut tag: sys::GhosttyCellContentTag = sys::GHOSTTY_CELL_CONTENT_CODEPOINT;
        // SAFETY: Out-pointer matches `GhosttyCellContentTag*`.
        if unsafe {
            sys::ghostty_cell_get(
                raw_cell,
                sys::GHOSTTY_CELL_DATA_CONTENT_TAG,
                (&raw mut tag).cast::<c_void>(),
            )
        } == sys::GHOSTTY_SUCCESS
        {
            match tag {
                sys::GHOSTTY_CELL_CONTENT_BG_COLOR_PALETTE => {
                    let mut idx: sys::GhosttyColorPaletteIndex = 0;
                    // SAFETY: Out-pointer matches `uint8_t*`.
                    if unsafe {
                        sys::ghostty_cell_get(
                            raw_cell,
                            sys::GHOSTTY_CELL_DATA_COLOR_PALETTE,
                            (&raw mut idx).cast::<c_void>(),
                        )
                    } == sys::GHOSTTY_SUCCESS
                    {
                        bg = Some(VtColor::Indexed(idx));
                    }
                }
                sys::GHOSTTY_CELL_CONTENT_BG_COLOR_RGB => {
                    let mut rgb = sys::GhosttyColorRgb::default();
                    // SAFETY: Out-pointer matches `GhosttyColorRgb*`.
                    if unsafe {
                        sys::ghostty_cell_get(
                            raw_cell,
                            sys::GHOSTTY_CELL_DATA_COLOR_RGB,
                            (&raw mut rgb).cast::<c_void>(),
                        )
                    } == sys::GHOSTTY_SUCCESS
                    {
                        bg = Some(VtColor::Rgb(Rgb::from_raw(rgb)));
                    }
                }
                _ => {}
            }
        }
    }

    let underline_color = style_color_to_vt(style.underline_color);
    let underline_raw = ((style.flags & sys::GHOSTTY_STYLE_UNDERLINE_MASK)
        >> sys::GHOSTTY_STYLE_UNDERLINE_SHIFT) as c_int;
    let underline = match underline_raw {
        sys::GHOSTTY_SGR_UNDERLINE_SINGLE => UnderlineStyle::Single,
        sys::GHOSTTY_SGR_UNDERLINE_DOUBLE => UnderlineStyle::Double,
        sys::GHOSTTY_SGR_UNDERLINE_CURLY => UnderlineStyle::Curly,
        sys::GHOSTTY_SGR_UNDERLINE_DOTTED => UnderlineStyle::Dotted,
        sys::GHOSTTY_SGR_UNDERLINE_DASHED => UnderlineStyle::Dashed,
        _ => UnderlineStyle::None,
    };

    CellAttrs {
        fg,
        bg,
        underline_color,
        underline,
        bold: (style.flags & sys::GHOSTTY_STYLE_FLAG_BOLD) != 0,
        dim: (style.flags & sys::GHOSTTY_STYLE_FLAG_FAINT) != 0,
        italic: (style.flags & sys::GHOSTTY_STYLE_FLAG_ITALIC) != 0,
        strikethrough: (style.flags & sys::GHOSTTY_STYLE_FLAG_STRIKETHROUGH) != 0,
        hidden: (style.flags & sys::GHOSTTY_STYLE_FLAG_INVISIBLE) != 0,
        inverse: (style.flags & sys::GHOSTTY_STYLE_FLAG_INVERSE) != 0,
        soft_wrap,
    }
}

pub(crate) fn read_graphemes_with<'b>(
    stack_cps: &mut [u32; 16],
    heap_cps: &mut Vec<u32>,
    zw_buf: &'b mut Vec<char>,
    mut fill: impl FnMut(*mut u32, usize, &mut usize) -> sys::GhosttyResult,
) -> (char, &'b [char]) {
    zw_buf.clear();
    let mut written = 0usize;
    let rc = fill(stack_cps.as_mut_ptr(), stack_cps.len(), &mut written);
    let slice: &[u32] = if rc == sys::GHOSTTY_SUCCESS {
        &stack_cps[..written.min(stack_cps.len())]
    } else if rc == sys::GHOSTTY_OUT_OF_SPACE && written > 0 {
        heap_cps.resize(written, 0);
        let mut written2 = 0usize;
        let rc2 = fill(heap_cps.as_mut_ptr(), heap_cps.len(), &mut written2);
        if rc2 == sys::GHOSTTY_SUCCESS {
            &heap_cps[..written2.min(heap_cps.len())]
        } else {
            &[]
        }
    } else {
        &[]
    };

    let mut chars = slice.iter().filter_map(|&cp| char::from_u32(cp));
    let Some(first) = chars.next() else {
        return (' ', &[]);
    };
    zw_buf.extend(chars);
    (first, zw_buf.as_slice())
}

fn resolve_cell_hyperlink<'b>(
    raw_cell: sys::GhosttyCell,
    terminal: Option<&GhosttyTerminal>,
    col: u16,
    viewport_row: u32,
    uri_buf: &'b mut Vec<u8>,
) -> Option<&'b str> {
    let terminal = terminal?;
    let mut has_link = false;
    // SAFETY: Out-pointer matches `bool*`.
    let rc = unsafe {
        sys::ghostty_cell_get(
            raw_cell,
            sys::GHOSTTY_CELL_DATA_HAS_HYPERLINK,
            (&raw mut has_link).cast::<c_void>(),
        )
    };
    if rc != sys::GHOSTTY_SUCCESS || !has_link {
        return None;
    }

    let mut gref = sys::GhosttyGridRef::default();
    let pt = sys::GhosttyPoint::new(sys::GHOSTTY_POINT_TAG_VIEWPORT, col, viewport_row);
    // SAFETY: `terminal.raw()` is live; `gref` does not escape this function.
    if unsafe { sys::ghostty_terminal_grid_ref(terminal.raw(), pt, &mut gref) }
        != sys::GHOSTTY_SUCCESS
    {
        return None;
    }
    read_validated_hyperlink(&gref, uri_buf)
}

pub(crate) fn read_validated_hyperlink<'b>(
    gref: &sys::GhosttyGridRef,
    uri_buf: &'b mut Vec<u8>,
) -> Option<&'b str> {
    let mut needed = 0usize;
    // SAFETY: Querying required length with NULL + 0.
    let rc = unsafe { sys::ghostty_grid_ref_hyperlink_uri(gref, ptr::null_mut(), 0, &mut needed) };
    if rc != sys::GHOSTTY_OUT_OF_SPACE || needed == 0 || needed > crate::osc::MAX_OSC_PAYLOAD_BYTES
    {
        return None;
    }
    uri_buf.resize(needed, 0);
    let mut written = 0usize;
    // SAFETY: `uri_buf` has exact `needed` capacity.
    if unsafe {
        sys::ghostty_grid_ref_hyperlink_uri(gref, uri_buf.as_mut_ptr(), uri_buf.len(), &mut written)
    } != sys::GHOSTTY_SUCCESS
    {
        return None;
    }
    uri_buf.truncate(written);
    let raw_str = std::str::from_utf8(uri_buf.as_slice()).ok()?;
    validate_hyperlink_uri(raw_str)
}
