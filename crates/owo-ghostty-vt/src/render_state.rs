//! Safe `!Send + !Sync` RAII [`GhosttyRenderState`] and lifetime-checked iterators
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

/// Safe `!Send + !Sync` RAII handle to `GhosttyRenderState`.
///
/// All row, cell, and image iterators borrow `&self`, making it impossible at compile time to
/// call [`Self::update`] while any iterator is still alive.
pub struct GhosttyRenderState {
    raw: sys::GhosttyRenderState,
    _not_send_sync: PhantomData<*mut ()>,
}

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
    pub fn update(&mut self, terminal: &GhosttyTerminal) -> Result<(), VtError> {
        self.update_raw(terminal.raw())
    }

    pub(crate) fn update_raw(&mut self, terminal: sys::GhosttyTerminal) -> Result<(), VtError> {
        // SAFETY: Both handles are live on the current thread (`!Send + !Sync`) and `&mut self`
        // guarantees no iterators currently borrow `self`.
        check_result(unsafe { sys::ghostty_render_state_update(self.raw, terminal) })
    }

    /// Marks global and per-row dirty flags as consumed.
    pub fn clean(&mut self) -> Result<(), VtError> {
        // SAFETY: `self.raw` is live and exclusively borrowed.
        check_result(unsafe { sys::ghostty_render_state_clean(self.raw) })
    }

    #[must_use]
    pub fn cols(&self) -> u16 {
        let mut cols = 0u16;
        // SAFETY: Out-pointer matches `uint16_t*`.
        let rc = unsafe {
            sys::ghostty_render_state_get(
                self.raw,
                sys::GHOSTTY_RENDER_STATE_DATA_COLS,
                (&raw mut cols).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            cols
        } else {
            0
        }
    }

    #[must_use]
    pub fn rows(&self) -> u16 {
        let mut rows = 0u16;
        // SAFETY: Out-pointer matches `uint16_t*`.
        let rc = unsafe {
            sys::ghostty_render_state_get(
                self.raw,
                sys::GHOSTTY_RENDER_STATE_DATA_ROWS,
                (&raw mut rows).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            rows
        } else {
            0
        }
    }

    #[must_use]
    pub fn dirty(&self) -> RenderDirty {
        let mut raw: sys::GhosttyRenderStateDirty = sys::GHOSTTY_RENDER_STATE_DIRTY_FALSE;
        // SAFETY: Out-pointer matches `GhosttyRenderStateDirty*`.
        let rc = unsafe {
            sys::ghostty_render_state_get(
                self.raw,
                sys::GHOSTTY_RENDER_STATE_DATA_DIRTY,
                (&raw mut raw).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            RenderDirty::from_raw(raw)
        } else {
            RenderDirty::Full
        }
    }

    #[must_use]
    pub fn image_placements_generation(&self) -> u64 {
        let mut gen = 0u64;
        // SAFETY: Out-pointer matches `uint64_t*`.
        let rc = unsafe {
            sys::ghostty_render_state_get(
                self.raw,
                sys::GHOSTTY_RENDER_STATE_DATA_IMAGE_PLACEMENTS_GENERATION,
                (&raw mut gen).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            gen
        } else {
            0
        }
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
        Ok(CursorState {
            row: if raw.viewport_has_value {
                raw.viewport_y
            } else {
                0
            },
            col: if raw.viewport_has_value {
                raw.viewport_x
            } else {
                0
            },
            shape,
            visible,
            wide: raw.viewport_has_value && raw.wide_tail,
        })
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

    /// Visits every cell in 0-based visible row `vis_row` with zero-copy borrowed slices.
    ///
    /// Pass `terminal: Some(term)` to resolve validated OSC-8 hyperlink URIs on cells where
    /// `has_hyperlink` is set; pass `None` if hyperlinks are not needed.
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

    /// Advances to the next row in viewport order (`false` at end).
    pub fn advance(&mut self) -> bool {
        // SAFETY: `self.raw` is populated and `state` is immutably borrowed for `'a`.
        unsafe { sys::ghostty_render_state_row_iterator_next(self.raw) }
    }

    /// Advances to the next dirty row, returning its 0-based viewport row index.
    pub fn next_dirty(&mut self) -> Option<u16> {
        let mut y = 0u16;
        // SAFETY: `self.raw` is populated and out-pointer is valid.
        if unsafe { sys::ghostty_render_state_row_iterator_next_dirty(self.raw, &mut y) } {
            Some(y)
        } else {
            None
        }
    }

    /// Returns whether the current row is marked dirty.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        let mut dirty = false;
        // SAFETY: Out-pointer matches `bool*`.
        let rc = unsafe {
            sys::ghostty_render_state_row_get(
                self.raw,
                sys::GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY,
                (&raw mut dirty).cast::<c_void>(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && dirty
    }

    /// Returns whether the current row soft-wraps onto the following row.
    #[must_use]
    pub fn is_wrapped(&self) -> bool {
        let mut raw_row: sys::GhosttyRow = 0;
        // SAFETY: Out-pointer matches `GhosttyRow*`.
        let rc = unsafe {
            sys::ghostty_render_state_row_get(
                self.raw,
                sys::GHOSTTY_RENDER_STATE_ROW_DATA_RAW,
                (&raw mut raw_row).cast::<c_void>(),
            )
        };
        if rc != sys::GHOSTTY_SUCCESS {
            return false;
        }
        let mut wrapped = false;
        // SAFETY: Out-pointer matches `bool*`.
        let rc2 = unsafe {
            sys::ghostty_row_get(
                raw_row,
                sys::GHOSTTY_ROW_DATA_WRAP,
                (&raw mut wrapped).cast::<c_void>(),
            )
        };
        rc2 == sys::GHOSTTY_SUCCESS && wrapped
    }

    /// Returns the row's 0-based viewport y coordinate (may be negative with overscan).
    #[must_use]
    pub fn viewport_y(&self) -> Option<i32> {
        let mut y = 0i32;
        // SAFETY: Out-pointer matches `int32_t*`.
        let rc = unsafe {
            sys::ghostty_render_state_row_get(
                self.raw,
                sys::GHOSTTY_RENDER_STATE_ROW_DATA_VIEWPORT_Y,
                (&raw mut y).cast::<c_void>(),
            )
        };
        (rc == sys::GHOSTTY_SUCCESS).then_some(y)
    }

    /// Returns the row-local selection column span if this row intersects the active selection.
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

    /// Creates a lifetime-checked [`CellIterator<'_>`] over the current row's cells.
    pub fn cells(&self) -> Result<CellIterator<'_>, VtError> {
        CellIterator::new(self)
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

    pub fn select_col(&mut self, col: u16) -> Result<(), VtError> {
        // SAFETY: `self.raw` is populated.
        check_result(unsafe { sys::ghostty_render_state_row_cells_select(self.raw, col) })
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
            let mut raw_cell: sys::GhosttyCell = 0;
            // SAFETY: Positioned on a valid cell; out-pointer matches `GhosttyCell*`.
            let _ = unsafe {
                sys::ghostty_render_state_row_cells_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW,
                    (&raw mut raw_cell).cast::<c_void>(),
                )
            };

            let width = cell_width_from_raw(raw_cell);
            let mut style = sys::GhosttyStyle::default();
            // SAFETY: Out-pointer matches `GhosttyStyle*`.
            let _ = unsafe {
                sys::ghostty_render_state_row_cells_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,
                    (&raw mut style).cast::<c_void>(),
                )
            };

            let mut resolved_fg_raw = sys::GhosttyColorRgb::default();
            let resolved_fg = if unsafe {
                sys::ghostty_render_state_row_cells_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR,
                    (&raw mut resolved_fg_raw).cast::<c_void>(),
                )
            } == sys::GHOSTTY_SUCCESS
            {
                Some(Rgb::from_raw(resolved_fg_raw))
            } else {
                None
            };

            let mut resolved_bg_raw = sys::GhosttyColorRgb::default();
            let resolved_bg = if unsafe {
                sys::ghostty_render_state_row_cells_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR,
                    (&raw mut resolved_bg_raw).cast::<c_void>(),
                )
            } == sys::GHOSTTY_SUCCESS
            {
                Some(Rgb::from_raw(resolved_bg_raw))
            } else {
                None
            };

            let mut selected = false;
            // SAFETY: Out-pointer matches `bool*`.
            let _ = unsafe {
                sys::ghostty_render_state_row_cells_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_SELECTED,
                    (&raw mut selected).cast::<c_void>(),
                )
            };

            let (ch, zw_slice) = read_cell_graphemes(
                self.raw,
                &mut stack_cps,
                &mut heap_cps,
                &mut zw_buf,
            );

            let soft_wrap = row_wrapped && (usize::from(col) + 1 == cols);
            let attrs = decode_cell_attrs(raw_cell, &style, soft_wrap);

            let hyperlink_uri = resolve_cell_hyperlink(
                raw_cell,
                terminal,
                col,
                viewport_row,
                &mut uri_buf,
            );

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

    /// Advances to the next supported image placement.
    pub fn next_placement(&mut self) -> Option<RenderImagePlacement> {
        // SAFETY: `self.raw` is populated and `state` is borrowed for `'a`.
        while unsafe { sys::ghostty_render_state_image_iterator_next(self.raw) } {
            let mut protocol: sys::GhosttyImageProtocol = -1;
            // SAFETY: Out-pointer matches `GhosttyImageProtocol*`.
            let rc = unsafe {
                sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_PROTOCOL,
                    (&raw mut protocol).cast::<c_void>(),
                )
            };
            if rc != sys::GHOSTTY_SUCCESS || protocol != sys::GHOSTTY_IMAGE_PROTOCOL_KITTY {
                continue;
            }

            let mut image_id = 0u32;
            let mut image_generation = 0u64;
            let mut placement_id = 0u32;
            let mut raw_kind: sys::GhosttyRenderStateKittyPlacementKind =
                sys::GHOSTTY_RENDER_STATE_KITTY_PLACEMENT_KIND_FIXED;
            let mut raw_layer: sys::GhosttyImageLayer = sys::GHOSTTY_IMAGE_LAYER_ABOVE_TEXT;
            let mut z_index = 0i32;
            let mut viewport_col = 0i32;
            let mut viewport_row = 0i32;
            let mut grid_cols = 0u32;
            let mut grid_rows = 0u32;
            let mut cell_offset_x = 0u32;
            let mut cell_offset_y = 0u32;
            let mut pixel_width = 0u32;
            let mut pixel_height = 0u32;
            let mut source_x = 0u32;
            let mut source_y = 0u32;
            let mut source_width = 0u32;
            let mut source_height = 0u32;

            // SAFETY: Iterator is positioned on a valid Kitty placement; out-pointers match C header types.
            unsafe {
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_ID,
                    (&raw mut image_id).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_GENERATION,
                    (&raw mut image_generation).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_KITTY_PLACEMENT_ID,
                    (&raw mut placement_id).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_KITTY_KIND,
                    (&raw mut raw_kind).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_LAYER,
                    (&raw mut raw_layer).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_Z,
                    (&raw mut z_index).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_COL,
                    (&raw mut viewport_col).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_ROW,
                    (&raw mut viewport_row).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_GRID_COLS,
                    (&raw mut grid_cols).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_GRID_ROWS,
                    (&raw mut grid_rows).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_X,
                    (&raw mut cell_offset_x).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_Y,
                    (&raw mut cell_offset_y).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_WIDTH,
                    (&raw mut pixel_width).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_HEIGHT,
                    (&raw mut pixel_height).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_X,
                    (&raw mut source_x).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_Y,
                    (&raw mut source_y).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_WIDTH,
                    (&raw mut source_width).cast::<c_void>(),
                );
                let _ = sys::ghostty_render_state_image_get(
                    self.raw,
                    sys::GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_HEIGHT,
                    (&raw mut source_height).cast::<c_void>(),
                );
            }

            let kind = KittyPlacementKind::from_raw(raw_kind).unwrap_or(KittyPlacementKind::Fixed);
            let layer = ImageLayer::from_raw(raw_layer).unwrap_or(ImageLayer::AboveText);
            return Some(RenderImagePlacement {
                image_id,
                image_generation,
                placement_id,
                kind,
                layer,
                z_index,
                viewport_col,
                viewport_row,
                grid_cols,
                grid_rows,
                cell_offset_x,
                cell_offset_y,
                pixel_width,
                pixel_height,
                source_x,
                source_y,
                source_width,
                source_height,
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
    let underline_raw =
        ((style.flags & sys::GHOSTTY_STYLE_UNDERLINE_MASK) >> sys::GHOSTTY_STYLE_UNDERLINE_SHIFT)
            as c_int;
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

fn read_cell_graphemes<'b>(
    cells: sys::GhosttyRenderStateRowCells,
    stack_cps: &mut [u32; 16],
    heap_cps: &mut Vec<u32>,
    zw_buf: &'b mut Vec<char>,
) -> (char, &'b [char]) {
    zw_buf.clear();
    let mut cp_buf = sys::GhosttyCodepointBuffer {
        ptr: stack_cps.as_mut_ptr(),
        cap: stack_cps.len(),
        len: 0,
    };
    // SAFETY: `stack_cps` is valid for `stack_cps.len()` `u32` entries.
    let rc = unsafe {
        sys::ghostty_render_state_row_cells_get(
            cells,
            sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF,
            (&raw mut cp_buf).cast::<c_void>(),
        )
    };
    let slice: &[u32] = if rc == sys::GHOSTTY_SUCCESS {
        &stack_cps[..cp_buf.len.min(stack_cps.len())]
    } else if rc == sys::GHOSTTY_OUT_OF_SPACE && cp_buf.len > 0 {
        heap_cps.resize(cp_buf.len, 0);
        let mut heap_buf = sys::GhosttyCodepointBuffer {
            ptr: heap_cps.as_mut_ptr(),
            cap: heap_cps.len(),
            len: 0,
        };
        // SAFETY: `heap_cps` has exact `cp_buf.len` capacity.
        let rc2 = unsafe {
            sys::ghostty_render_state_row_cells_get(
                cells,
                sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF,
                (&raw mut heap_buf).cast::<c_void>(),
            )
        };
        if rc2 == sys::GHOSTTY_SUCCESS {
            &heap_cps[..heap_buf.len.min(heap_cps.len())]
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
    if rc != sys::GHOSTTY_OUT_OF_SPACE || needed == 0 || needed > crate::osc::MAX_OSC_PAYLOAD_BYTES {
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
    if validate_hyperlink_uri(raw_str).is_some() {
        Some(raw_str)
    } else {
        None
    }
}
