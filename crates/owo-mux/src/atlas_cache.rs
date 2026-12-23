//! Bounded `64 MiB` LRU GPU/sprite atlas cache keyed by asset hash/slug and synchronized
//! monotonically on `pack_rev` updates from `owo-buddyd`
//! (`OwO-Workshop/owo-core-v2#11`, `CHARTER.md` §§5, 10.6).
//!
//! Implemented as a 100% safe, zero-dependency $O(1)$ slab-backed doubly-linked LRU.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::ffi::{c_int, c_ulong};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use crate::px_icon::{
    buddy_accessory_sprite, buddy_hat_sprite, BuddyAccessory, BuddyHat, PixelCanvas,
};
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneGlow, SceneSprite, MAX_FRAMEBUFFER_BYTES, MAX_TEXTURE_DIM,
};
use crate::DisplayMode;

/// Hard 30-day memory ceiling for `OwO Mux` CPU sprite/atlas cache (`16 MiB`; combined with
/// `32 MiB` GPU atlases and `12 MiB` decoded Buddy frames stays `<= 60 MiB < 64 MiB`,
/// `CHARTER.md` §10.6).
pub const DEFAULT_ATLAS_BUDGET_BYTES: usize = 16 * 1024 * 1024;

/// Maximum decoded RGBA8 frame + silhouette-shadow cache residency in [`BuddyCatalog`] (`12 MiB`).
pub const MAX_BUDDY_DECODED_FRAMES_BYTES: usize = 12 * 1024 * 1024;

/// Errors returned when validating or inserting an [`AtlasSpriteSheet`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtlasError {
    EmptyKey,
    InvalidDimensions {
        width: u32,
        height: u32,
    },
    InvalidFrameCount {
        frame_count: u32,
        width: u32,
    },
    InvalidGrid {
        cols: u32,
        rows: u32,
        width: u32,
        height: u32,
    },
    InvalidPixelScale(u8),
    PixelLengthMismatch {
        expected: usize,
        actual: usize,
    },
    EntryExceedsBudget {
        entry_bytes: usize,
        max_bytes: usize,
    },
    StalePackRev {
        entry_rev: u64,
        active_rev: u64,
    },
    InvalidPng(String),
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
            Self::InvalidGrid {
                cols,
                rows,
                width,
                height,
            } => write!(
                f,
                "invalid sprite grid {cols}x{rows} for dimensions {width}x{height}"
            ),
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
            Self::InvalidPng(msg) => write!(f, "invalid PNG image: {msg}"),
        }
    }
}

impl Error for AtlasError {}

