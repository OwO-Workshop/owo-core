//! Safe `!Send + !Sync` RAII terminal search wrapper (`<ghostty/vt/search.h>`).
//!
//! Safety invariants:
//! - Bound by process-unique `GhosttyTerminal::id()` (immune to heap-address ABA reuse).
//! - Tracks `GhosttyTerminal::mutation_epoch()` (bumped on every mutating C call, including
//!   during DEC 2026 sync hold) so stale untracked `GhosttyGridRef` snapshots can never be
//!   passed to `ghostty_terminal_point_from_grid_ref` after scrollback eviction, resize, or reset.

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

/// Safe `!Send + !Sync` RAII handle to a `GhosttySearch` bound to a specific [`GhosttyTerminal`].
pub struct TerminalSearch {
    raw: sys::GhosttySearch,
    bound_terminal_id: u64,
    synced_mutation_epoch: Option<u64>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl TerminalSearch {
    /// Creates a new search registered on `terminal` (requires `&mut GhosttyTerminal` because
    /// `ghostty_search_new` mutates the terminal's internal search registry).
    pub fn new(terminal: &mut GhosttyTerminal) -> Result<Self, VtError> {
        let mut raw: sys::GhosttySearch = ptr::null_mut();
        // SAFETY: `&mut GhosttyTerminal` guarantees exclusive serialized access during registration.
        check_result(unsafe { sys::ghostty_search_new(ptr::null(), &mut raw, terminal.raw()) })?;
        Ok(Self {
            raw,
            bound_terminal_id: terminal.id(),
            synced_mutation_epoch: None,
            _not_send_sync: PhantomData,
        })
    }

    fn verify_terminal(&self, terminal: &GhosttyTerminal) -> Result<(), VtError> {
        if self.bound_terminal_id == terminal.id() {
            Ok(())
        } else {
            Err(VtError::InvalidValue)
        }
    }

    fn verify_synced(&self, terminal: &GhosttyTerminal) -> Result<(), VtError> {
        self.verify_terminal(terminal)?;
        if self.synced_mutation_epoch == Some(terminal.mutation_epoch()) {
            Ok(())
        } else {
            Err(VtError::InvalidValue)
        }
    }

    /// Sets the case-insensitive ASCII / byte-exact UTF-8 search needle. Passing an empty string
    /// clears the needle and resets the search to idle.
    pub fn set_needle(
        &mut self,
        terminal: &mut GhosttyTerminal,
        needle: &str,
    ) -> Result<(), VtError> {
        self.verify_terminal(terminal)?;
        self.synced_mutation_epoch = None;
        if needle.is_empty() {
            // SAFETY: NULL clears the needle; `&mut GhosttyTerminal` serializes terminal access.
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

    /// Performs a single bounded terminal feed step, reconciling cached matches with `terminal`.
    pub fn feed(&mut self, terminal: &mut GhosttyTerminal) -> Result<(), VtError> {
        self.verify_terminal(terminal)?;
        // SAFETY: `&mut GhosttyTerminal` guarantees exclusive access to the bound terminal.
        check_result(unsafe { sys::ghostty_search_feed(self.raw) })?;
        self.synced_mutation_epoch = Some(terminal.mutation_epoch());
        Ok(())
    }

    /// Advances search work on copied pages without touching the terminal.
    pub fn tick(&mut self) -> Result<SearchStatus, VtError> {
        let mut status: sys::GhosttySearchStatus = sys::GHOSTTY_SEARCH_STATUS_COMPLETE;
        // SAFETY: `self.raw` is live; out-pointer is valid.
        check_result(unsafe { sys::ghostty_search_tick(self.raw, &mut status) })?;
        Ok(SearchStatus::from_raw(status))
    }

    /// One-shot convenience: feeds and ticks until caught up with `terminal`.
    pub fn run(&mut self, terminal: &mut GhosttyTerminal) -> Result<(), VtError> {
        self.verify_terminal(terminal)?;
        // SAFETY: `&mut GhosttyTerminal` guarantees exclusive access to the bound terminal.
        check_result(unsafe { sys::ghostty_search_run(self.raw) })?;
        self.synced_mutation_epoch = Some(terminal.mutation_epoch());
        Ok(())
    }

    /// Selects the next match (moving upward into older scrollback; wraps around).
    /// Returns `Ok(true)` if a match is selected, or `Ok(false)` if there are no matches.
    pub fn select_next(&mut self, terminal: &mut GhosttyTerminal) -> Result<bool, VtError> {
        self.select_step(terminal, sys::ghostty_search_select_next)
    }

    /// Selects the previous match (moving downward toward newer output; wraps around).
    pub fn select_prev(&mut self, terminal: &mut GhosttyTerminal) -> Result<bool, VtError> {
        self.select_step(terminal, sys::ghostty_search_select_prev)
    }

    fn select_step(
        &mut self,
        terminal: &mut GhosttyTerminal,
        step_fn: unsafe extern "C" fn(sys::GhosttySearch) -> sys::GhosttyResult,
    ) -> Result<bool, VtError> {
        self.verify_terminal(terminal)?;
        // SAFETY: `&mut GhosttyTerminal` serializes terminal reads and optional viewport scrolling.
        let rc = unsafe { step_fn(self.raw) };
        if rc == sys::GHOSTTY_NO_VALUE {
            self.synced_mutation_epoch = Some(terminal.mutation_epoch());
            return Ok(false);
        }
        check_result(rc)?;
        // Viewport scrolling does not invalidate page-list GridRefs; record current epoch.
        terminal.bump_generation();
        self.synced_mutation_epoch = Some(terminal.mutation_epoch());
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
    /// Fails with [`VtError::InvalidValue`] if `terminal` was mutated since the last `feed`/`run`
    /// or is a different terminal instance.
    pub fn selected_match(
        &self,
        terminal: &GhosttyTerminal,
    ) -> Result<Option<SearchMatch>, VtError> {
        self.verify_synced(terminal)?;
        let mut raw_sel = sys::GhosttySelection::default();
        // SAFETY: Out-pointer matches `GhosttySelection*`; `verify_synced` guarantees GridRefs are live.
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
        Ok(selection_to_search_match(terminal, raw_sel))
    }

    /// Collects all matches on the active screen (ordered newest to oldest) in owned coordinates.
    ///
    /// Fails with [`VtError::InvalidValue`] if `terminal` was mutated since the last `feed`/`run`.
    pub fn matches(&self, terminal: &GhosttyTerminal) -> Result<Vec<SearchMatch>, VtError> {
        self.collect_matches(terminal, sys::GHOSTTY_SEARCH_DATA_MATCHES)
    }

    /// Collects all currently visible viewport matches in owned coordinates (clipped to the viewport).
    ///
    /// Fails with [`VtError::InvalidValue`] if `terminal` was mutated since the last `feed`/`run`.
    pub fn viewport_matches(
        &self,
        terminal: &GhosttyTerminal,
    ) -> Result<Vec<SelectionBounds>, VtError> {
        let all = self.collect_matches(terminal, sys::GHOSTTY_SEARCH_DATA_VIEWPORT_MATCHES)?;
        let rows = u32::from(terminal.rows());
        Ok(all
            .into_iter()
            .filter_map(|m| m.viewport)
            .filter(|vp| vp.start_row < rows && vp.end_row < rows)
            .collect())
    }

    fn collect_matches(
        &self,
        terminal: &GhosttyTerminal,
        key: sys::GhosttySearchData,
    ) -> Result<Vec<SearchMatch>, VtError> {
        self.verify_synced(terminal)?;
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
        // SAFETY: `buf` has exact `query.len` capacity; `verify_synced` guarantees GridRefs are live.
        check_result(unsafe {
            sys::ghostty_search_get(self.raw, key, (&raw mut fill).cast::<c_void>())
        })?;
        buf.truncate(fill.len);

        Ok(buf
            .into_iter()
            .filter_map(|raw_sel| selection_to_search_match(terminal, raw_sel))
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

impl Drop for TerminalSearch {
    fn drop(&mut self) {
        // SAFETY: `ghostty_search_free` safely handles both live and already-freed terminals.
        unsafe { sys::ghostty_search_free(self.raw) };
    }
}
