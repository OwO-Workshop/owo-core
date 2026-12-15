//! Safe `!Send + !Sync` RAII terminal search wrapper (`<ghostty/vt/search.h>`).
//!
//! Supports both one-shot search (`run`) and incremental non-blocking find-bar search
//! (`feed` + `tick`) across active viewport and scrollback history, converting every match to
//! owned coordinate ranges so untracked `GhosttyGridRef` pointers never escape.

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
    bound_terminal: sys::GhosttyTerminal,
    _not_send_sync: PhantomData<*mut ()>,
}

impl TerminalSearch {
    pub fn new(terminal: &GhosttyTerminal) -> Result<Self, VtError> {
        let mut raw: sys::GhosttySearch = ptr::null_mut();
        // SAFETY: `terminal.raw()` is live; NULL selects Ghostty's default allocator.
        check_result(unsafe { sys::ghostty_search_new(ptr::null(), &mut raw, terminal.raw()) })?;
        Ok(Self {
            raw,
            bound_terminal: terminal.raw(),
            _not_send_sync: PhantomData,
        })
    }

    fn verify_terminal(&self, terminal: &GhosttyTerminal) -> Result<(), VtError> {
        if self.bound_terminal == terminal.raw() {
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

    /// Performs a single bounded terminal feed step.
    pub fn feed(&mut self, terminal: &mut GhosttyTerminal) -> Result<(), VtError> {
        self.verify_terminal(terminal)?;
        // SAFETY: `&mut GhosttyTerminal` guarantees exclusive access to the bound terminal.
        check_result(unsafe { sys::ghostty_search_feed(self.raw) })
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
        check_result(unsafe { sys::ghostty_search_run(self.raw) })
    }

    /// Selects the next match (moving upward into older scrollback; wraps around).
    /// Returns `Ok(true)` if a match is selected, or `Ok(false)` if there are no matches.
    pub fn select_next(&mut self, terminal: &mut GhosttyTerminal) -> Result<bool, VtError> {
        self.verify_terminal(terminal)?;
        // SAFETY: `&mut GhosttyTerminal` serializes terminal reads and optional viewport scrolling.
        let rc = unsafe { sys::ghostty_search_select_next(self.raw) };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(false);
        }
        check_result(rc)?;
        terminal.bump_generation();
        Ok(true)
    }

    /// Selects the previous match (moving downward toward newer output; wraps around).
    pub fn select_prev(&mut self, terminal: &mut GhosttyTerminal) -> Result<bool, VtError> {
        self.verify_terminal(terminal)?;
        // SAFETY: `&mut GhosttyTerminal` serializes terminal reads and optional viewport scrolling.
        let rc = unsafe { sys::ghostty_search_select_prev(self.raw) };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(false);
        }
        check_result(rc)?;
        terminal.bump_generation();
        Ok(true)
    }

    #[must_use]
    pub fn status(&self) -> SearchStatus {
        let mut status: sys::GhosttySearchStatus = sys::GHOSTTY_SEARCH_STATUS_COMPLETE;
        // SAFETY: `self.raw` is live; out-pointer matches `GhosttySearchStatus*`.
        let rc = unsafe {
            sys::ghostty_search_get(
                self.raw,
                sys::GHOSTTY_SEARCH_DATA_STATUS,
                (&raw mut status).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            SearchStatus::from_raw(status)
        } else {
            SearchStatus::Complete
        }
    }

    #[must_use]
    pub fn total_matches(&self) -> usize {
        let mut total = 0usize;
        // SAFETY: Out-pointer matches `size_t*`.
        let rc = unsafe {
            sys::ghostty_search_get(
                self.raw,
                sys::GHOSTTY_SEARCH_DATA_TOTAL_MATCHES,
                (&raw mut total).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            total
        } else {
            0
        }
    }

    #[must_use]
    pub fn selected_index(&self) -> Option<usize> {
        let mut idx = 0usize;
        // SAFETY: Out-pointer matches `size_t*`.
        let rc = unsafe {
            sys::ghostty_search_get(
                self.raw,
                sys::GHOSTTY_SEARCH_DATA_SELECTED_INDEX,
                (&raw mut idx).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            Some(idx)
        } else {
            None
        }
    }

    /// Returns the currently selected match in screen/viewport coordinates.
    pub fn selected_match(
        &self,
        terminal: &GhosttyTerminal,
    ) -> Result<Option<SearchMatch>, VtError> {
        self.verify_terminal(terminal)?;
        let mut raw_sel = sys::GhosttySelection::default();
        // SAFETY: Out-pointer matches `GhosttySelection*`.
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
    pub fn matches(&self, terminal: &GhosttyTerminal) -> Result<Vec<SearchMatch>, VtError> {
        self.collect_matches(terminal, sys::GHOSTTY_SEARCH_DATA_MATCHES)
    }

    /// Collects all currently visible viewport matches in owned coordinates (clipped to the viewport).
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
        self.verify_terminal(terminal)?;
        let mut query = sys::GhosttySelectionBuffer {
            ptr: ptr::null_mut(),
            cap: 0,
            len: 0,
        };
        // SAFETY: NULL + cap 0 queries the required entry capacity.
        let rc = unsafe {
            sys::ghostty_search_get(self.raw, key, (&raw mut query).cast::<c_void>())
        };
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
        // SAFETY: `buf` has exact `query.len` capacity.
        check_result(unsafe {
            sys::ghostty_search_get(self.raw, key, (&raw mut fill).cast::<c_void>())
        })?;
        buf.truncate(fill.len);

        Ok(buf
            .into_iter()
            .filter_map(|raw_sel| selection_to_search_match(terminal, raw_sel))
            .collect())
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