/// Validated integer-scaled RGBA8 sprite sheet stored in [`AtlasCache`].
///
/// Fields are private so invariants (`width > 0`, `height > 0`, `cols > 0`, `rows > 0`,
/// `frame_count == cols * rows`, `width % cols == 0`, `height % rows == 0`,
/// `rgba.len() == width * height * 4`) are unbreakable once built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtlasSpriteSheet {
    key: String,
    pack_rev: u64,
    width: u32,
    height: u32,
    cols: u32,
    rows: u32,
    frame_count: u32,
    pixel_scale: u8,
    rgba: Arc<[u8]>,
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
        if frame_count == 0 || (width > 0 && !width.is_multiple_of(frame_count)) {
            return Err(AtlasError::InvalidFrameCount { frame_count, width });
        }
        Self::build_sheet(
            key,
            pack_rev,
            width,
            height,
            (frame_count, 1),
            pixel_scale,
            rgba,
        )
    }

    /// Validates a multi-row `cols x rows` RGBA8 sprite grid (`pixel_scale = 1`) fail-closed.
    pub fn new_grid(
        key: impl Into<String>,
        pack_rev: u64,
        width: u32,
        height: u32,
        cols: u32,
        rows: u32,
        rgba: impl Into<Arc<[u8]>>,
    ) -> Result<Self, AtlasError> {
        Self::build_sheet(key, pack_rev, width, height, (cols, rows), 1, rgba)
    }

    fn build_sheet(
        key: impl Into<String>,
        pack_rev: u64,
        width: u32,
        height: u32,
        grid: (u32, u32),
        pixel_scale: u8,
        rgba: impl Into<Arc<[u8]>>,
    ) -> Result<Self, AtlasError> {
        let (cols, rows) = grid;
        let key = key.into();
        if key.trim().is_empty() {
            return Err(AtlasError::EmptyKey);
        }
        if width == 0 || height == 0 {
            return Err(AtlasError::InvalidDimensions { width, height });
        }
        if cols == 0 || rows == 0 || !width.is_multiple_of(cols) || !height.is_multiple_of(rows) {
            return Err(AtlasError::InvalidGrid {
                cols,
                rows,
                width,
                height,
            });
        }
        let frame_count = cols.checked_mul(rows).ok_or(AtlasError::InvalidGrid {
            cols,
            rows,
            width,
            height,
        })?;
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
            cols,
            rows,
            frame_count,
            pixel_scale,
            rgba,
        })
    }

    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    #[must_use]
    pub const fn pack_rev(&self) -> u64 {
        self.pack_rev
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn cols(&self) -> u32 {
        self.cols
    }

    #[must_use]
    pub const fn rows(&self) -> u32 {
        self.rows
    }

    #[must_use]
    pub const fn frame_count(&self) -> u32 {
        self.frame_count
    }

    #[must_use]
    pub const fn pixel_scale(&self) -> u8 {
        self.pixel_scale
    }

    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// Exact resident RGBA byte footprint accounted against the `64 MiB` LRU budget.
    #[must_use]
    pub fn byte_size(&self) -> usize {
        self.rgba.len()
    }

    /// Returns `(x, y, frame_width, frame_height)` for `frame_index` wrapped across `cols x rows`.
    #[must_use]
    pub const fn frame_rect(&self, frame_index: u32) -> (u32, u32, u32, u32) {
        let idx = frame_index % self.frame_count;
        let col = idx % self.cols;
        let row = (idx / self.cols) % self.rows;
        let frame_w = self.width / self.cols;
        let frame_h = self.height / self.rows;
        (col * frame_w, row * frame_h, frame_w, frame_h)
    }

    /// Extracts the contiguous `frame_w * frame_h * 4` RGBA8 sub-rectangle for `frame_index`.
    #[must_use]
    pub fn extract_frame_rgba(&self, frame_index: u32) -> Vec<u8> {
        let (fx, fy, fw, fh) = self.frame_rect(frame_index);
        let row_bytes = (fw as usize).saturating_mul(4);
        let sheet_stride = (self.width as usize).saturating_mul(4);
        let mut out = Vec::with_capacity(row_bytes.saturating_mul(fh as usize));
        for dy in 0..fh {
            let src_y = (fy + dy) as usize;
            let start = src_y
                .saturating_mul(sheet_stride)
                .saturating_add((fx as usize).saturating_mul(4));
            let end = start.saturating_add(row_bytes);
            if let Some(slice) = self.rgba.get(start..end) {
                out.extend_from_slice(slice);
            }
        }
        out
    }

    /// Samples the center pixel of `frame_index` as a flat RGBA tint for lightweight
    /// quad compositing without re-decoding source assets.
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
    /// Most recently used slot index.
    head: Option<usize>,
    /// Least recently used slot index.
    tail: Option<usize>,
    evictions: u64,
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
            evictions: 0,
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

        let _ = self.remove(&sheet.key);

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

    /// Fetches `key` and promotes it to MRU head.
    pub fn get(&mut self, key: &str) -> Option<&AtlasSpriteSheet> {
        let &slot = self.index.get(key)?;
        self.move_to_front(slot);
        self.nodes
            .get(slot)
            .and_then(Option::as_ref)
            .map(|n| &n.sheet)
    }

    /// Non-mutating lookup that does not alter LRU recency.
    #[must_use]
    pub fn peek(&self, key: &str) -> Option<&AtlasSpriteSheet> {
        let &slot = self.index.get(key)?;
        self.nodes
            .get(slot)
            .and_then(Option::as_ref)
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
    /// - When `retained_keys` is `None`, all entries from earlier revisions are purged in O(1).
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
        let Some(valid) = retained_keys else {
            let invalidated_entries = self.len();
            let freed_bytes = self.used_bytes;
            self.clear();
            return PackRevSyncReport {
                previous_rev,
                active_rev: self.active_pack_rev,
                invalidated_entries,
                retained_entries: 0,
                freed_bytes,
                ignored_regression: false,
            };
        };

        let mut keys_to_purge = Vec::new();
        for (key, &slot) in &self.index {
            if valid.contains(key) {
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
    pub const fn evictions(&self) -> u64 {
        self.evictions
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
        self.unlink(tail_slot);
        let node = self.free_node(tail_slot)?;
        let _ = self.index.remove(&node.sheet.key);
        self.used_bytes = self.used_bytes.saturating_sub(node.sheet.byte_size());
        self.evictions = self.evictions.saturating_add(1);
        Some(node.sheet)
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

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

#[link(name = "z")]
unsafe extern "C" {
    fn uncompress(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
    ) -> c_int;
}

/// Decodes a standard 8-bit PNG (`color_type = 6` RGBA or `color_type = 2` RGB, non-interlaced,
/// all 5 PNG scanline filters) into `(width, height, rgba_pixels)` using system `libz`.
pub fn decode_png_rgba(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), AtlasError> {
    if bytes.len() < PNG_SIGNATURE.len() || bytes[..8] != PNG_SIGNATURE {
        return Err(AtlasError::InvalidPng("missing PNG signature".into()));
    }

    let mut pos = 8usize;
    let mut ihdr: Option<(u32, u32, u8)> = None;
    let mut idat = Vec::new();
    let mut saw_iend = false;

    while pos < bytes.len() {
        let header = bytes
            .get(pos..pos + 8)
            .ok_or_else(|| AtlasError::InvalidPng("truncated PNG chunk header".into()))?;
        let chunk_len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let chunk_type = [header[4], header[5], header[6], header[7]];
        let data_start = pos + 8;
        let data_end = data_start
            .checked_add(chunk_len)
            .ok_or_else(|| AtlasError::InvalidPng("PNG chunk length overflow".into()))?;
        let crc_end = data_end
            .checked_add(4)
            .ok_or_else(|| AtlasError::InvalidPng("PNG chunk CRC overflow".into()))?;
        let data = bytes
            .get(data_start..data_end)
            .ok_or_else(|| AtlasError::InvalidPng("truncated PNG chunk payload".into()))?;
        let crc_bytes = bytes
            .get(data_end..crc_end)
            .ok_or_else(|| AtlasError::InvalidPng("truncated PNG chunk CRC".into()))?;
        let expected_crc =
            u32::from_be_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]]);
        let actual_crc = crate::headless::crc32(&bytes[pos + 4..data_end]);
        if actual_crc != expected_crc {
            return Err(AtlasError::InvalidPng(format!(
                "CRC mismatch in chunk {:?}",
                chunk_type
            )));
        }

        match &chunk_type {
            b"IHDR" => {
                if ihdr.is_some() || data.len() != 13 {
                    return Err(AtlasError::InvalidPng("invalid or duplicate IHDR".into()));
                }
                let width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                let height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                let bit_depth = data[8];
                let color_type = data[9];
                let compression = data[10];
                let filter = data[11];
                let interlace = data[12];
                if width == 0 || height == 0 || width > MAX_TEXTURE_DIM || height > MAX_TEXTURE_DIM
                {
                    return Err(AtlasError::InvalidPng(format!(
                        "unsupported PNG dimensions {width}x{height}"
                    )));
                }
                if bit_depth != 8 || (color_type != 6 && color_type != 2) {
                    return Err(AtlasError::InvalidPng(format!(
                        "unsupported PNG bit_depth={bit_depth} color_type={color_type}"
                    )));
                }
                if compression != 0 || filter != 0 || interlace != 0 {
                    return Err(AtlasError::InvalidPng(
                        "unsupported PNG compression/filter/interlace mode".into(),
                    ));
                }
                let rgba_len = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|px| px.checked_mul(4))
                    .ok_or_else(|| AtlasError::InvalidPng("PNG dimensions overflow".into()))?;
                if rgba_len > MAX_FRAMEBUFFER_BYTES {
                    return Err(AtlasError::InvalidPng(
                        "PNG exceeds maximum framebuffer cap".into(),
                    ));
                }
                ihdr = Some((width, height, color_type));
            }
            b"IDAT" => {
                if ihdr.is_none() {
                    return Err(AtlasError::InvalidPng("IDAT before IHDR".into()));
                }
                if idat.len().saturating_add(data.len()) > MAX_FRAMEBUFFER_BYTES {
                    return Err(AtlasError::InvalidPng(
                        "compressed PNG IDAT exceeds cap".into(),
                    ));
                }
                idat.extend_from_slice(data);
            }
            b"IEND" => {
                if data.is_empty() {
                    saw_iend = true;
                    break;
                }
                return Err(AtlasError::InvalidPng("non-empty IEND chunk".into()));
            }
            _ => {
                if ihdr.is_none() {
                    return Err(AtlasError::InvalidPng("chunk before IHDR".into()));
                }
            }
        }
        pos = crc_end;
    }

    let (width, height, color_type) =
        ihdr.ok_or_else(|| AtlasError::InvalidPng("missing IHDR chunk".into()))?;
    if !saw_iend || idat.is_empty() {
        return Err(AtlasError::InvalidPng("missing IDAT or IEND chunk".into()));
    }

    let bpp: usize = if color_type == 6 { 4 } else { 3 };
    let row_bytes = (width as usize)
        .checked_mul(bpp)
        .ok_or_else(|| AtlasError::InvalidPng("row byte overflow".into()))?;
    let stride = row_bytes
        .checked_add(1)
        .ok_or_else(|| AtlasError::InvalidPng("scanline stride overflow".into()))?;
    let expected_raw_len = stride
        .checked_mul(height as usize)
        .ok_or_else(|| AtlasError::InvalidPng("scanline buffer overflow".into()))?;

    let mut raw = vec![0u8; expected_raw_len];
    let mut dest_len = expected_raw_len as c_ulong;
    let idat_len = c_ulong::try_from(idat.len())
        .map_err(|_| AtlasError::InvalidPng("IDAT length exceeds c_ulong".into()))?;
    // SAFETY: `raw` has capacity/len `expected_raw_len`, `dest_len` points to its initialized size,
    // and `idat` is a valid slice of `idat_len` bytes.
    let rc = unsafe { uncompress(raw.as_mut_ptr(), &mut dest_len, idat.as_ptr(), idat_len) };
    if rc != 0 || (dest_len as usize) != expected_raw_len {
        return Err(AtlasError::InvalidPng(format!(
            "zlib decompression failed (rc={rc}, got {} of {expected_raw_len} bytes)",
            dest_len
        )));
    }

    let mut unfiltered = vec![0u8; row_bytes * (height as usize)];
    for y in 0..(height as usize) {
        let src_row = &raw[y * stride..(y + 1) * stride];
        let filter_type = src_row[0];
        let payload = &src_row[1..];
        let dst_start = y * row_bytes;
        let (prev_rows, curr_rows) = unfiltered.split_at_mut(dst_start);
        let dst_row = &mut curr_rows[..row_bytes];
        let prev_row = if y == 0 {
            None
        } else {
            Some(&prev_rows[dst_start - row_bytes..dst_start])
        };
        unfilter_scanline(filter_type, bpp, payload, prev_row, dst_row)?;
    }

    if bpp == 4 {
        return Ok((width, height, unfiltered));
    }
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for rgb in unfiltered.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    Ok((width, height, rgba))
}

fn unfilter_scanline(
    filter_type: u8,
    bpp: usize,
    src: &[u8],
    prev: Option<&[u8]>,
    dst: &mut [u8],
) -> Result<(), AtlasError> {
    match filter_type {
        0 => {
            dst.copy_from_slice(src);
        }
        1 => {
            for i in 0..src.len() {
                let a = if i >= bpp { dst[i - bpp] } else { 0 };
                dst[i] = src[i].wrapping_add(a);
            }
        }
        2 => {
            for i in 0..src.len() {
                let b = prev.map_or(0, |p| p[i]);
                dst[i] = src[i].wrapping_add(b);
            }
        }
        3 => {
            for i in 0..src.len() {
                let a = if i >= bpp { dst[i - bpp] } else { 0 };
                let b = prev.map_or(0, |p| p[i]);
                let avg = ((u16::from(a) + u16::from(b)) >> 1) as u8;
                dst[i] = src[i].wrapping_add(avg);
            }
        }
        4 => {
            for i in 0..src.len() {
                let a = if i >= bpp { dst[i - bpp] } else { 0 };
                let b = prev.map_or(0, |p| p[i]);
                let c = if i >= bpp {
                    prev.map_or(0, |p| p[i - bpp])
                } else {
                    0
                };
                dst[i] = src[i].wrapping_add(paeth_predictor(a, b, c));
            }
        }
        other => {
            return Err(AtlasError::InvalidPng(format!(
                "unsupported PNG filter type {other}"
            )));
        }
    }
    Ok(())
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a = i32::from(a);
    let b = i32::from(b);
    let c = i32::from(c);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

// =========================================================================
// 16 OwO Buddies Catalog (prototype-16.html:4072-4240 & spec/buddies/*)
// =========================================================================

/// Canonical metadata for one of the 16 OwO Buddies (`prototype-16.html` order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuddySpec {
    pub id: &'static str,
    pub title: &'static str,
    pub tagline: &'static str,
    pub index: usize,
}

/// All 16 canonical OwO Buddies in exact Variant `#16` picker order.
pub const ALL_BUDDIES: [BuddySpec; 16] = [
    BuddySpec {
        id: "pincer",
        title: "Snappy Guard",
        tagline: "Snips stray bugs before they reach main.",
        index: 0,
    },
    BuddySpec {
        id: "owo_bot",
        title: "Curious Bot",
        tagline: "Cheerful desk-bot wired for clean builds.",
        index: 1,
    },
    BuddySpec {
        id: "neko",
        title: "Cozy Napper",
        tagline: "Claims the warmest keycap, ships anyway.",
        index: 2,
    },
    BuddySpec {
        id: "clack",
        title: "Tactile Ace",
        tagline: "Lives for crisp switches and zero latency.",
        index: 3,
    },
    BuddySpec {
        id: "pip",
        title: "Tiny Boss",
        tagline: "Small sprite with huge roadmap energy.",
        index: 4,
    },
    BuddySpec {
        id: "hex",
        title: "Arcane Coder",
        tagline: "Brews cursed one-liners into pure gold.",
        index: 5,
    },
    BuddySpec {
        id: "spark",
        title: "Chaos Gremlin",
        tagline: "Moves fast, breaks lint, fixes it faster.",
        index: 6,
    },
    BuddySpec {
        id: "wisp",
        title: "Void Scout",
        tagline: "Drifts silently through logs and edge cases.",
        index: 7,
    },
    BuddySpec {
        id: "hoot",
        title: "Night Owl",
        tagline: "Sharpest at 2am with fresh coffee and docs.",
        index: 8,
    },
    BuddySpec {
        id: "squid",
        title: "Multi-Tasker",
        tagline: "Eight arms, eight panes, zero dropped tasks.",
        index: 9,
    },
    BuddySpec {
        id: "sprout",
        title: "Zen Scholar",
        tagline: "Grows steady green builds with patient care.",
        index: 10,
    },
    BuddySpec {
        id: "byte",
        title: "Snarky Critic",
        tagline: "Counts every allocation and judges bloat.",
        index: 11,
    },
    BuddySpec {
        id: "moth",
        title: "Lamp Seeker",
        tagline: "Drawn straight to bright terminals and LEDs.",
        index: 12,
    },
    BuddySpec {
        id: "bolt",
        title: "Speedrunner",
        tagline: "Chases sub-second builds and world records.",
        index: 13,
    },
    BuddySpec {
        id: "shell",
        title: "Stoic Knight",
        tagline: "Unshakable guard for prod and flaky tests.",
        index: 14,
    },
    BuddySpec {
        id: "cloud",
        title: "Daydreamer",
        tagline: "Drifts through big ideas and soft landings.",
        index: 15,
    },
];

/// Four canonical animation rows in every `512x256` (`8x4` `64x64`) OwO Buddy sprite sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BuddyPose {
    #[default]
    Typing = 0,
    Waving = 1,
    Snoozing = 2,
    Alarmed = 3,
}

