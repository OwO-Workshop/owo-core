//! Safe `!Send + !Sync` RAII terminal search wrapper (`<ghostty/vt/search.h>`).
//!
//! Safety invariants (`PROG-100` Rung 1 — invalid states unrepresentable at compile time):
//! - Borrows `&'a mut GhosttyTerminal` exclusively for the entire lifetime of [`TerminalSearch<'a>`],
//!   making cross-thread moves, external terminal mutations, stale untracked `GhosttyGridRef` reads,
//!   foreign terminal passes, and drop-after-free races impossible in safe Rust (keeping
//!   `GhosttyTerminal: Send` 100% sound).

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr;

use crate::selection::SelectionBounds;
use crate::sys;
use crate::terminal::GhosttyTerminal;
use crate::{check_result, GridPointSpace, VtError};

/// Progress state of a [`TerminalSearch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchStatus {
    Running,
    FeedRequired,
    Complete,
}

impl SearchStatus {
    fn from_raw(raw: sys::GhosttySearchStatus) -> Self {
        match raw {
            sys::GHOSTTY_SEARCH_STATUS_RUNNING => Self::Running,
            sys::GHOSTTY_SEARCH_STATUS_FEED_REQUIRED => Self::FeedRequired,
            _ => Self::Complete,
        }
    }
}

/// Viewport scroll policy when moving between matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchScrollPolicy {
    IfNeeded,
    None,
}

impl SearchScrollPolicy {
    const fn to_raw(self) -> sys::GhosttySearchScroll {
        match self {
            Self::IfNeeded => sys::GHOSTTY_SEARCH_SCROLL_IF_NEEDED,
            Self::None => sys::GHOSTTY_SEARCH_SCROLL_NONE,
        }
    }
}

/// Owned match coordinates (screen space + optional viewport space if currently visible).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub screen: SelectionBounds,
    pub viewport: Option<SelectionBounds>,
}

