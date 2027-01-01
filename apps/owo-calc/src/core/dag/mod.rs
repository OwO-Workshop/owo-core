//! Pure dependency bitset and cross-tab topological evaluation seam (expanded in Wave 4).

use crate::core::types::TabLineBitset;

/// Tracks dirty/dependent lines inside a single tab using a 512-bit mask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TabDependencyMask {
    pub dirty_lines: TabLineBitset,
}
