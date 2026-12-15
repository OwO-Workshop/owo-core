//! Safe lifetime-checked text selection wrappers (`<ghostty/vt/selection.h>` & `<ghostty/vt/formatter.h>`).
//!
//! [`Selection<'a>`] borrows `&'a GhosttyTerminal`, making stale untracked `GhosttyGridRef` use
//! after a mutating terminal call unrepresentable at compile time.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr;

use crate::sys;
use crate::terminal::GhosttyTerminal;
use crate::{check_result, encode_with_retry, GridPoint, GridPointSpace, VtError};

/// Resolved coordinates of a selection's start and end endpoints in a chosen coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionBounds {
    pub start_col: u16,
    pub start_row: u32,
    pub end_col: u16,
    pub end_row: u32,
    pub rectangle: bool,
}

/// Lifetime-checked untracked selection snapshot bound to `&'a GhosttyTerminal`.
pub struct Selection<'a> {
    terminal: &'a GhosttyTerminal,
    raw: sys::GhosttySelection,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> Selection<'a> {
    pub(crate) fn new(terminal: &'a GhosttyTerminal, raw: sys::GhosttySelection) -> Self {
        Self {
            terminal,
            raw,
            _not_send_sync: PhantomData,
        }
    }

    pub(crate) fn raw(&self) -> &sys::GhosttySelection {
        &self.raw
    }

    #[must_use]
    pub const fn is_rectangle(&self) -> bool {
        self.raw.rectangle
    }

    /// Converts both selection endpoints into `space` (`None` if an endpoint lies outside `space`,
    /// e.g. scrolled above the viewport).
    #[must_use]
    pub fn bounds(&self, space: GridPointSpace) -> Option<SelectionBounds> {
        let mut start_coord = sys::GhosttyPointCoordinate::default();
        let mut end_coord = sys::GhosttyPointCoordinate::default();
        let tag = space.to_raw();
        // SAFETY: `self.raw` holds valid grid refs for `self.terminal` while `'a` is alive.
        let rc_start = unsafe {
            sys::ghostty_terminal_point_from_grid_ref(
                self.terminal.raw(),
                &self.raw.start,
                tag,
                &mut start_coord,
            )
        };
        let rc_end = unsafe {
            sys::ghostty_terminal_point_from_grid_ref(
                self.terminal.raw(),
                &self.raw.end,
                tag,
                &mut end_coord,
            )
        };
        if rc_start == sys::GHOSTTY_SUCCESS && rc_end == sys::GHOSTTY_SUCCESS {
            Some(SelectionBounds {
                start_col: start_coord.x,
                start_row: start_coord.y,
                end_col: end_coord.x,
                end_row: end_coord.y,
                rectangle: self.raw.rectangle,
            })
        } else {
            None
        }
    }

    /// Tests whether `point` falls inside this selection (honoring linear vs rectangular semantics).
    pub fn contains(&self, point: GridPoint) -> Result<bool, VtError> {
        let mut contains = false;
        // SAFETY: `self.raw` is valid for `self.terminal` for the duration of `'a`.
        check_result(unsafe {
            sys::ghostty_terminal_selection_contains(
                self.terminal.raw(),
                &self.raw,
                point.to_raw(),
                &mut contains,
            )
        })?;
        Ok(contains)
    }

    /// Formats the selected text as unwrapped, trimmed UTF-8 plain text (matching Ghostty clipboard copy).
    pub fn text(&self) -> Result<String, VtError> {
        format_selection_plain(self.terminal.raw(), &self.raw)
    }
}

fn format_selection_plain(
    terminal: sys::GhosttyTerminal,
    selection: &sys::GhosttySelection,
) -> Result<String, VtError> {
    let mut formatter: sys::GhosttyFormatter = ptr::null_mut();
    // SAFETY: `terminal` is live; NULL selects Ghostty's default allocator.
    check_result(unsafe {
        sys::ghostty_formatter_terminal_new(ptr::null(), &mut formatter, terminal)
    })?;

    struct FormatterGuard(sys::GhosttyFormatter);
    impl Drop for FormatterGuard {
        fn drop(&mut self) {
            // SAFETY: Allocated by `ghostty_formatter_terminal_new`.
            unsafe { sys::ghostty_formatter_free(self.0) };
        }
    }
    let guard = FormatterGuard(formatter);

    let emit = sys::GHOSTTY_FORMATTER_FORMAT_PLAIN;
    let flag_true = true;
    // SAFETY: Each option pointer matches the C type documented in `<ghostty/vt/formatter.h>`.
    unsafe {
        check_result(sys::ghostty_formatter_set(
            guard.0,
            sys::GHOSTTY_FORMATTER_OPT_EMIT,
            (&raw const emit).cast::<c_void>(),
        ))?;
        check_result(sys::ghostty_formatter_set(
            guard.0,
            sys::GHOSTTY_FORMATTER_OPT_UNWRAP,
            (&raw const flag_true).cast::<c_void>(),
        ))?;
        check_result(sys::ghostty_formatter_set(
            guard.0,
            sys::GHOSTTY_FORMATTER_OPT_TRIM,
            (&raw const flag_true).cast::<c_void>(),
        ))?;
        check_result(sys::ghostty_formatter_set(
            guard.0,
            sys::GHOSTTY_FORMATTER_OPT_SELECTION,
            ptr::from_ref(selection).cast::<c_void>(),
        ))?;
    }

    let bytes = encode_with_retry::<0>(|buf, cap, written| {
        // SAFETY: `guard.0` is live; `buf`/`cap` follow `GhosttyFormatter` query/fill contract.
        unsafe { sys::ghostty_formatter_format_buf(guard.0, buf, cap, written) }
    })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