/// Safe `!Send + !Sync` RAII handle to a `GhosttySearch` exclusively borrowing `&'a mut GhosttyTerminal`.
pub struct TerminalSearch<'a> {
    raw: sys::GhosttySearch,
    terminal: &'a mut GhosttyTerminal,
    synced: bool,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> TerminalSearch<'a> {
    /// Creates a new search registered on `terminal`, holding an exclusive mutable borrow
    /// until dropped so `GhosttyTerminal` cannot move across threads or mutate concurrently.
    pub fn new(terminal: &'a mut GhosttyTerminal) -> Result<Self, VtError> {
        let mut raw: sys::GhosttySearch = ptr::null_mut();
        // SAFETY: `&mut GhosttyTerminal` guarantees exclusive serialized access during registration.
        check_result(unsafe { sys::ghostty_search_new(ptr::null(), &mut raw, terminal.raw()) })?;
        Ok(Self {
            raw,
            terminal,
            synced: false,
            _not_send_sync: PhantomData,
        })
    }

    /// Read-only access to the borrowed [`GhosttyTerminal`] while this search is active.
    #[must_use]
    pub fn terminal(&self) -> &GhosttyTerminal {
        self.terminal
    }

    fn verify_synced(&self) -> Result<(), VtError> {
        if self.synced {
            Ok(())
        } else {
            Err(VtError::InvalidValue)
        }
    }

    /// Sets the case-insensitive ASCII / byte-exact UTF-8 search needle. Passing an empty string
    /// clears the needle and resets the search to idle.
    pub fn set_needle(&mut self, needle: &str) -> Result<(), VtError> {
        self.synced = false;
        if needle.is_empty() {
            // SAFETY: NULL clears the needle; `&mut self` holds exclusive access to `self.terminal`.
            return check_result(unsafe {
                sys::ghostty_search_set(self.raw, sys::GHOSTTY_SEARCH_OPT_NEEDLE, ptr::null())
            });
        }
        let s = sys::GhosttyString {
            ptr: needle.as_ptr(),
            len: needle.len(),
        };
        // SAFETY: Ghostty copies the needle bytes during `ghostty_search_set`.
        check_result(unsafe {
            sys::ghostty_search_set(
                self.raw,
                sys::GHOSTTY_SEARCH_OPT_NEEDLE,
                (&raw const s).cast::<c_void>(),
            )
        })
    }

    pub fn set_scroll_policy(&mut self, policy: SearchScrollPolicy) -> Result<(), VtError> {
        let raw = policy.to_raw();
        // SAFETY: `GHOSTTY_SEARCH_OPT_SELECT_SCROLL` modifies search-owned state only.
        check_result(unsafe {
            sys::ghostty_search_set(
                self.raw,
                sys::GHOSTTY_SEARCH_OPT_SELECT_SCROLL,
                (&raw const raw).cast::<c_void>(),
            )
        })
    }

    /// Performs a single bounded terminal feed step, reconciling cached matches with `self.terminal`.
    pub fn feed(&mut self) -> Result<(), VtError> {
        // SAFETY: `&mut self` guarantees exclusive access to `self.terminal`.
        check_result(unsafe { sys::ghostty_search_feed(self.raw) })?;
        self.synced = true;
        Ok(())
    }

    /// Advances search work on copied pages without touching the terminal.
    pub fn tick(&mut self) -> Result<SearchStatus, VtError> {
        let mut status: sys::GhosttySearchStatus = sys::GHOSTTY_SEARCH_STATUS_COMPLETE;
        // SAFETY: `self.raw` is live; out-pointer is valid.
        check_result(unsafe { sys::ghostty_search_tick(self.raw, &mut status) })?;
        Ok(SearchStatus::from_raw(status))
    }

    /// One-shot convenience: feeds and ticks until caught up with `self.terminal`.
    pub fn run(&mut self) -> Result<(), VtError> {
        // SAFETY: `&mut self` guarantees exclusive access to `self.terminal`.
        check_result(unsafe { sys::ghostty_search_run(self.raw) })?;
        self.synced = true;
        Ok(())
    }

    /// Selects the next match (moving upward into older scrollback; wraps around).
    /// Returns `Ok(true)` if a match is selected, or `Ok(false)` if there are no matches.
    pub fn select_next(&mut self) -> Result<bool, VtError> {
        self.select_step(sys::ghostty_search_select_next)
    }

    /// Selects the previous match (moving downward toward newer output; wraps around).
    pub fn select_prev(&mut self) -> Result<bool, VtError> {
        self.select_step(sys::ghostty_search_select_prev)
    }

    fn select_step(
        &mut self,
        step_fn: unsafe extern "C" fn(sys::GhosttySearch) -> sys::GhosttyResult,
    ) -> Result<bool, VtError> {
        // SAFETY: `&mut self` serializes terminal reads and optional viewport scrolling.
        let rc = unsafe { step_fn(self.raw) };
        if rc == sys::GHOSTTY_NO_VALUE {
            self.synced = true;
            return Ok(false);
        }
        check_result(rc)?;
        self.terminal.bump_generation();
        self.synced = true;
        Ok(true)
    }

    #[must_use]
    pub fn status(&self) -> SearchStatus {
        self.get_val::<sys::GhosttySearchStatus>(sys::GHOSTTY_SEARCH_DATA_STATUS)
            .map_or(SearchStatus::Complete, SearchStatus::from_raw)
    }

    #[must_use]
    pub fn total_matches(&self) -> usize {
        self.get_val::<usize>(sys::GHOSTTY_SEARCH_DATA_TOTAL_MATCHES)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn selected_index(&self) -> Option<usize> {
        self.get_val::<usize>(sys::GHOSTTY_SEARCH_DATA_SELECTED_INDEX)
    }

    /// Returns the currently selected match in screen/viewport coordinates.
    ///
    /// Fails with [`VtError::InvalidValue`] if `feed`/`run` has not been executed since `new`/`set_needle`.
    pub fn selected_match(&self) -> Result<Option<SearchMatch>, VtError> {
        self.verify_synced()?;
        let mut raw_sel = sys::GhosttySelection::default();
        // SAFETY: Out-pointer matches `GhosttySelection*`; exclusive borrow + `synced` guarantee live GridRefs.
        let rc = unsafe {
            sys::ghostty_search_get(
                self.raw,
                sys::GHOSTTY_SEARCH_DATA_SELECTED_MATCH,
                (&raw mut raw_sel).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        check_result(rc)?;
        Ok(selection_to_search_match(self.terminal, raw_sel))
    }

    /// Collects all matches on the active screen (ordered newest to oldest) in owned coordinates.
    pub fn matches(&self) -> Result<Vec<SearchMatch>, VtError> {
        self.collect_matches(sys::GHOSTTY_SEARCH_DATA_MATCHES)
    }

    /// Collects all currently visible viewport matches in owned coordinates (clipped to the viewport).
    pub fn viewport_matches(&self) -> Result<Vec<SelectionBounds>, VtError> {
        let all = self.collect_matches(sys::GHOSTTY_SEARCH_DATA_VIEWPORT_MATCHES)?;
        let rows = u32::from(self.terminal.rows());
        Ok(all
            .into_iter()
            .filter_map(|m| m.viewport)
            .filter(|vp| vp.start_row < rows && vp.end_row < rows)
            .collect())
    }

    fn collect_matches(&self, key: sys::GhosttySearchData) -> Result<Vec<SearchMatch>, VtError> {
        self.verify_synced()?;
        let mut query = sys::GhosttySelectionBuffer {
            ptr: ptr::null_mut(),
            cap: 0,
            len: 0,
        };
        // SAFETY: NULL + cap 0 queries the required entry capacity.
        let rc =
            unsafe { sys::ghostty_search_get(self.raw, key, (&raw mut query).cast::<c_void>()) };
        if rc == sys::GHOSTTY_SUCCESS && query.len == 0 {
            return Ok(Vec::new());
        }
        if rc != sys::GHOSTTY_OUT_OF_SPACE {
            return Err(VtError::from_code(rc));
        }

        let mut buf = vec![sys::GhosttySelection::default(); query.len];
        let mut fill = sys::GhosttySelectionBuffer {
            ptr: buf.as_mut_ptr(),
            cap: buf.len(),
            len: 0,
        };
        // SAFETY: `buf` has exact `query.len` capacity; exclusive borrow + `synced` guarantee live GridRefs.
        check_result(unsafe {
            sys::ghostty_search_get(self.raw, key, (&raw mut fill).cast::<c_void>())
        })?;
        buf.truncate(fill.len);

        Ok(buf
            .into_iter()
            .filter_map(|raw_sel| selection_to_search_match(self.terminal, raw_sel))
            .collect())
    }

    fn get_val<T: Default>(&self, key: sys::GhosttySearchData) -> Option<T> {
        let mut val = T::default();
        // SAFETY: Caller matches `T` to `key` per `<ghostty/vt/search.h>`.
        let rc = unsafe { sys::ghostty_search_get(self.raw, key, (&raw mut val).cast::<c_void>()) };
        (rc == sys::GHOSTTY_SUCCESS).then_some(val)
    }
}

fn selection_to_search_match(
    terminal: &GhosttyTerminal,
    raw_sel: sys::GhosttySelection,
) -> Option<SearchMatch> {
    let sel = crate::selection::Selection::new(terminal, raw_sel);
    let screen = sel.bounds(GridPointSpace::Screen)?;
    let viewport = sel.bounds(GridPointSpace::Viewport);
    Some(SearchMatch { screen, viewport })
}

impl Drop for TerminalSearch<'_> {
    fn drop(&mut self) {
        // SAFETY: Exclusive `&mut GhosttyTerminal` borrow guarantees `self.terminal` is live
        // and serialized with no concurrent access during `ghostty_search_free`.
        unsafe { sys::ghostty_search_free(self.raw) };
    }
}
