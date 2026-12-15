//! Safe lifetime-bound Kitty Graphics Protocol wrappers (`<ghostty/vt/kitty_graphics.h>`).
//!
//! Security boundary (`#344`, `CHARTER.md` Pillar 2):
//! - `KITTY_IMAGE_MEDIUM_FILE`, `KITTY_IMAGE_MEDIUM_TEMP_FILE`, and
//!   `KITTY_IMAGE_MEDIUM_SHARED_MEM` remain permanently disabled (no enable API is exposed).
//! - Optional PNG decoding is registered through a single `OnceLock::get_or_init` barrier because
//!   `ghostty_sys_set` is process-global and not thread-safe.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr;
use std::sync::OnceLock;

use crate::sys;
use crate::terminal::GhosttyTerminal;
use crate::{check_result, VtError};

/// Decoded 8-bit RGBA image returned by a registered PNG decoder callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPng {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA8 pixel buffer (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

/// Pure function signature accepted by [`register_png_decoder`].
pub type PngDecoderFn = fn(&[u8]) -> Option<DecodedPng>;

static PNG_DECODER: OnceLock<PngDecoderFn> = OnceLock::new();
static PNG_REGISTER_RESULT: OnceLock<Result<(), VtError>> = OnceLock::new();

unsafe extern "C" fn decode_png_trampoline(
    _userdata: *mut c_void,
    allocator: *const sys::GhosttyAllocator,
    data: *const u8,
    data_len: usize,
    out: *mut sys::GhosttySysImage,
) -> bool {
    if out.is_null() || (data.is_null() && data_len > 0) {
        return false;
    }
    let Some(decoder) = PNG_DECODER.get().copied() else {
        return false;
    };
    let input = if data_len == 0 {
        &[][..]
    } else {
        // SAFETY: `libghostty-vt` guarantees `data` is valid for `data_len` bytes during the callback.
        unsafe { std::slice::from_raw_parts(data, data_len) }
    };

    let decoded = match std::panic::catch_unwind(|| decoder(input)) {
        Ok(Some(img)) => img,
        Ok(None) | Err(_) => return false,
    };

    let expected_len = match (decoded.width as usize)
        .checked_mul(decoded.height as usize)
        .and_then(|px| px.checked_mul(4))
    {
        Some(len) if len > 0 && len == decoded.rgba.len() => len,
        _ => return false,
    };

    // SAFETY: `allocator` is borrowed from Ghostty for the callback duration; Ghostty owns the
    // returned buffer once we return `true` and frees it using `data_len`.
    let dst = unsafe { sys::ghostty_alloc(allocator, expected_len) };
    if dst.is_null() {
        return false;
    }

    // SAFETY: `dst` is freshly allocated with `expected_len` bytes and non-overlapping with `decoded.rgba`.
    unsafe {
        ptr::copy_nonoverlapping(decoded.rgba.as_ptr(), dst, expected_len);
        (*out).width = decoded.width;
        (*out).height = decoded.height;
        (*out).data = dst;
        (*out).data_len = expected_len;
    }
    true
}

/// Registers a process-global PNG decoder for Kitty graphics `f=100` payloads.
///
/// Serialized by a single `OnceLock::get_or_init` barrier so concurrent callers block until
/// `ghostty_sys_set` finishes. Call at startup before feeding PNG Kitty graphics sequences.
///
/// Returns `Ok(true)` if this call installed the decoder, or `Ok(false)` if a decoder was already
/// registered earlier in this process.
pub fn register_png_decoder(decoder: PngDecoderFn) -> Result<bool, VtError> {
    let mut installed = false;
    let res = *PNG_REGISTER_RESULT.get_or_init(|| {
        let _ = PNG_DECODER.set(decoder);
        installed = true;
        let cb: sys::GhosttySysDecodePngFn = decode_png_trampoline;
        // SAFETY: `GHOSTTY_SYS_OPT_DECODE_PNG` takes the function pointer directly as `*const c_void`.
        // Executed inside `OnceLock::get_or_init` so concurrent callers wait until completion.
        check_result(unsafe {
            sys::ghostty_sys_set(sys::GHOSTTY_SYS_OPT_DECODE_PNG, cb as *const c_void)
        })
    });
    res.map(|()| installed)
}

