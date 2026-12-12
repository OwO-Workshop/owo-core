//! Bounded `64 MiB` LRU GPU/sprite atlas cache keyed by asset hash/slug and synchronized
//! monotonically on `pack_rev` updates from `owo-buddyd`
//! (`OwO-Workshop/owo-core-v2#11`, `CHARTER.md` §§5, 10.6).
//!
//! Implemented as a 100% safe, zero-dependency $O(1)$ slab-backed doubly-linked LRU.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::sync::Arc;

use crate::render_target::ColorRgba;

/// Hard 30-day memory ceiling for `OwO Mux` sprite/atlas textures (`64 MiB`, `CHARTER.md` §10.6).
pub const DEFAULT_ATLAS_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Errors returned when validating or inserting an [`AtlasSpriteSheet`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtlasError {
    EmptyKey,
    InvalidDimensions { width: u32, height: u32 },
    InvalidFrameCount { frame_count: u32, width: u32 },
    InvalidPixelScale(u8),
    PixelLengthMismatch { expected: usize, actual: usize },
    EntryExceedsBudget { entry_bytes: usize, max_bytes: usize },
    StalePackRev { entry_rev: u64, active_rev: u64 },
}

impl fmt::Display for AtlasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyKey => write!(f, "atlas asset key must not be empty"),
            Self::InvalidDimensions { width, height } => {
                write!(f, "invalid atlas dimensions {width}x{height}")
            }
            Self::InvalidFrameCount { frame_count, width } => {
                write!(
                    f,
                    "invalid frame_count {frame_count} for sprite width {width}"
                )
            }
            Self::InvalidPixelScale(scale) => {
                write!(f, "invalid integer pixel scale {scale} (must be >= 1)")
            }
            Self::PixelLengthMismatch { expected, actual } => {
                write!(
                    f,
                    "atlas RGBA byte length mismatch: expected {expected}, got {actual}"
                )
            }
            Self::EntryExceedsBudget {
                entry_bytes,
                max_bytes,
            } => write!(
                f,
                "atlas entry ({entry_bytes} B) exceeds cache budget ({max_bytes} B)"
            ),
            Self::StalePackRev {
                entry_rev,
                active_rev,
            } => write!(
                f,
                "atlas entry pack_rev {entry_rev} does not match active pack_rev {active_rev}"
            ),
        }
    }
}

impl Error for AtlasError {}

/// Validated integer-scaled RGBA8 sprite strip stored in [`AtlasCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtlasSpriteSheet {
    pub key: String,
    pub pack_rev: u64,
    pub width: u32,
    pub height: u32,
    pub frame_count: u32,
    pub pixel_scale: u8,
    pub rgba: Arc<[u8]>,
}

impl AtlasSpriteSheet {
    /// Validates RGBA8 dimensions, horizontal strip framing, and integer scale fail-closed.
    pub fn new(
        key: impl Into<String>,
        pack_rev: u64,
        width: u32,
        height: u32,
        frame_count: u32,
        pixel_scale: u8,
        rgba: impl Into<Arc<[u8]>>,
    ) -> Result<Self, AtlasError> {
        let key = key.into();
        if key.trim().is_empty() {
            return Err(AtlasError::EmptyKey);
        }
        if width == 0 || height == 0 {
            return Err(AtlasError::InvalidDimensions { width, height });
        }
        if frame_count == 0 || !width.is_multiple_of(frame_count) {
            return Err(AtlasError::InvalidFrameCount { frame_count, width });
        }
        if pixel_scale == 0 {
            return Err(AtlasError::InvalidPixelScale(pixel_scale));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(AtlasError::InvalidDimensions { width, height })?;
        let rgba = rgba.into();
        if rgba.len() != expected {
            return Err(AtlasError::PixelLengthMismatch {
                expected,
                actual: rgba.len(),
            });
        }
        Ok(Self {
            key,
            pack_rev,
            width,
            height,
            frame_count,
            pixel_scale,
            rgba,
        })
    }

    /// Exact resident RGBA byte footprint accounted against the `64 MiB` LRU budget.
    #[must_use]
    pub fn byte_size(&self) -> usize {
        self.rgba.len()
    }

    /// Returns `(x, y, frame_width, frame_height)` for `frame_index` wrapped across `frame_count`.
    #[must_use]
    pub const fn frame_rect(&self, frame_index: u32) -> (u32, u32, u32, u32) {
        let frame_w = self.width / self.frame_count;
        let idx = frame_index % self.frame_count;
        (idx * frame_w, 0, frame_w, self.height)
    }

    /// Samples the top-left visible pixel (or first pixel) of `frame_index` as a flat RGBA tint
    /// for lightweight quad compositing without re-decoding source assets.
    #[must_use]
    pub fn sample_frame_rgba(&self, frame_index: u32) -> ColorRgba {
        let (fx, fy, fw, fh) = self.frame_rect(frame_index);
        let sample_x = fx + fw / 2;
        let sample_y = fy + fh / 2;
        let Some(offset) = (sample_y as usize)
            .checked_mul(self.width as usize)
            .and_then(|row| row.checked_add(sample_x as usize))
            .and_then(|px| px.checked_mul(4))
        else {
            return ColorRgba::rgba(0, 0, 0, 0);
        };
        match self.rgba.get(offset..offset + 4) {
            Some(px) => ColorRgba::rgba(px[0], px[1], px[2], px[3]),
            None => ColorRgba::rgba(0, 0, 0, 0),
        }
    }
}

/// Summary returned by [`AtlasCache::sync_pack_rev`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackRevSyncReport {
    pub previous_rev: u64,
    pub active_rev: u64,
    pub invalidated_entries: usize,
    pub retained_entries: usize,
    pub freed_bytes: usize,
    pub ignored_regression: bool,
}