impl BuddyPose {
    #[must_use]
    pub const fn row(self) -> u32 {
        self as u32
    }

    /// Exact per-frame cadence from `spec/buddies/manifest.json` (`125 / 125 / 500 / 110 ms`).
    #[must_use]
    pub const fn frame_duration_ms(self) -> u64 {
        match self {
            Self::Typing | Self::Waving => 125,
            Self::Snoozing => 500,
            Self::Alarmed => 110,
        }
    }

    /// Returns the column frame (`0..8`) for `now_ms`, preserving pose row when `reduce_motion` is true.
    #[must_use]
    pub const fn col_index(self, now_ms: u64, reduce_motion: bool) -> u32 {
        if reduce_motion {
            0
        } else {
            ((now_ms / self.frame_duration_ms()) % 8) as u32
        }
    }
}

/// Returns logical-point `(dx, dy)` pose-synced bob offsets for buddy hats and accessories
/// aligned to the 8-frame sheet cadence (`prototype-16.html:2646-2666`).
///
/// Offsets are expressed in 1/16ths of `rect` (matching the canonical `16x16` buddy pixel grid)
/// and horizontally mirrored when `flip_x` is `true`.
#[must_use]
pub fn buddy_overlay_bob_offset(
    pose: BuddyPose,
    frame_idx: u32,
    rect: Rect,
    flip_x: bool,
) -> (f64, f64) {
    let col = (frame_idx % 8) as usize;
    let (grid_dx, grid_dy): (f64, f64) = match pose {
        BuddyPose::Typing => {
            const DY: [f64; 8] = [0.0, 0.0, -1.0, -1.0, 0.0, 0.0, -1.0, -1.0];
            (0.0, DY[col])
        }
        BuddyPose::Waving => {
            const DY: [f64; 8] = [0.0, -1.0, -2.0, -1.0, 0.0, -1.0, -2.0, -1.0];
            (0.0, DY[col])
        }
        BuddyPose::Snoozing => {
            const DY: [f64; 8] = [0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0];
            (0.0, DY[col])
        }
        BuddyPose::Alarmed => {
            const DX: [f64; 8] = [-1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0];
            (DX[col], 0.0)
        }
    };
    let signed_dx = if flip_x { -grid_dx } else { grid_dx };
    (
        rect.width * (signed_dx / 16.0),
        rect.height * (grid_dy / 16.0),
    )
}