/// Decoded pixel format reported by [`KittyGraphicsImage::format`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KittyImageFormat {
    Rgb,
    Rgba,
    GrayAlpha,
    Gray,
}

impl KittyImageFormat {
    fn from_raw(raw: sys::GhosttyKittyImageFormat) -> Option<Self> {
        match raw {
            sys::GHOSTTY_KITTY_IMAGE_FORMAT_RGB => Some(Self::Rgb),
            sys::GHOSTTY_KITTY_IMAGE_FORMAT_RGBA => Some(Self::Rgba),
            sys::GHOSTTY_KITTY_IMAGE_FORMAT_GRAY_ALPHA => Some(Self::GrayAlpha),
            sys::GHOSTTY_KITTY_IMAGE_FORMAT_GRAY => Some(Self::Gray),
            _ => None,
        }
    }

    #[must_use]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Gray => 1,
            Self::GrayAlpha => 2,
            Self::Rgb => 3,
            Self::Rgba => 4,
        }
    }
}

/// Draw layer relative to terminal cell backgrounds and text (`GhosttyImageLayer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ImageLayer {
    BelowBackground,
    BelowText,
    AboveText,
}

impl ImageLayer {
    pub(crate) fn from_raw(raw: sys::GhosttyImageLayer) -> Option<Self> {
        match raw {
            sys::GHOSTTY_IMAGE_LAYER_BELOW_BACKGROUND => Some(Self::BelowBackground),
            sys::GHOSTTY_IMAGE_LAYER_BELOW_TEXT => Some(Self::BelowText),
            sys::GHOSTTY_IMAGE_LAYER_ABOVE_TEXT => Some(Self::AboveText),
            _ => None,
        }
    }
}

/// Kind of Kitty graphics placement in a [`crate::GhosttyRenderState`] image list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KittyPlacementKind {
    Virtual,
    Relative,
    Fixed,
}

impl KittyPlacementKind {
    pub(crate) fn from_raw(raw: sys::GhosttyRenderStateKittyPlacementKind) -> Option<Self> {
        match raw {
            sys::GHOSTTY_RENDER_STATE_KITTY_PLACEMENT_KIND_VIRTUAL => Some(Self::Virtual),
            sys::GHOSTTY_RENDER_STATE_KITTY_PLACEMENT_KIND_RELATIVE => Some(Self::Relative),
            sys::GHOSTTY_RENDER_STATE_KITTY_PLACEMENT_KIND_FIXED => Some(Self::Fixed),
            _ => None,
        }
    }
}

/// Sandbox posture snapshot for Kitty graphics host-file/shm mediums (must all be `false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittySandboxStatus {
    pub file_medium_enabled: bool,
    pub temp_file_medium_enabled: bool,
    pub shared_mem_medium_enabled: bool,
}

impl KittySandboxStatus {
    #[must_use]
    pub const fn is_sandboxed(self) -> bool {
        !self.file_medium_enabled
            && !self.temp_file_medium_enabled
            && !self.shared_mem_medium_enabled
    }
}

/// Owned snapshot of one Kitty graphics storage placement and its resolved render geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyStoragePlacement {
    pub image_id: u32,
    pub placement_id: u32,
    pub is_virtual: bool,
    pub x_offset: u32,
    pub y_offset: u32,
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub columns: u32,
    pub rows: u32,
    pub z_index: i32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub viewport_col: i32,
    pub viewport_row: i32,
    pub viewport_visible: bool,
}