/// Live telemetry snapshot for [`AtlasCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasStats {
    pub active_pack_rev: u64,
    pub entry_count: usize,
    pub used_bytes: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub pack_rev_invalidations: u64,
}

#[derive(Debug)]
struct LruNode {
    sheet: AtlasSpriteSheet,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Bounded `64 MiB` $O(1)$ LRU texture/sprite cache synchronized to `owo-buddyd` `pack_rev`.
#[derive(Debug)]
pub struct AtlasCache {
    max_bytes: usize,
    used_bytes: usize,
    active_pack_rev: u64,
    index: HashMap<String, usize>,
    nodes: Vec<Option<LruNode>>,
    free_slots: Vec<usize>,
    head: Option<usize>, // Most recently used
    tail: Option<usize>, // Least recently used
    hits: u64,
    misses: u64,
    evictions: u64,
    pack_rev_invalidations: u64,
}

impl Default for AtlasCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AtlasCache {
    /// Creates an [`AtlasCache`] with the canonical `64 MiB` memory ceiling.
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_bytes(DEFAULT_ATLAS_BUDGET_BYTES)
    }

    /// Creates an [`AtlasCache`] with an explicit byte budget.
    #[must_use]
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            active_pack_rev: 0,
            index: HashMap::new(),
            nodes: Vec::new(),
            free_slots: Vec::new(),
            head: None,
            tail: None,
            hits: 0,
            misses: 0,
            evictions: 0,
            pack_rev_invalidations: 0,
        }
    }

    /// Inserts or replaces an atlas sheet for `active_pack_rev`, evicting LRU entries
    /// until `used_bytes <= max_bytes`. Returns the number of LRU evictions performed.
    pub fn insert(&mut self, sheet: AtlasSpriteSheet) -> Result<usize, AtlasError> {
        if sheet.pack_rev != self.active_pack_rev {
            return Err(AtlasError::StalePackRev {
                entry_rev: sheet.pack_rev,
                active_rev: self.active_pack_rev,
            });
        }
        let entry_bytes = sheet.byte_size();
        if entry_bytes > self.max_bytes {
            return Err(AtlasError::EntryExceedsBudget {
                entry_bytes,
                max_bytes: self.max_bytes,
            });
        }

        // Remove any prior version under the same key before computing remaining headroom.
        if self.index.contains_key(&sheet.key) {
            let _ = self.remove(&sheet.key);
        }

        let mut evicted = 0usize;
        while self.used_bytes.saturating_add(entry_bytes) > self.max_bytes {
            if self.evict_lru().is_some() {
                evicted += 1;
            } else {
                break;
            }
        }

        let key = sheet.key.clone();
        let slot = self.alloc_node(LruNode {
            sheet,
            prev: None,
            next: None,
        });
        self.push_front(slot);
        self.index.insert(key, slot);
        self.used_bytes = self.used_bytes.saturating_add(entry_bytes);
        Ok(evicted)
    }

    /// Fetches `key` and promotes it to MRU head. Never returns entries from a stale `pack_rev`.
    pub fn get(&mut self, key: &str) -> Option<&AtlasSpriteSheet> {
        let &slot = self.index.get(key).or_else(|| {
            self.misses = self.misses.saturating_add(1);
            None
        })?;

        let matches_rev = self
            .nodes
            .get(slot)
            .and_then(Option::as_ref)
            .is_some_and(|n| n.sheet.pack_rev == self.active_pack_rev);
        if !matches_rev {
            self.misses = self.misses.saturating_add(1);
            return None;
        }

        self.move_to_front(slot);
        self.hits = self.hits.saturating_add(1);
        self.nodes
            .get(slot)
            .and_then(Option::as_ref)
            .map(|n| &n.sheet)
    }

    /// Non-mutating lookup that does not alter LRU recency or hit/miss counters.
    #[must_use]
    pub fn peek(&self, key: &str) -> Option<&AtlasSpriteSheet> {
        let &slot = self.index.get(key)?;
        self.nodes
            .get(slot)
            .and_then(Option::as_ref)
            .filter(|n| n.sheet.pack_rev == self.active_pack_rev)
            .map(|n| &n.sheet)
    }

    /// Removes `key` from the cache, immediately releasing its accounted bytes.
    pub fn remove(&mut self, key: &str) -> Option<AtlasSpriteSheet> {
        let slot = self.index.remove(key)?;
        self.unlink(slot);
        let node = self.free_node(slot)?;
        self.used_bytes = self.used_bytes.saturating_sub(node.sheet.byte_size());
        Some(node.sheet)
    }

    /// Synchronizes the cache monotonically to `new_pack_rev` from `owo-buddyd`.
    ///
    /// - Regressions (`new_pack_rev < active_pack_rev`) are ignored fail-closed.
    /// - When `retained_keys` is `None`, all entries from earlier revisions are purged immediately.
    /// - When `retained_keys` is `Some(valid)`, unchanged content-addressed entries in `valid`
    ///   are retained and re-stamped to `new_pack_rev`, while every other entry is purged.
    pub fn sync_pack_rev(
        &mut self,
        new_pack_rev: u64,
        retained_keys: Option<&HashSet<String>>,
    ) -> PackRevSyncReport {
        let previous_rev = self.active_pack_rev;
        if new_pack_rev < previous_rev {
            return PackRevSyncReport {
                previous_rev,
                active_rev: previous_rev,
                invalidated_entries: 0,
                retained_entries: self.len(),
                freed_bytes: 0,
                ignored_regression: true,
            };
        }
        if new_pack_rev == previous_rev && retained_keys.is_none() {
            return PackRevSyncReport {
                previous_rev,
                active_rev: previous_rev,
                invalidated_entries: 0,
                retained_entries: self.len(),
                freed_bytes: 0,
                ignored_regression: false,
            };
        }

        self.active_pack_rev = new_pack_rev;
        let mut keys_to_purge = Vec::new();
        for (key, &slot) in &self.index {
            let keep = retained_keys.is_some_and(|set| set.contains(key));
            if keep {
                if let Some(Some(node)) = self.nodes.get_mut(slot) {
                    node.sheet.pack_rev = new_pack_rev;
                }
            } else {
                keys_to_purge.push(key.clone());
            }
        }

        let mut freed_bytes = 0usize;
        let invalidated_entries = keys_to_purge.len();
        for key in keys_to_purge {
            if let Some(removed) = self.remove(&key) {
                freed_bytes = freed_bytes.saturating_add(removed.byte_size());
            }
        }
        self.pack_rev_invalidations = self
            .pack_rev_invalidations
            .saturating_add(invalidated_entries as u64);

        PackRevSyncReport {
            previous_rev,
            active_rev: self.active_pack_rev,
            invalidated_entries,
            retained_entries: self.len(),
            freed_bytes,
            ignored_regression: false,
        }
    }

    /// Empties all resident entries while preserving `active_pack_rev` and `max_bytes`.
    pub fn clear(&mut self) {
        self.index.clear();
        self.nodes.clear();
        self.free_slots.clear();
        self.head = None;
        self.tail = None;
        self.used_bytes = 0;
    }

    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    #[must_use]
    pub const fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    #[must_use]
    pub const fn active_pack_rev(&self) -> u64 {
        self.active_pack_rev
    }

    #[must_use]
    pub fn stats(&self) -> AtlasStats {
        AtlasStats {
            active_pack_rev: self.active_pack_rev,
            entry_count: self.len(),
            used_bytes: self.used_bytes,
            max_bytes: self.max_bytes,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            pack_rev_invalidations: self.pack_rev_invalidations,
        }
    }

    /// Returns resident keys ordered from most-recently-used (head) to least-recently-used (tail).
    #[must_use]
    pub fn lru_order_keys(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.index.len());
        let mut cursor = self.head;
        while let Some(slot) = cursor {
            if let Some(Some(node)) = self.nodes.get(slot) {
                out.push(node.sheet.key.clone());
                cursor = node.next;
            } else {
                break;
            }
        }
        out
    }

    fn evict_lru(&mut self) -> Option<AtlasSpriteSheet> {
        let tail_slot = self.tail?;
        let key = self
            .nodes
            .get(tail_slot)
            .and_then(Option::as_ref)
            .map(|n| n.sheet.key.clone())?;
        let removed = self.remove(&key)?;
        self.evictions = self.evictions.saturating_add(1);
        Some(removed)
    }

    fn alloc_node(&mut self, node: LruNode) -> usize {
        if let Some(slot) = self.free_slots.pop() {
            if let Some(entry) = self.nodes.get_mut(slot) {
                *entry = Some(node);
                return slot;
            }
        }
        let slot = self.nodes.len();
        self.nodes.push(Some(node));
        slot
    }

    fn free_node(&mut self, slot: usize) -> Option<LruNode> {
        let taken = self.nodes.get_mut(slot)?.take();
        if taken.is_some() {
            self.free_slots.push(slot);
        }
        taken
    }

    fn push_front(&mut self, slot: usize) {
        let old_head = self.head;
        if let Some(Some(node)) = self.nodes.get_mut(slot) {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(head_idx) = old_head {
            if let Some(Some(head_node)) = self.nodes.get_mut(head_idx) {
                head_node.prev = Some(slot);
            }
        } else {
            self.tail = Some(slot);
        }
        self.head = Some(slot);
    }

    fn unlink(&mut self, slot: usize) {
        let Some((prev, next)) = self
            .nodes
            .get(slot)
            .and_then(Option::as_ref)
            .map(|n| (n.prev, n.next))
        else {
            return;
        };

        if let Some(p) = prev {
            if let Some(Some(p_node)) = self.nodes.get_mut(p) {
                p_node.next = next;
            }
        } else {
            self.head = next;
        }

        if let Some(n) = next {
            if let Some(Some(n_node)) = self.nodes.get_mut(n) {
                n_node.prev = prev;
            }
        } else {
            self.tail = prev;
        }

        if let Some(Some(node)) = self.nodes.get_mut(slot) {
            node.prev = None;
            node.next = None;
        }
    }

    fn move_to_front(&mut self, slot: usize) {
        if self.head == Some(slot) {
            return;
        }
        self.unlink(slot);
        self.push_front(slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_sheet_dimensions_and_frame_counts() {
        assert!(matches!(
            AtlasSpriteSheet::new("", 0, 16, 16, 1, 1, vec![0u8; 1024]),
            Err(AtlasError::EmptyKey)
        ));
        assert!(matches!(
            AtlasSpriteSheet::new("a", 0, 0, 16, 1, 1, vec![]),
            Err(AtlasError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            AtlasSpriteSheet::new("a", 0, 30, 16, 4, 1, vec![0u8; 30 * 16 * 4]),
            Err(AtlasError::InvalidFrameCount {
                frame_count: 4,
                width: 30
            })
        ));
        assert!(matches!(
            AtlasSpriteSheet::new("a", 0, 16, 16, 1, 1, vec![0u8; 10]),
            Err(AtlasError::PixelLengthMismatch {
                expected: 1024,
                actual: 10
            })
        ));
    }
}