/// Returns the canonical biome rim glow RGB tint behind Fun-mode buddy sprites.
#[must_use]
pub const fn biome_rim_glow_color(biome_id: &str) -> ColorRgba {
    match biome_id.as_bytes() {
        b"space" => ColorRgba::rgb(0x38, 0xbd, 0xf8),
        b"christmas" => ColorRgba::rgb(0xf8, 0x71, 0x71),
        b"cozy-studio" => ColorRgba::rgb(0xf5, 0x9e, 0x0b),
        b"deep-ocean" => ColorRgba::rgb(0x2d, 0xd4, 0xbf),
        b"sakura-shrine" => ColorRgba::rgb(0xf4, 0x72, 0xb6),
        b"cyber-arcade" => ColorRgba::rgb(0xe8, 0x79, 0xf9),
        b"enchanted-forest" => ColorRgba::rgb(0xa3, 0xe6, 0x35),
        b"fourth-of-july" => ColorRgba::rgb(0xf4, 0x3f, 0x5e),
        b"halloween" => ColorRgba::rgb(0xfb, 0x92, 0x3c),
        _ => ColorRgba::rgb(0xff, 0x9f, 0x1c),
    }
}

fn build_silhouette_shadow(rgba: &[u8]) -> Arc<Vec<u8>> {
    let mut out = vec![0u8; rgba.len()];
    for (src, dst) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<4>().0.iter_mut())
    {
        if src[3] > 0 {
            dst[3] = ((u16::from(src[3]) * 166 + 127) / 255) as u8;
        }
    }
    Arc::new(out)
}

/// Optional status marker overlaid on the upper-right corner of a buddy sprite
/// (matching all 6 cells in `spec/buddies/manifest.json` `markers.items`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BuddyBadge {
    #[default]
    None,
    SleepZz,
    AlertBang,
    AlarmQuestion,
    ThinkingDots,
    OkCheck,
    Star,
}

/// Composite rendering style options passed to [`BuddyCatalog::push_buddy_composite`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuddyStyle<'a> {
    pub flip_x: bool,
    pub hat: BuddyHat,
    pub accessory: BuddyAccessory,
    pub badge: BuddyBadge,
    pub biome_id: &'a str,
    pub z_layer: u8,
}

impl<'a> BuddyStyle<'a> {
    #[must_use]
    pub const fn plain(biome_id: &'a str, z_layer: u8) -> Self {
        Self {
            flip_x: false,
            hat: BuddyHat::None,
            accessory: BuddyAccessory::None,
            badge: BuddyBadge::None,
            biome_id,
            z_layer,
        }
    }
}