/// Lifetime-checked borrowed handle to a terminal screen's Kitty graphics image storage.
///
/// Cannot outlive the `&'a GhosttyTerminal` borrow, preventing any use after a mutating VT write,
/// reset, or animation tick.
pub struct KittyGraphics<'a> {
    terminal: &'a GhosttyTerminal,
    raw: sys::GhosttyKittyGraphics,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> KittyGraphics<'a> {
    pub(crate) fn new(terminal: &'a GhosttyTerminal, raw: sys::GhosttyKittyGraphics) -> Self {
        Self {
            terminal,
            raw,
            _not_send_sync: PhantomData,
        }
    }

    /// Storage generation counter (`0` when empty; never reused across mutations).
    #[must_use]
    pub fn generation(&self) -> u64 {
        let mut generation = 0u64;
        // SAFETY: `self.raw` is borrowed from `&'a GhosttyTerminal`; out-pointer matches `uint64_t*`.
        let rc = unsafe {
            sys::ghostty_kitty_graphics_get(
                self.raw,
                sys::GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION,
                (&raw mut generation).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            generation
        } else {
            0
        }
    }

    /// Looks up a stored image by ID, binding its borrowed pixel lifetime to `&'a GhosttyTerminal`.
    #[must_use]
    pub fn image(&self, image_id: u32) -> Option<KittyGraphicsImage<'a>> {
        // SAFETY: `self.raw` is live for `'a`; returned pointer is valid for `'a` or NULL.
        let img = unsafe { sys::ghostty_kitty_graphics_image(self.raw, image_id) };
        if img.is_null() {
            None
        } else {
            Some(KittyGraphicsImage {
                raw: img,
                _lifetime: PhantomData,
                _not_send_sync: PhantomData,
            })
        }
    }

    /// Collects all current storage placements along with their resolved source crop and viewport geometry.
    pub fn placements(&self) -> Result<Vec<KittyStoragePlacement>, VtError> {
        let mut iter: sys::GhosttyKittyGraphicsPlacementIterator = ptr::null_mut();
        // SAFETY: Default allocator; out-pointer is valid.
        check_result(unsafe {
            sys::ghostty_kitty_graphics_placement_iterator_new(ptr::null(), &mut iter)
        })?;

        struct IterGuard(sys::GhosttyKittyGraphicsPlacementIterator);
        impl Drop for IterGuard {
            fn drop(&mut self) {
                // SAFETY: `self.0` was allocated by `ghostty_kitty_graphics_placement_iterator_new`.
                unsafe { sys::ghostty_kitty_graphics_placement_iterator_free(self.0) };
            }
        }
        let mut guard = IterGuard(iter);

        // SAFETY: Populates `guard.0` with borrowed placement iteration state valid for `'a`.
        check_result(unsafe {
            sys::ghostty_kitty_graphics_get(
                self.raw,
                sys::GHOSTTY_KITTY_GRAPHICS_DATA_PLACEMENT_ITERATOR,
                (&raw mut guard.0).cast::<c_void>(),
            )
        })?;

        fn get<T: Default>(
            iter: sys::GhosttyKittyGraphicsPlacementIterator,
            key: sys::GhosttyKittyGraphicsPlacementData,
        ) -> T {
            let mut val = T::default();
            // SAFETY: Caller passes the exact Rust type matching `key` in `<ghostty/vt/kitty_graphics.h>`.
            let _ = unsafe {
                sys::ghostty_kitty_graphics_placement_get(
                    iter,
                    key,
                    (&raw mut val).cast::<c_void>(),
                )
            };
            val
        }

        let mut out = Vec::new();
        // SAFETY: `guard.0` is initialized and `self.raw` is immutable for `'a`.
        while unsafe { sys::ghostty_kitty_graphics_placement_next(guard.0) } {
            let image_id: u32 = get(guard.0, sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_IMAGE_ID);
            let placement_id: u32 = get(
                guard.0,
                sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_PLACEMENT_ID,
            );
            let is_virtual: bool = get(
                guard.0,
                sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_IS_VIRTUAL,
            );
            let x_offset: u32 = get(guard.0, sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_X_OFFSET);
            let y_offset: u32 = get(guard.0, sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_Y_OFFSET);
            let mut source_x: u32 =
                get(guard.0, sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_SOURCE_X);
            let mut source_y: u32 =
                get(guard.0, sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_SOURCE_Y);
            let mut source_width: u32 = get(
                guard.0,
                sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_SOURCE_WIDTH,
            );
            let mut source_height: u32 = get(
                guard.0,
                sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_SOURCE_HEIGHT,
            );
            let columns: u32 = get(guard.0, sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_COLUMNS);
            let rows: u32 = get(guard.0, sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_ROWS);
            let z_index: i32 = get(guard.0, sys::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_Z);

            let mut info = sys::GhosttyKittyGraphicsPlacementRenderInfo::default();
            if let Some(img) = self.image(image_id) {
                // SAFETY: `guard.0`, `img.raw`, and `self.terminal.raw()` are all live and aligned.
                let rc = unsafe {
                    sys::ghostty_kitty_graphics_placement_render_info(
                        guard.0,
                        img.raw,
                        self.terminal.raw(),
                        &mut info,
                    )
                };
                if rc == sys::GHOSTTY_SUCCESS {
                    source_x = info.source_x;
                    source_y = info.source_y;
                    source_width = info.source_width;
                    source_height = info.source_height;
                }
            }

            out.push(KittyStoragePlacement {
                image_id,
                placement_id,
                is_virtual,
                x_offset,
                y_offset,
                source_x,
                source_y,
                source_width,
                source_height,
                columns,
                rows,
                z_index,
                pixel_width: info.pixel_width,
                pixel_height: info.pixel_height,
                grid_cols: info.grid_cols,
                grid_rows: info.grid_rows,
                viewport_col: info.viewport_col,
                viewport_row: info.viewport_row,
                viewport_visible: info.viewport_visible,
            });
        }

        Ok(out)
    }
}