/// Owned metadata for a canonical or runtime-loaded buddy entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuddyEntryMeta {
    pub id: String,
    pub title: String,
    pub tagline: String,
}

#[derive(Debug, Clone)]
struct RuntimeBuddyRecord {
    meta: BuddyEntryMeta,
    sheet: AtlasSpriteSheet,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum BuddyFrameKey {
    Canonical {
        index: usize,
        linear_frame: u32,
        shadow: bool,
    },
    Runtime {
        id: String,
        linear_frame: u32,
        shadow: bool,
    },
}

#[derive(Debug)]
struct CachedBuddyFrame {
    width: u32,
    height: u32,
    rgba: Arc<Vec<u8>>,
    byte_len: usize,
    last_used: AtomicU64,
}

#[derive(Debug)]
struct BuddyFrameLru {
    max_bytes: usize,
    used_bytes: usize,
    evictions: u64,
    entries: HashMap<BuddyFrameKey, CachedBuddyFrame>,
}

impl BuddyFrameLru {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            evictions: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&self, key: &BuddyFrameKey, tick: u64) -> Option<(u32, u32, Arc<Vec<u8>>)> {
        let entry = self.entries.get(key)?;
        entry.last_used.store(tick, Ordering::Relaxed);
        Some((entry.width, entry.height, Arc::clone(&entry.rgba)))
    }

    fn insert(
        &mut self,
        key: BuddyFrameKey,
        width: u32,
        height: u32,
        rgba: Arc<Vec<u8>>,
        tick: u64,
    ) {
        let byte_len = rgba.len();
        if byte_len == 0 || byte_len > self.max_bytes {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(prev.byte_len);
        }
        while !self.entries.is_empty()
            && self.used_bytes.saturating_add(byte_len) > self.max_bytes
        {
            let Some(victim_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_key) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.byte_len);
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        if self.used_bytes.saturating_add(byte_len) <= self.max_bytes {
            self.used_bytes = self.used_bytes.saturating_add(byte_len);
            self.entries.insert(
                key,
                CachedBuddyFrame {
                    width,
                    height,
                    rgba,
                    byte_len,
                    last_used: AtomicU64::new(tick),
                },
            );
        }
    }

    fn invalidate_runtime_buddy(&mut self, buddy_id: &str) {
        self.entries.retain(|k, _| {
            !matches!(k, BuddyFrameKey::Runtime { id, .. } if id == buddy_id)
        });
        self.used_bytes = self.entries.values().map(|e| e.byte_len).sum();
    }

    fn clear(&mut self) -> usize {
        let freed = self.used_bytes;
        self.entries.clear();
        self.used_bytes = 0;
        freed
    }
}

/// Fast cached catalog of OwO Buddy RGBA8 PNG-32 sprite sheets.
///
/// - Loads runtime buddy packs from `$OWO_HOME/packs/` and `$OWO_HOME/buddy/global/buddies/`.
/// - Ships ZERO embedded PNG bytes and starts empty until runtime packs are loaded from disk (`CHARTER.md` §5).
/// - Bounds extracted RGBA frames and drop-shadow silhouettes to `<= 12 MiB` LRU
///   ([`MAX_BUDDY_DECODED_FRAMES_BYTES`]).
#[derive(Debug)]
pub struct BuddyCatalog {
    owo_home: Option<PathBuf>,
    sheets: [OnceLock<Option<AtlasSpriteSheet>>; 16],
    runtime: RwLock<Vec<RuntimeBuddyRecord>>,
    frames_lru: RwLock<BuddyFrameLru>,
    frame_clock: AtomicU64,
}

impl Default for BuddyCatalog {
    fn default() -> Self {
        Self::new_empty()
    }
}