/// Lifetime-checked borrowed handle to a decoded Kitty graphics image.
pub struct KittyGraphicsImage<'a> {
    raw: sys::GhosttyKittyGraphicsImage,
    _lifetime: PhantomData<&'a GhosttyTerminal>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> KittyGraphicsImage<'a> {
    #[must_use]
    pub fn id(&self) -> u32 {
        self.get_val(sys::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_ID)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.get_val(sys::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_WIDTH)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.get_val(sys::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_HEIGHT)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn format(&self) -> Option<KittyImageFormat> {
        let raw_fmt: sys::GhosttyKittyImageFormat =
            self.get_val(sys::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_FORMAT)?;
        KittyImageFormat::from_raw(raw_fmt)
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.get_val(sys::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_GENERATION)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn expected_len(&self) -> usize {
        self.get_val(sys::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_EXPECTED_LEN)
            .unwrap_or(0)
    }

    /// Zero-copy borrowed decoded pixel buffer valid for `'a` (`None` if transmission is still in progress).
    #[must_use]
    pub fn pixels(&self) -> Option<&'a [u8]> {
        let s: sys::GhosttyString = self.get_val(sys::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_PIXELS)?;
        if s.ptr.is_null() && s.len > 0 {
            return None;
        }
        if s.len == 0 {
            return Some(&[]);
        }
        // SAFETY: Non-null `s.ptr` is owned by the terminal for at least `'a`.
        Some(unsafe { std::slice::from_raw_parts(s.ptr, s.len) })
    }

    /// Returns a tightly packed RGBA8 copy of the image pixels (expanding RGB/Gray/GrayAlpha if needed).
    #[must_use]
    pub fn to_rgba8(&self) -> Option<Vec<u8>> {
        let fmt = self.format()?;
        let src = self.pixels()?;
        match fmt {
            KittyImageFormat::Rgba => Some(src.to_vec()),
            KittyImageFormat::Rgb => {
                let (chunks, _) = src.as_chunks::<3>();
                let mut out = Vec::with_capacity(chunks.len().saturating_mul(4));
                for &[r, g, b] in chunks {
                    out.extend_from_slice(&[r, g, b, 255]);
                }
                Some(out)
            }
            KittyImageFormat::GrayAlpha => {
                let (chunks, _) = src.as_chunks::<2>();
                let mut out = Vec::with_capacity(chunks.len().saturating_mul(4));
                for &[g, a] in chunks {
                    out.extend_from_slice(&[g, g, g, a]);
                }
                Some(out)
            }
            KittyImageFormat::Gray => {
                let mut out = Vec::with_capacity(src.len().saturating_mul(4));
                for &g in src {
                    out.extend_from_slice(&[g, g, g, 255]);
                }
                Some(out)
            }
        }
    }

    fn get_val<T: Default>(&self, data: sys::GhosttyKittyGraphicsImageData) -> Option<T> {
        let mut val = T::default();
        // SAFETY: `self.raw` is valid for `'a`; caller matches `T` to `data` per `kitty_graphics.h`.
        let rc = unsafe {
            sys::ghostty_kitty_graphics_image_get(self.raw, data, (&raw mut val).cast::<c_void>())
        };
        (rc == sys::GHOSTTY_SUCCESS).then_some(val)
    }
}