impl BuddyCatalog {
    /// Returns the process-global cached [`BuddyCatalog`] resolving `$OWO_HOME` or `$HOME/.owo`.
    #[must_use]
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<BuddyCatalog> = OnceLock::new();
        GLOBAL.get_or_init(|| Self::load_from_dir(resolve_default_owo_home().as_deref()))
    }

    /// Constructs an empty [`BuddyCatalog`] with no pre-configured disk root.
    ///
    /// [`Self::is_empty`] is `true` until runtime packs are registered via
    /// [`Self::register_runtime_buddy`].
    #[must_use]
    pub fn new_empty() -> Self {
        Self::load_from_dir(None)
    }

    /// Constructs a [`BuddyCatalog`] that checks `owo_home/buddy/global/buddies/<id>/sheet.png`
    /// (strictly `O_NOFOLLOW`), with zero embedded PNG fallbacks.
    #[must_use]
    pub fn load_from_dir(owo_home: Option<&Path>) -> Self {
        Self {
            owo_home: owo_home.map(Path::to_path_buf),
            sheets: std::array::from_fn(|_| OnceLock::new()),
            runtime: RwLock::new(Vec::new()),
            frames_lru: RwLock::new(BuddyFrameLru::new(MAX_BUDDY_DECODED_FRAMES_BYTES)),
            frame_clock: AtomicU64::new(0),
        }
    }

    /// Overrides the decoded-frame LRU byte ceiling (useful for tests or tighter budgets).
    #[must_use]
    pub fn with_decoded_frame_budget(self, max_bytes: usize) -> Self {
        if let Ok(mut guard) = self.frames_lru.write() {
            guard.max_bytes = max_bytes;
            let _ = guard.clear();
        }
        self
    }

    /// Configured byte ceiling for the decoded-frame LRU cache.
    #[must_use]
    pub fn decoded_frame_budget_bytes(&self) -> usize {
        self.frames_lru
            .read()
            .map_or(MAX_BUDDY_DECODED_FRAMES_BYTES, |g| g.max_bytes)
    }

    /// Current byte residency of cached decoded Buddy frames and shadows.
    #[must_use]
    pub fn decoded_frame_bytes(&self) -> usize {
        self.frames_lru.read().map_or(0, |g| g.used_bytes)
    }

    /// Number of decoded Buddy frames currently cached.
    #[must_use]
    pub fn decoded_frame_count(&self) -> usize {
        self.frames_lru.read().map_or(0, |g| g.entries.len())
    }

    /// Cumulative LRU evictions performed on the decoded-frame cache.
    #[must_use]
    pub fn decoded_frame_evictions(&self) -> u64 {
        self.frames_lru.read().map_or(0, |g| g.evictions)
    }

    /// Evicts all cached decoded RGBA frames and drop-shadow silhouettes under memory pressure,
    /// returning the number of freed bytes. Subsequent lookups re-extract cleanly on demand.
    pub fn purge_decoded_frames(&self) -> usize {
        self.frames_lru.write().map_or(0, |mut g| g.clear())
    }

    fn next_frame_tick(&self) -> u64 {
        self.frame_clock.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    /// Looks up a canonical [`BuddySpec`] by slug (`"pincer"`..`"cloud"`).
    #[must_use]
    pub fn spec(buddy_id: &str) -> Option<&'static BuddySpec> {
        ALL_BUDDIES.iter().find(|s| s.id == buddy_id)
    }

    /// Returns a canonical buddy's index (`0..16`) or `None` if unknown.
    #[must_use]
    pub fn index_of(buddy_id: &str) -> Option<usize> {
        Self::spec(buddy_id).map(|s| s.index)
    }

    /// Registers or replaces a runtime buddy pack loaded from disk, invalidating cached frames
    /// for `id` so hot reloads take effect immediately.
    pub fn register_runtime_buddy(
        &self,
        id: String,
        title: String,
        tagline: String,
        sheet: AtlasSpriteSheet,
    ) {
        if let Ok(mut guard) = self.runtime.write() {
            let record = RuntimeBuddyRecord {
                meta: BuddyEntryMeta {
                    id: id.clone(),
                    title,
                    tagline,
                },
                sheet,
            };
            if let Some(existing) = guard.iter_mut().find(|r| r.meta.id == id) {
                *existing = record;
            } else {
                guard.push(record);
            }
        }
        if let Ok(mut fguard) = self.frames_lru.write() {
            fguard.invalidate_runtime_buddy(&id);
        }
    }

    /// Number of runtime buddy packs registered from disk.
    #[must_use]
    pub fn runtime_buddy_count(&self) -> usize {
        self.runtime.read().map_or(0, |g| g.len())
    }

    /// Returns `true` when zero runtime buddy packs are loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of buddies currently available in this catalog.
    #[must_use]
    pub fn len(&self) -> usize {
        self.runtime_buddy_count()
    }

    /// Returns `true` if `buddy_id` is registered as a runtime pack.
    #[must_use]
    pub fn has_buddy(&self, buddy_id: &str) -> bool {
        self.runtime
            .read()
            .ok()
            .is_some_and(|g| g.iter().any(|r| r.meta.id == buddy_id))
    }

    /// Returns ordered metadata for all currently available runtime buddies.
    #[must_use]
    pub fn all_entries(&self) -> Vec<BuddyEntryMeta> {
        let mut out: Vec<BuddyEntryMeta> = Vec::new();
        if let Ok(guard) = self.runtime.read() {
            for rec in guard.iter() {
                if let Some(existing) = out.iter_mut().find(|e| e.id == rec.meta.id) {
                    *existing = rec.meta.clone();
                } else {
                    out.push(rec.meta.clone());
                }
            }
        }
        out
    }

    /// Looks up metadata for `buddy_id` across loaded runtime buddy packs (falling back to spec defaults).
    #[must_use]
    pub fn entry_meta(&self, buddy_id: &str) -> Option<BuddyEntryMeta> {
        if let Ok(guard) = self.runtime.read() {
            if let Some(rec) = guard.iter().find(|r| r.meta.id == buddy_id) {
                return Some(rec.meta.clone());
            }
        }
        Self::spec(buddy_id).map(|spec| BuddyEntryMeta {
            id: spec.id.to_owned(),
            title: spec.title.to_owned(),
            tagline: spec.tagline.to_owned(),
        })
    }

    /// Returns a cloned [`AtlasSpriteSheet`] for `buddy_id` if loaded in this catalog.
    #[must_use]
    pub fn sheet_for_id(&self, buddy_id: &str) -> Option<AtlasSpriteSheet> {
        if let Ok(guard) = self.runtime.read() {
            if let Some(rec) = guard.iter().find(|r| r.meta.id == buddy_id) {
                return Some(rec.sheet.clone());
            }
        }
        let idx = Self::index_of(buddy_id)?;
        self.load_sheet_for_index(idx).cloned()
    }

    fn load_sheet_for_index(&self, idx: usize) -> Option<&AtlasSpriteSheet> {
        let spec = ALL_BUDDIES.get(idx)?;
        let cell = self.sheets.get(idx)?;
        cell.get_or_init(|| {
            if let Some(root) = &self.owo_home {
                let candidate = root
                    .join("buddy")
                    .join("global")
                    .join("buddies")
                    .join(spec.id)
                    .join("sheet.png");
                if let Ok(bytes) = crate::pack_loader::read_regular_file_nofollow(
                    &candidate,
                    owo_packs::MAX_DECODED_RGBA_BYTES as usize,
                ) {
                    if let Ok((w, h, rgba)) = decode_png_rgba(&bytes) {
                        if w == 512 && h == 256 {
                            if let Ok(sheet) =
                                AtlasSpriteSheet::new_grid(spec.id, 0, w, h, 8, 4, rgba)
                            {
                                return Some(sheet);
                            }
                        }
                    }
                }
            }
            None
        })
        .as_ref()
    }

    fn runtime_frame_rgba_with_dims(
        &self,
        buddy_id: &str,
        pose: BuddyPose,
        frame_idx: u32,
    ) -> Option<(u32, u32, Arc<Vec<u8>>)> {
        let linear_frame = {
            let guard = self.runtime.read().ok()?;
            let rec = guard.iter().find(|r| r.meta.id == buddy_id)?;
            let cols = rec.sheet.cols().max(1);
            let rows = rec.sheet.rows().max(1);
            let row = pose.row().min(rows - 1);
            row.saturating_mul(cols).saturating_add(frame_idx % cols)
        };
        let key = BuddyFrameKey::Runtime {
            id: buddy_id.to_owned(),
            linear_frame,
            shadow: false,
        };
        let tick = self.next_frame_tick();
        if let Ok(fguard) = self.frames_lru.read() {
            if let Some(hit) = fguard.get(&key, tick) {
                return Some(hit);
            }
        }
        let (fw, fh, extracted) = {
            let guard = self.runtime.read().ok()?;
            let rec = guard.iter().find(|r| r.meta.id == buddy_id)?;
            let (_, _, fw, fh) = rec.sheet.frame_rect(linear_frame);
            (fw, fh, Arc::new(rec.sheet.extract_frame_rgba(linear_frame)))
        };
        if let Ok(mut fguard) = self.frames_lru.write() {
            fguard.insert(key, fw, fh, Arc::clone(&extracted), tick);
        }
        Some((fw, fh, extracted))
    }

    /// Returns a cached `(frame_w, frame_h, rgba)` frame for `(buddy_id, pose, frame_idx)`.
    #[must_use]
    pub fn frame_rgba_with_dims(
        &self,
        buddy_id: &str,
        pose: BuddyPose,
        frame_idx: u32,
    ) -> Option<(u32, u32, Arc<Vec<u8>>)> {
        if let Some(hit) = self.runtime_frame_rgba_with_dims(buddy_id, pose, frame_idx) {
            return Some(hit);
        }

        let idx = Self::index_of(buddy_id)?;
        let linear_frame = pose.row() * 8 + (frame_idx % 8);
        let key = BuddyFrameKey::Canonical {
            index: idx,
            linear_frame,
            shadow: false,
        };
        let tick = self.next_frame_tick();

        if let Ok(guard) = self.frames_lru.read() {
            if let Some(hit) = guard.get(&key, tick) {
                return Some(hit);
            }
        }

        let sheet = self.load_sheet_for_index(idx)?;
        let extracted = Arc::new(sheet.extract_frame_rgba(linear_frame));
        if let Ok(mut guard) = self.frames_lru.write() {
            guard.insert(key, 64, 64, Arc::clone(&extracted), tick);
        }
        Some((64, 64, extracted))
    }

    /// Returns a cached RGBA8 frame for `(buddy_id, pose, frame_idx)` (`frame_idx % cols`).
    #[must_use]
    pub fn frame_rgba(
        &self,
        buddy_id: &str,
        pose: BuddyPose,
        frame_idx: u32,
    ) -> Option<Arc<Vec<u8>>> {
        self.frame_rgba_with_dims(buddy_id, pose, frame_idx)
            .map(|(_, _, rgba)| rgba)
    }

    fn frame_shadow_rgba_with_dims(
        &self,
        buddy_id: &str,
        pose: BuddyPose,
        frame_idx: u32,
        fw: u32,
        fh: u32,
        rgba: &[u8],
    ) -> Arc<Vec<u8>> {
        let runtime_linear = self.runtime.read().ok().and_then(|g| {
            let rec = g.iter().find(|r| r.meta.id == buddy_id)?;
            let cols = rec.sheet.cols().max(1);
            let rows = rec.sheet.rows().max(1);
            let row = pose.row().min(rows - 1);
            Some(row.saturating_mul(cols).saturating_add(frame_idx % cols))
        });
        let key = if let Some(linear_frame) = runtime_linear {
            BuddyFrameKey::Runtime {
                id: buddy_id.to_owned(),
                linear_frame,
                shadow: true,
            }
        } else if let Some(idx) = Self::index_of(buddy_id) {
            let linear_frame = pose.row() * 8 + (frame_idx % 8);
            BuddyFrameKey::Canonical {
                index: idx,
                linear_frame,
                shadow: true,
            }
        } else {
            return build_silhouette_shadow(rgba);
        };
        let tick = self.next_frame_tick();
        if let Ok(guard) = self.frames_lru.read() {
            if let Some((_, _, cached)) = guard.get(&key, tick) {
                return cached;
            }
        }
        let shadow = build_silhouette_shadow(rgba);
        if let Ok(mut guard) = self.frames_lru.write() {
            guard.insert(key, fw, fh, Arc::clone(&shadow), tick);
        }
        shadow
    }

    /// Pushes a buddy sprite together with Fun-mode `2px` drop shadow, subtle biome rim glow,
    /// and pose-synced accessory, hat, and status badge (`zZ` / `!` / `?`).
    pub fn push_buddy_composite(
        &self,
        scene: &mut RenderScene,
        id: &str,
        buddy_id: &str,
        pose_frame: (BuddyPose, u32),
        rect: Rect,
        style: BuddyStyle<'_>,
    ) {
        let (pose, frame_idx) = pose_frame;
        let (resolved_id, frame) = match self.frame_rgba_with_dims(buddy_id, pose, frame_idx) {
            Some(f) => (buddy_id, Some(f)),
            None if buddy_id != "owo_bot" => {
                ("owo_bot", self.frame_rgba_with_dims("owo_bot", pose, frame_idx))
            }
            None => (buddy_id, None),
        };
        if let Some((fw, fh, rgba)) = frame {
            if scene.display_mode == DisplayMode::Fun {
                let rim = biome_rim_glow_color(style.biome_id);
                let rim_radius = (rect.width * 0.62).clamp(14.0, 28.0);
                scene.push_glow(SceneGlow::new(
                    format!("{id}_rim_glow"),
                    rect.x + rect.width * 0.5,
                    rect.y + rect.height * 0.5,
                    rim_radius,
                    [
                        ColorRgba::rgba(rim.r, rim.g, rim.b, 64),
                        ColorRgba::rgba(rim.r, rim.g, rim.b, 24),
                        ColorRgba::rgba(rim.r, rim.g, rim.b, 0),
                    ],
                    style.z_layer,
                ));
                let shadow_rgba =
                    self.frame_shadow_rgba_with_dims(resolved_id, pose, frame_idx, fw, fh, &rgba);
                scene.push_sprite(
                    SceneSprite::new(
                        format!("{id}_shadow"),
                        Rect::new(rect.x, rect.y + 2.0, rect.width, rect.height),
                        fw,
                        fh,
                        shadow_rgba,
                    )
                    .with_flip_x(style.flip_x)
                    .with_z_layer(style.z_layer),
                );
            }
            scene.push_sprite(
                SceneSprite::new(id, rect, fw, fh, rgba)
                    .with_flip_x(style.flip_x)
                    .with_z_layer(style.z_layer),
            );
            self.push_buddy_overlays(scene, id, pose_frame, rect, style);
        }
    }

    /// Pushes pose-synced accessory, hat, and status badge (`zZ` / `!` / `?`) overlays aligned to `rect`.
    pub fn push_buddy_overlays(
        &self,
        scene: &mut RenderScene,
        id: &str,
        pose_frame: (BuddyPose, u32),
        rect: Rect,
        style: BuddyStyle<'_>,
    ) {
        let (pose, frame_idx) = pose_frame;
        let (bob_dx, bob_dy) = buddy_overlay_bob_offset(pose, frame_idx, rect, style.flip_x);
        let overlay_rect = Rect::new(rect.x + bob_dx, rect.y + bob_dy, rect.width, rect.height);
        if let Some(acc_sprite) = buddy_accessory_sprite(
            &format!("{id}_acc"),
            style.accessory,
            overlay_rect,
            style.flip_x,
            style.z_layer,
        ) {
            scene.push_sprite(acc_sprite);
        }
        if let Some(hat_sprite) = buddy_hat_sprite(
            &format!("{id}_hat"),
            style.hat,
            style.biome_id,
            overlay_rect,
            style.flip_x,
            style.z_layer,
        ) {
            scene.push_sprite(hat_sprite);
        }
        if let Some(badge_pixels) = buddy_badge_rgba(style.badge) {
            let badge_sz = (rect.width * 0.34).clamp(10.0, 16.0);
            scene.push_sprite(
                SceneSprite::new(
                    format!("{id}_badge"),
                    Rect::new(
                        rect.right() - badge_sz * 0.75,
                        rect.y - badge_sz * 0.15,
                        badge_sz,
                        badge_sz,
                    ),
                    12,
                    12,
                    badge_pixels,
                )
                .with_z_layer(style.z_layer),
            );
        }
    }
}

fn resolve_default_owo_home() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("OWO_HOME") {
        if !v.is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".owo"))
}

/// Renders a cached `12x12` RGBA8 pixel buffer for the given [`BuddyBadge`] marker cell.
#[must_use]
pub fn buddy_badge_rgba(badge: BuddyBadge) -> Option<Arc<Vec<u8>>> {
    match badge {
        BuddyBadge::None => None,
        BuddyBadge::SleepZz => {
            static ZZ: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
            Some(Arc::clone(ZZ.get_or_init(|| {
                let mut c = PixelCanvas::new(12, 12);
                let fg = ColorRgba::rgb(0x8d, 0xb4, 0xff);
                // Small 'z' lower-left.
                c.rect(1, 6, 4, 1, fg);
                c.rect(3, 7, 1, 1, fg);
                c.rect(2, 8, 1, 1, fg);
                c.rect(1, 9, 4, 1, fg);
                // Larger 'Z' upper-right.
                c.rect(6, 1, 5, 1, ColorRgba::rgb(0xff, 0xff, 0xff));
                c.rect(9, 2, 1, 1, ColorRgba::rgb(0xff, 0xff, 0xff));
                c.rect(8, 3, 1, 1, ColorRgba::rgb(0xff, 0xff, 0xff));
                c.rect(7, 4, 1, 1, ColorRgba::rgb(0xff, 0xff, 0xff));
                c.rect(6, 5, 5, 1, ColorRgba::rgb(0xff, 0xff, 0xff));
                c.into_arc()
            })))
        }
        BuddyBadge::AlertBang => {
            static BANG: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
            Some(Arc::clone(BANG.get_or_init(|| {
                let mut c = PixelCanvas::new(12, 12);
                c.rect(4, 1, 4, 7, ColorRgba::rgb(0xe3, 0xb3, 0x41));
                c.rect(5, 2, 2, 5, ColorRgba::rgb(0xff, 0xff, 0xff));
                c.rect(4, 9, 4, 3, ColorRgba::rgb(0xe3, 0xb3, 0x41));
                c.rect(5, 10, 2, 1, ColorRgba::rgb(0xff, 0xff, 0xff));
                c.into_arc()
            })))
        }
        BuddyBadge::AlarmQuestion => {
            static QUEST: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
            Some(Arc::clone(QUEST.get_or_init(|| {
                let mut c = PixelCanvas::new(12, 12);
                let red = ColorRgba::rgb(0xff, 0x6a, 0x5c);
                let white = ColorRgba::rgb(0xff, 0xff, 0xff);
                c.rect(3, 1, 6, 2, red);
                c.rect(7, 3, 2, 2, red);
                c.rect(5, 5, 3, 2, red);
                c.rect(5, 9, 2, 2, red);
                c.rect(4, 2, 4, 1, white);
                c.rect(5, 10, 2, 1, white);
                c.into_arc()
            })))
        }
        BuddyBadge::ThinkingDots => {
            static THINK: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
            Some(Arc::clone(THINK.get_or_init(|| {
                let mut c = PixelCanvas::new(12, 12);
                let cyan = ColorRgba::rgb(0x39, 0xc5, 0xcf);
                let white = ColorRgba::rgb(0xff, 0xff, 0xff);
                c.rect(1, 3, 10, 6, cyan);
                c.rect(2, 2, 8, 8, cyan);
                c.rect(2, 5, 2, 2, white);
                c.rect(5, 5, 2, 2, white);
                c.rect(8, 5, 2, 2, white);
                c.into_arc()
            })))
        }
        BuddyBadge::OkCheck => {
            static OK: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
            Some(Arc::clone(OK.get_or_init(|| {
                let mut c = PixelCanvas::new(12, 12);
                let green = ColorRgba::rgb(0x56, 0xd3, 0x64);
                let white = ColorRgba::rgb(0xff, 0xff, 0xff);
                c.rect(1, 2, 10, 8, green);
                c.rect(2, 1, 8, 10, green);
                c.rect(3, 6, 1, 2, white);
                c.rect(4, 7, 2, 2, white);
                c.rect(6, 5, 1, 2, white);
                c.rect(7, 4, 1, 2, white);
                c.rect(8, 3, 1, 2, white);
                c.into_arc()
            })))
        }
        BuddyBadge::Star => {
            static STAR: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
            Some(Arc::clone(STAR.get_or_init(|| {
                let mut c = PixelCanvas::new(12, 12);
                let brass = ColorRgba::rgb(0xc8, 0xa8, 0x6b);
                let white = ColorRgba::rgb(0xff, 0xff, 0xff);
                c.rect(5, 1, 2, 10, brass);
                c.rect(1, 4, 10, 2, brass);
                c.rect(3, 3, 6, 5, brass);
                c.rect(2, 8, 2, 2, brass);
                c.rect(8, 8, 2, 2, brass);
                c.rect(5, 4, 2, 2, white);
                c.into_arc()
            })))
        }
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
