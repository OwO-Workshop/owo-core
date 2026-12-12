//! Offscreen Metal render target and slot-bridge seams for `owo-mux` (`CHARTER.md` §9).
//!
//! Provides:
//! - [`MuxRenderTarget`]: interchangeable render target seam (Adapter B offscreen
//!   `MTLTexture` here; Adapter A live `NSWindow`/`CAMetalLayer` GPUI surface in Wave 5).
//! - [`MuxSlotBridge`] & [`BoringSlotBridge`]: pure display-only bridge seam for Wave 5/6
//!   `SlotCanvas` integration without embedding Fun domain logic in base `owo-mux`.
//! - [`MetalOffscreenTarget`]: real Apple Silicon offscreen `MTLTexture` GPU renderer
//!   running under `NSApplicationActivationPolicyProhibited` with zero dock icon, zero
//!   window, zero focus steal, and CPU pixel readback via `MTLTexture::getBytes`.

use std::error::Error;
use std::fmt;
use std::io;

use owo_ctl::{CtlError, LayoutRect};

use crate::DisplayMode;

/// Canonical Variant `#16` logical viewport width in points.
pub const DEFAULT_CAPTURE_WIDTH: u32 = 1_440;

/// Canonical Variant `#16` logical viewport height in points.
pub const DEFAULT_CAPTURE_HEIGHT: u32 = 900;

/// Canonical Retina display scale (`2x`).
pub const DEFAULT_CAPTURE_SCALE: f64 = 2.0;

/// Hard upper bound on physical texture width/height (matches `owo_ctl::CaptureResult`).
pub const MAX_TEXTURE_DIM: u32 = 16_384;

/// Hard upper bound on a single readback framebuffer (`256 MiB`) to prevent OOM.
pub const MAX_FRAMEBUFFER_BYTES: usize = 256 * 1024 * 1024;

/// 8-bit sRGB/RGBA color value used by scene quads and clear colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorRgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl ColorRgba {
    /// Constructs an opaque RGB color (`a = 255`).
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Constructs an RGBA color with explicit alpha.
    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Converts to normalized `[f32; 4]` in `0.0..=1.0` for Metal shaders.
    #[must_use]
    pub fn to_f32_array(self) -> [f32; 4] {
        [
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            f32::from(self.a) / 255.0,
        ]
    }
}

/// Named colored rectangle rendered into a [`RenderScene`] and exported as a [`LayoutRect`].
#[derive(Debug, Clone, PartialEq)]
pub struct SceneQuad {
    pub id: String,
    pub kind: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub color: ColorRgba,
}

impl SceneQuad {
    /// Constructs a new [`SceneQuad`].
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        kind: impl Into<String>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        color: ColorRgba,
    ) -> Self {
        Self {
            id: id.into(),
            kind: kind.into(),
            x,
            y,
            width,
            height,
            color,
        }
    }

    /// Projects this quad into a protocol [`LayoutRect`] for mechanical invariant checks.
    #[must_use]
    pub fn to_layout_rect(&self) -> LayoutRect {
        LayoutRect {
            id: self.id.clone(),
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
            kind: Some(self.kind.clone()),
            extra: serde_json::Map::new(),
        }
    }
}

/// Pure, device-independent scene description fed to any [`MuxRenderTarget`].
#[derive(Debug, Clone, PartialEq)]
pub struct RenderScene {
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale: f64,
    pub clear_color: ColorRgba,
    pub skin: String,
    pub display_mode: DisplayMode,
    pub frame_time_ms: u64,
    pub quads: Vec<SceneQuad>,
}

impl RenderScene {
    /// Computes validated physical pixel dimensions `(phys_width, phys_height)` for this scene.
    pub fn physical_dimensions(&self) -> Result<(u32, u32), RenderError> {
        validate_dimensions(self.logical_width, self.logical_height, self.scale)
    }

    /// Returns the semantic [`LayoutRect`] projection of every quad in draw order.
    #[must_use]
    pub fn layout_rects(&self) -> Vec<LayoutRect> {
        self.quads.iter().map(SceneQuad::to_layout_rect).collect()
    }
}

/// Verified macOS AppKit activation policy active during offscreen rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationPolicy {
    /// `NSApplicationActivationPolicyProhibited` (zero dock icon, zero window, zero focus steal).
    Prohibited,
}

/// Metadata identifying the render backend that produced a [`RenderedFrame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderBackendInfo {
    pub device_name: String,
    pub activation_policy: ActivationPolicy,
}

/// CPU-readable RGBA8 framebuffer read back from a [`MuxRenderTarget`].
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedFrame {
    pub width: u32,
    pub height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale: f64,
    pub rgba_pixels: Vec<u8>,
    pub render_ms: u64,
    pub backend: RenderBackendInfo,
}

impl RenderedFrame {
    /// Returns `true` when the framebuffer matches `width * height * 4` and contains
    /// at least one non-zero pixel byte (and non-zero alpha).
    #[must_use]
    pub fn has_non_empty_pixels(&self) -> bool {
        let Some(expected) = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|n| n.checked_mul(4))
        else {
            return false;
        };
        if expected == 0 || self.rgba_pixels.len() != expected {
            return false;
        }
        self.rgba_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[3] > 0 && (px[0] > 0 || px[1] > 0 || px[2] > 0))
    }

    /// Samples a single RGBA pixel at physical coordinates `(x, y)`.
    #[must_use]
    pub fn pixel_at(&self, x: u32, y: u32) -> Option<ColorRgba> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = (y as usize)
            .checked_mul(self.width as usize)?
            .checked_add(x as usize)?
            .checked_mul(4)?;
        let slice = self.rgba_pixels.get(idx..idx + 4)?;
        Some(ColorRgba::rgba(slice[0], slice[1], slice[2], slice[3]))
    }
}

/// Typed error returned by [`MuxRenderTarget`], [`MuxSlotBridge`], and capture operations.
#[derive(Debug)]
pub enum RenderError {
    MetalUnavailable(String),
    ActivationPolicyFailed(String),
    InvalidDimensions {
        width: u32,
        height: u32,
        scale: f64,
    },
    ShaderCompilation(String),
    CommandExecution(String),
    PngEncoding(String),
    PathRejected(String),
    Io(io::Error),
    Ctl(CtlError),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MetalUnavailable(msg) => write!(f, "metal unavailable: {msg}"),
            Self::ActivationPolicyFailed(msg) => {
                write!(f, "prohibited activation policy failed: {msg}")
            }
            Self::InvalidDimensions {
                width,
                height,
                scale,
            } => write!(
                f,
                "invalid render dimensions: {width}x{height} @ {scale}x"
            ),
            Self::ShaderCompilation(msg) => write!(f, "metal shader compilation failed: {msg}"),
            Self::CommandExecution(msg) => write!(f, "metal command buffer failed: {msg}"),
            Self::PngEncoding(msg) => write!(f, "png encoding failed: {msg}"),
            Self::PathRejected(msg) => write!(f, "capture path rejected: {msg}"),
            Self::Io(err) => write!(f, "i/o error: {err}"),
            Self::Ctl(err) => write!(f, "protocol validation error: {err}"),
        }
    }
}

impl Error for RenderError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Ctl(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for RenderError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<CtlError> for RenderError {
    fn from(value: CtlError) -> Self {
        Self::Ctl(value)
    }
}

/// Validates logical dimensions and scale, returning checked physical `(width, height)`.
pub fn validate_dimensions(
    logical_width: u32,
    logical_height: u32,
    scale: f64,
) -> Result<(u32, u32), RenderError> {
    if !(1..=MAX_TEXTURE_DIM).contains(&logical_width)
        || !(1..=MAX_TEXTURE_DIM).contains(&logical_height)
        || !scale.is_finite()
        || scale <= 0.0
        || scale > 8.0
    {
        return Err(RenderError::InvalidDimensions {
            width: logical_width,
            height: logical_height,
            scale,
        });
    }
    let phys_w_f = (f64::from(logical_width) * scale).round();
    let phys_h_f = (f64::from(logical_height) * scale).round();
    if !phys_w_f.is_finite()
        || !phys_h_f.is_finite()
        || phys_w_f < 1.0
        || phys_h_f < 1.0
        || phys_w_f > f64::from(MAX_TEXTURE_DIM)
        || phys_h_f > f64::from(MAX_TEXTURE_DIM)
    {
        return Err(RenderError::InvalidDimensions {
            width: logical_width,
            height: logical_height,
            scale,
        });
    }
    let phys_w = phys_w_f as u32;
    let phys_h = phys_h_f as u32;
    let bytes = (phys_w as usize)
        .checked_mul(phys_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(RenderError::InvalidDimensions {
            width: logical_width,
            height: logical_height,
            scale,
        })?;
    if bytes > MAX_FRAMEBUFFER_BYTES {
        return Err(RenderError::InvalidDimensions {
            width: logical_width,
            height: logical_height,
            scale,
        });
    }
    Ok((phys_w, phys_h))
}

/// Core render-target seam between pure `owo-mux` scene state and output devices.
pub trait MuxRenderTarget {
    /// Renders `scene` into an RGBA8 framebuffer and returns the readback result.
    fn render_frame(&mut self, scene: &RenderScene) -> Result<RenderedFrame, RenderError>;

    /// Human-readable backend/device identifier (e.g., Apple Silicon GPU name).
    fn backend_name(&self) -> &str;
}

/// Data-only render output produced by a [`MuxSlotBridge`] for one UI slot.
#[derive(Debug, Clone, PartialEq)]
pub struct SlotDescriptor {
    pub slot_id: String,
    pub bounds: LayoutRect,
    pub pack_rev: u64,
    pub display_mode: DisplayMode,
    pub frame_seq: u64,
    pub quads: Vec<SceneQuad>,
}

/// Display-only bridge seam connecting `owo-mux` slots to Wave 5/6 `SlotCanvas` / `AtlasCache`.
///
/// Base `OwO Mux` ships strictly Boring (`0` Fun assets on disk) using [`BoringSlotBridge`];
/// optional Fun plugins or `SlotCanvas` adapters plug in here without embedding buddy domain
/// logic inside core `owo-mux`.
pub trait MuxSlotBridge: Send {
    /// Stable slot identifier (e.g., `"habitat"`, `"minigame"`).
    fn slot_id(&self) -> &str;

    /// Synchronizes the current slot draw primitives for `(now_ms, display_mode)`.
    ///
    /// Returning `Ok(None)` indicates no extra slot layer is active (e.g. Boring mode).
    fn sync_frame(
        &mut self,
        now_ms: u64,
        display_mode: DisplayMode,
    ) -> Result<Option<SlotDescriptor>, RenderError>;

    /// Notifies the bridge of an atomic `pack_rev` change for `AtlasCache` invalidation.
    fn on_pack_rev(&mut self, _pack_rev: u64) {}
}

/// Default 100% Boring no-op [`MuxSlotBridge`] shipping zero Fun assets.
#[derive(Debug, Default, Clone, Copy)]
pub struct BoringSlotBridge;

impl MuxSlotBridge for BoringSlotBridge {
    fn slot_id(&self) -> &str {
        "status_strip"
    }

    fn sync_frame(
        &mut self,
        _now_ms: u64,
        _display_mode: DisplayMode,
    ) -> Result<Option<SlotDescriptor>, RenderError> {
        Ok(None)
    }
}

/// Metal vertex layout matching `struct VertexIn` in the embedded MSL shader (`32` bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct MetalVertex {
    pos: [f32; 2],
    _pad: [f32; 2],
    color: [f32; 4],
}

/// Converts logical-space [`SceneQuad`]s into two-triangle Metal NDC vertex lists.
fn build_ndc_vertices(scene: &RenderScene) -> Vec<MetalVertex> {
    let w = f64::from(scene.logical_width);
    let h = f64::from(scene.logical_height);
    if w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }

    let mut verts = Vec::with_capacity(scene.quads.len().saturating_mul(6));
    for quad in &scene.quads {
        if !quad.x.is_finite()
            || !quad.y.is_finite()
            || !quad.width.is_finite()
            || !quad.height.is_finite()
            || quad.width <= 0.0
            || quad.height <= 0.0
        {
            continue;
        }
        // Logical origin is top-left `(0, 0)`; Metal NDC is `[-1, 1]` X and `[1, -1]` Y.
        let x0 = ((quad.x / w) * 2.0 - 1.0) as f32;
        let x1 = (((quad.x + quad.width) / w) * 2.0 - 1.0) as f32;
        let y0 = (1.0 - (quad.y / h) * 2.0) as f32;
        let y1 = (1.0 - ((quad.y + quad.height) / h) * 2.0) as f32;
        let color = quad.color.to_f32_array();
        let v = |px: f32, py: f32| MetalVertex {
            pos: [px, py],
            _pad: [0.0, 0.0],
            color,
        };
        verts.push(v(x0, y0));
        verts.push(v(x1, y0));
        verts.push(v(x0, y1));
        verts.push(v(x1, y0));
        verts.push(v(x1, y1));
        verts.push(v(x0, y1));
    }
    verts
}

#[cfg(target_os = "macos")]
mod macos_metal {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::ptr::NonNull;
    use std::sync::OnceLock;
    use std::time::Instant;

    use super::{
        ActivationPolicy, MetalVertex, MuxRenderTarget, RenderBackendInfo, RenderError,
        RenderScene, RenderedFrame, build_ndc_vertices,
    };

    const NS_APPLICATION_ACTIVATION_POLICY_PROHIBITED: isize = 2;
    const MTL_PIXEL_FORMAT_RGBA8_UNORM: usize = 70;
    const MTL_TEXTURE_USAGE_SHADER_READ: usize = 0x0001;
    const MTL_TEXTURE_USAGE_RENDER_TARGET: usize = 0x0004;
    const MTL_STORAGE_MODE_SHARED: usize = 0;
    const MTL_RESOURCE_STORAGE_MODE_SHARED: usize = 0;
    const MTL_LOAD_ACTION_CLEAR: usize = 2;
    const MTL_STORE_ACTION_STORE: usize = 1;
    const MTL_PRIMITIVE_TYPE_TRIANGLE: usize = 3;
    const MTL_COMMAND_BUFFER_STATUS_COMPLETED: usize = 4;
    const MTL_BLEND_OPERATION_ADD: usize = 0;
    const MTL_BLEND_FACTOR_ONE: usize = 1;
    const MTL_BLEND_FACTOR_SOURCE_ALPHA: usize = 4;
    const MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA: usize = 5;

    const QUAD_MSL_SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VertexIn {
    float2 position;
    float2 _pad;
    float4 color;
};

struct VertexOut {
    float4 position [[position]];
    float4 color;
};

vertex VertexOut vertex_main(const device VertexIn* vertices [[buffer(0)]],
                             uint vid [[vertex_id]]) {
    VertexOut out;
    out.position = float4(vertices[vid].position, 0.0, 1.0);
    out.color = vertices[vid].color;
    return out;
}

fragment float4 fragment_main(VertexOut in [[stage_in]]) {
    return in.color;
}
"#;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlClearColor {
        red: f64,
        green: f64,
        blue: f64,
        alpha: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlViewport {
        origin_x: f64,
        origin_y: f64,
        width: f64,
        height: f64,
        znear: f64,
        zfar: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlOrigin {
        x: usize,
        y: usize,
        z: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlSize {
        width: usize,
        height: usize,
        depth: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlRegion {
        origin: MtlOrigin,
        size: MtlSize,
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_autoreleasePoolPush() -> Option<NonNull<c_void>>;
        fn objc_autoreleasePoolPop(pool: NonNull<c_void>);
        fn objc_release(obj: NonNull<c_void>);
        fn objc_getClass(name: *const c_char) -> Option<NonNull<c_void>>;
        fn sel_registerName(name: *const c_char) -> Option<NonNull<c_void>>;
        fn objc_msgSend();
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "Metal", kind = "framework")]
    unsafe extern "C" {
        fn MTLCreateSystemDefaultDevice() -> Option<NonNull<c_void>>;
    }

    type NewLibraryWithSourceFn = unsafe extern "C" fn(
        NonNull<c_void>,
        NonNull<c_void>,
        NonNull<c_void>,
        Option<NonNull<c_void>>,
        *mut Option<NonNull<c_void>>,
    ) -> Option<NonNull<c_void>>;

    /// RAII guard for an Objective-C autorelease pool.
    struct AutoreleasePool {
        token: Option<NonNull<c_void>>,
    }

    impl AutoreleasePool {
        fn push() -> Self {
            // SAFETY: Paired with `objc_autoreleasePoolPop` on drop in LIFO stack order.
            let token = unsafe { objc_autoreleasePoolPush() };
            Self { token }
        }
    }

    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            if let Some(token) = self.token.take() {
                // SAFETY: `token` came directly from `objc_autoreleasePoolPush` on this thread.
                unsafe { objc_autoreleasePoolPop(token) };
            }
        }
    }

    /// RAII owner of a +1 retained Objective-C object (`NonNull`, never raw null).
    struct OwnedObjc {
        ptr: NonNull<c_void>,
    }

    impl OwnedObjc {
        const fn from_owned(ptr: NonNull<c_void>) -> Self {
            Self { ptr }
        }

        const fn as_non_null(&self) -> NonNull<c_void> {
            self.ptr
        }
    }

    impl Drop for OwnedObjc {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` holds an owned +1 retain count from an ObjC `new`/`MTLCreate*` call.
            unsafe { objc_release(self.ptr) };
        }
    }

    // SAFETY: Apple documents `MTLDevice`, `MTLCommandQueue`, and `MTLRenderPipelineState`
    // as thread-safe and safe to send across threads.
    unsafe impl Send for OwnedObjc {}

    fn get_class(name: &CStr) -> Result<NonNull<c_void>, RenderError> {
        // SAFETY: `name` is a valid NUL-terminated C string.
        unsafe { objc_getClass(name.as_ptr()) }.ok_or_else(|| {
            RenderError::MetalUnavailable(format!(
                "Objective-C class '{}' not found",
                name.to_string_lossy()
            ))
        })
    }

    fn get_sel(name: &CStr) -> Result<NonNull<c_void>, RenderError> {
        // SAFETY: `name` is a valid NUL-terminated C string.
        unsafe { sel_registerName(name.as_ptr()) }.ok_or_else(|| {
            RenderError::MetalUnavailable(format!(
                "Objective-C selector '{}' registration failed",
                name.to_string_lossy()
            ))
        })
    }

    /// Invokes a zero-arg Objective-C method returning an optional object pointer.
    unsafe fn msg_obj_0(
        target: NonNull<c_void>,
        sel: NonNull<c_void>,
    ) -> Option<NonNull<c_void>> {
        let f: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>) -> Option<NonNull<c_void>> =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(target, sel) }
    }

    /// Invokes a zero-arg Objective-C method returning `void`.
    unsafe fn msg_void_0(target: NonNull<c_void>, sel: NonNull<c_void>) {
        let f: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>) =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(target, sel) };
    }

    /// Invokes a one-`usize`-arg Objective-C method returning `void`.
    unsafe fn msg_void_usize(target: NonNull<c_void>, sel: NonNull<c_void>, arg: usize) {
        let f: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>, usize) =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(target, sel, arg) };
    }

    /// Invokes a one-object-arg Objective-C method returning `void`.
    unsafe fn msg_void_obj(
        target: NonNull<c_void>,
        sel: NonNull<c_void>,
        arg: NonNull<c_void>,
    ) {
        let f: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>, NonNull<c_void>) =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(target, sel, arg) };
    }

    /// Invokes a one-`bool`-arg Objective-C method returning `void`.
    unsafe fn msg_void_bool(target: NonNull<c_void>, sel: NonNull<c_void>, arg: bool) {
        let f: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>, bool) =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(target, sel, arg) };
    }

    /// Invokes a one-`usize`-arg Objective-C method returning an optional object pointer.
    unsafe fn msg_obj_usize(
        target: NonNull<c_void>,
        sel: NonNull<c_void>,
        arg: usize,
    ) -> Option<NonNull<c_void>> {
        let f: unsafe extern "C" fn(
            NonNull<c_void>,
            NonNull<c_void>,
            usize,
        ) -> Option<NonNull<c_void>> =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(target, sel, arg) }
    }

    /// Invokes a one-object-arg Objective-C method returning an optional object pointer.
    unsafe fn msg_obj_obj(
        target: NonNull<c_void>,
        sel: NonNull<c_void>,
        arg: NonNull<c_void>,
    ) -> Option<NonNull<c_void>> {
        let f: unsafe extern "C" fn(
            NonNull<c_void>,
            NonNull<c_void>,
            NonNull<c_void>,
        ) -> Option<NonNull<c_void>> =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(target, sel, arg) }
    }

    /// Converts an Objective-C `NSString*` into a Rust `String` inside an active autorelease pool.
    fn nsstring_to_rust(ns_str: NonNull<c_void>) -> Result<String, RenderError> {
        let sel_utf8 = get_sel(c"UTF8String")?;
        let f: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>) -> *const c_char =
            // SAFETY: Exact signature for `-[NSString UTF8String]`.
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        // SAFETY: `ns_str` is a valid `NSString*`.
        let c_ptr = unsafe { f(ns_str, sel_utf8) };
        if c_ptr.is_null() {
            return Ok(String::new());
        }
        // SAFETY: `UTF8String` returns a NUL-terminated UTF-8 string valid for the pool lifetime.
        let text = unsafe { CStr::from_ptr(c_ptr) };
        Ok(text.to_string_lossy().into_owned())
    }

    /// Creates an autoreleased `NSString*` from a Rust `&str`.
    fn rust_to_nsstring(text: &str) -> Result<NonNull<c_void>, RenderError> {
        let c_text = CString::new(text).map_err(|_| {
            RenderError::ShaderCompilation("string contains interior NUL byte".into())
        })?;
        let cls = get_class(c"NSString")?;
        let sel = get_sel(c"stringWithUTF8String:")?;
        let f: unsafe extern "C" fn(
            NonNull<c_void>,
            NonNull<c_void>,
            *const c_char,
        ) -> Option<NonNull<c_void>> =
            // SAFETY: Exact signature for `+[NSString stringWithUTF8String:]`.
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        // SAFETY: `cls` is `NSString`, `c_text` is valid NUL-terminated UTF-8.
        unsafe { f(cls, sel, c_text.as_ptr()) }.ok_or_else(|| {
            RenderError::MetalUnavailable("NSString stringWithUTF8String: returned nil".into())
        })
    }

    /// Extracts human-readable `localizedDescription` from an optional `NSError*`.
    fn describe_nserror(err: Option<NonNull<c_void>>) -> String {
        let Some(err_ptr) = err else {
            return "unknown Metal error".to_owned();
        };
        let Ok(sel_desc) = get_sel(c"localizedDescription") else {
            return "unknown Metal error".to_owned();
        };
        // SAFETY: `err_ptr` is an `NSError*` returned by Metal.
        let desc = unsafe { msg_obj_0(err_ptr, sel_desc) };
        desc.and_then(|ns| nsstring_to_rust(ns).ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown Metal error".to_owned())
    }

    /// Enforces `NSApplicationActivationPolicyProhibited` once per process (zero dock icon,
    /// zero window, zero focus steal) and verifies the active policy equals `Prohibited`.
    pub fn ensure_prohibited_activation_policy() -> Result<ActivationPolicy, RenderError> {
        static POLICY: OnceLock<Result<ActivationPolicy, String>> = OnceLock::new();
        let cached = POLICY.get_or_init(|| {
            let _pool = AutoreleasePool::push();
            let cls = get_class(c"NSApplication").map_err(|e| e.to_string())?;
            let sel_shared = get_sel(c"sharedApplication").map_err(|e| e.to_string())?;
            let sel_set = get_sel(c"setActivationPolicy:").map_err(|e| e.to_string())?;
            let sel_get = get_sel(c"activationPolicy").map_err(|e| e.to_string())?;

            // SAFETY: `+[NSApplication sharedApplication]` returns the singleton `NSApplication*`.
            let app = unsafe { msg_obj_0(cls, sel_shared) }
                .ok_or_else(|| "NSApplication.sharedApplication returned nil".to_owned())?;

            let set_fn: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>, isize) -> bool =
                // SAFETY: Exact signature for `-[NSApplication setActivationPolicy:]`.
                unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
            // SAFETY: `app` is the valid `NSApplication` singleton.
            let _ = unsafe { set_fn(app, sel_set, NS_APPLICATION_ACTIVATION_POLICY_PROHIBITED) };

            let get_fn: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>) -> isize =
                // SAFETY: Exact signature for `-[NSApplication activationPolicy]`.
                unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
            // SAFETY: `app` is the valid `NSApplication` singleton.
            let active = unsafe { get_fn(app, sel_get) };
            if active != NS_APPLICATION_ACTIVATION_POLICY_PROHIBITED {
                return Err(format!(
                    "expected NSApplicationActivationPolicyProhibited (2), observed {active}"
                ));
            }
            Ok(ActivationPolicy::Prohibited)
        });

        match cached {
            Ok(policy) => Ok(*policy),
            Err(msg) => Err(RenderError::ActivationPolicyFailed(msg.clone())),
        }
    }

    /// Real Apple Silicon Metal offscreen `MTLTexture` renderer running under
    /// `NSApplicationActivationPolicyProhibited`.
    pub struct MetalOffscreenTarget {
        device: OwnedObjc,
        command_queue: OwnedObjc,
        pipeline_state: OwnedObjc,
        device_name: String,
        activation_policy: ActivationPolicy,
    }

    impl std::fmt::Debug for MetalOffscreenTarget {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MetalOffscreenTarget")
                .field("device_name", &self.device_name)
                .field("activation_policy", &self.activation_policy)
                .finish()
        }
    }

    impl MetalOffscreenTarget {
        /// Initializes the prohibited activation policy, default Metal GPU device,
        /// command queue, and compiled MSL quad render pipeline.
        pub fn new() -> Result<Self, RenderError> {
            let activation_policy = ensure_prohibited_activation_policy()?;
            let _pool = AutoreleasePool::push();

            // SAFETY: Returns an owned (+1) `id<MTLDevice>` or `None` if no Metal GPU exists.
            let device_ptr = unsafe { MTLCreateSystemDefaultDevice() }.ok_or_else(|| {
                RenderError::MetalUnavailable("MTLCreateSystemDefaultDevice returned nil".into())
            })?;
            let device = OwnedObjc::from_owned(device_ptr);

            let sel_name = get_sel(c"name")?;
            // SAFETY: `-[id<MTLDevice> name]` returns an autoreleased `NSString*`.
            let device_name = unsafe { msg_obj_0(device.as_non_null(), sel_name) }
                .map(nsstring_to_rust)
                .transpose()?
                .unwrap_or_else(|| "Apple Metal Device".to_owned());

            let sel_queue = get_sel(c"newCommandQueue")?;
            // SAFETY: `newCommandQueue` returns an owned (+1) `id<MTLCommandQueue>`.
            let queue_ptr =
                unsafe { msg_obj_0(device.as_non_null(), sel_queue) }.ok_or_else(|| {
                    RenderError::MetalUnavailable("MTLDevice newCommandQueue returned nil".into())
                })?;
            let command_queue = OwnedObjc::from_owned(queue_ptr);

            let pipeline_state = compile_quad_pipeline(device.as_non_null())?;

            Ok(Self {
                device,
                command_queue,
                pipeline_state,
                device_name,
                activation_policy,
            })
        }

        /// Returns the verified activation policy (`NSApplicationActivationPolicyProhibited`).
        #[must_use]
        pub const fn activation_policy(&self) -> ActivationPolicy {
            self.activation_policy
        }
    }

    fn compile_quad_pipeline(device: NonNull<c_void>) -> Result<OwnedObjc, RenderError> {
        let source_ns = rust_to_nsstring(QUAD_MSL_SOURCE)?;
        let sel_new_lib = get_sel(c"newLibraryWithSource:options:error:")?;
        let new_lib_fn: NewLibraryWithSourceFn =
            // SAFETY: Exact signature for `-[id<MTLDevice> newLibraryWithSource:options:error:]`.
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };

        let mut lib_err: Option<NonNull<c_void>> = None;
        // SAFETY: `device` is a valid `MTLDevice`, `source_ns` is an `NSString*`.
        let lib_ptr = unsafe { new_lib_fn(device, sel_new_lib, source_ns, None, &raw mut lib_err) }
            .ok_or_else(|| RenderError::ShaderCompilation(describe_nserror(lib_err)))?;
        let library = OwnedObjc::from_owned(lib_ptr);

        let sel_new_fn = get_sel(c"newFunctionWithName:")?;
        let vert_name = rust_to_nsstring("vertex_main")?;
        let frag_name = rust_to_nsstring("fragment_main")?;

        // SAFETY: `newFunctionWithName:` returns owned (+1) `id<MTLFunction>`.
        let vert_ptr = unsafe { msg_obj_obj(library.as_non_null(), sel_new_fn, vert_name) }
            .ok_or_else(|| RenderError::ShaderCompilation("missing vertex_main function".into()))?;
        let vert_fn = OwnedObjc::from_owned(vert_ptr);

        // SAFETY: `newFunctionWithName:` returns owned (+1) `id<MTLFunction>`.
        let frag_ptr = unsafe { msg_obj_obj(library.as_non_null(), sel_new_fn, frag_name) }
            .ok_or_else(|| {
                RenderError::ShaderCompilation("missing fragment_main function".into())
            })?;
        let frag_fn = OwnedObjc::from_owned(frag_ptr);

        let desc_cls = get_class(c"MTLRenderPipelineDescriptor")?;
        let sel_new = get_sel(c"new")?;
        // SAFETY: `+[MTLRenderPipelineDescriptor new]` returns an owned (+1) descriptor.
        let desc_ptr = unsafe { msg_obj_0(desc_cls, sel_new) }.ok_or_else(|| {
            RenderError::ShaderCompilation("MTLRenderPipelineDescriptor new returned nil".into())
        })?;
        let desc = OwnedObjc::from_owned(desc_ptr);

        let sel_set_vert = get_sel(c"setVertexFunction:")?;
        let sel_set_frag = get_sel(c"setFragmentFunction:")?;
        let sel_color_atts = get_sel(c"colorAttachments")?;
        let sel_subscript = get_sel(c"objectAtIndexedSubscript:")?;
        let sel_set_pf = get_sel(c"setPixelFormat:")?;
        let sel_set_blend = get_sel(c"setBlendingEnabled:")?;
        let sel_rgb_op = get_sel(c"setRgbBlendOperation:")?;
        let sel_alpha_op = get_sel(c"setAlphaBlendOperation:")?;
        let sel_src_rgb = get_sel(c"setSourceRGBBlendFactor:")?;
        let sel_src_alpha = get_sel(c"setSourceAlphaBlendFactor:")?;
        let sel_dst_rgb = get_sel(c"setDestinationRGBBlendFactor:")?;
        let sel_dst_alpha = get_sel(c"setDestinationAlphaBlendFactor:")?;

        // SAFETY: Valid `MTLRenderPipelineDescriptor` and `MTLFunction` objects.
        unsafe {
            msg_void_obj(desc.as_non_null(), sel_set_vert, vert_fn.as_non_null());
            msg_void_obj(desc.as_non_null(), sel_set_frag, frag_fn.as_non_null());
        }

        // SAFETY: `colorAttachments` and `objectAtIndexedSubscript:0` return autoreleased objects.
        let atts = unsafe { msg_obj_0(desc.as_non_null(), sel_color_atts) }.ok_or_else(|| {
            RenderError::ShaderCompilation("pipeline colorAttachments returned nil".into())
        })?;
        let att0 = unsafe { msg_obj_usize(atts, sel_subscript, 0) }.ok_or_else(|| {
            RenderError::ShaderCompilation("pipeline colorAttachments[0] returned nil".into())
        })?;

        // SAFETY: Configures RGBA8Unorm alpha blending on color attachment 0.
        unsafe {
            msg_void_usize(att0, sel_set_pf, MTL_PIXEL_FORMAT_RGBA8_UNORM);
            msg_void_bool(att0, sel_set_blend, true);
            msg_void_usize(att0, sel_rgb_op, MTL_BLEND_OPERATION_ADD);
            msg_void_usize(att0, sel_alpha_op, MTL_BLEND_OPERATION_ADD);
            msg_void_usize(att0, sel_src_rgb, MTL_BLEND_FACTOR_SOURCE_ALPHA);
            msg_void_usize(att0, sel_src_alpha, MTL_BLEND_FACTOR_ONE);
            msg_void_usize(att0, sel_dst_rgb, MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA);
            msg_void_usize(att0, sel_dst_alpha, MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA);
        }

        let sel_new_pso = get_sel(c"newRenderPipelineStateWithDescriptor:error:")?;
        let new_pso_fn: unsafe extern "C" fn(
            NonNull<c_void>,
            NonNull<c_void>,
            NonNull<c_void>,
            *mut Option<NonNull<c_void>>,
        ) -> Option<NonNull<c_void>> =
            // SAFETY: Exact signature for `-[id<MTLDevice> newRenderPipelineStateWithDescriptor:error:]`.
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };

        let mut pso_err: Option<NonNull<c_void>> = None;
        // SAFETY: Valid device and descriptor; returns owned (+1) `id<MTLRenderPipelineState>`.
        let pso_ptr = unsafe {
            new_pso_fn(device, sel_new_pso, desc.as_non_null(), &raw mut pso_err)
        }
        .ok_or_else(|| RenderError::ShaderCompilation(describe_nserror(pso_err)))?;

        Ok(OwnedObjc::from_owned(pso_ptr))
    }

    impl MuxRenderTarget for MetalOffscreenTarget {
        fn render_frame(&mut self, scene: &RenderScene) -> Result<RenderedFrame, RenderError> {
            let started = Instant::now();
            let (phys_w, phys_h) = scene.physical_dimensions()?;
            let _pool = AutoreleasePool::push();

            // 1. Allocate offscreen `MTLTexture` in `MTLStorageModeShared` (Unified Memory).
            let tex_desc_cls = get_class(c"MTLTextureDescriptor")?;
            let sel_tex_2d = get_sel(c"texture2DDescriptorWithPixelFormat:width:height:mipmapped:")?;
            let tex_2d_fn: unsafe extern "C" fn(
                NonNull<c_void>,
                NonNull<c_void>,
                usize,
                usize,
                usize,
                bool,
            ) -> Option<NonNull<c_void>> =
                // SAFETY: Exact signature for `MTLTextureDescriptor` factory.
                unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
            // SAFETY: Valid class and non-zero texture dimensions.
            let tex_desc = unsafe {
                tex_2d_fn(
                    tex_desc_cls,
                    sel_tex_2d,
                    MTL_PIXEL_FORMAT_RGBA8_UNORM,
                    phys_w as usize,
                    phys_h as usize,
                    false,
                )
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("MTLTextureDescriptor factory returned nil".into())
            })?;

            let sel_set_usage = get_sel(c"setUsage:")?;
            let sel_set_storage = get_sel(c"setStorageMode:")?;
            // SAFETY: Configures render-target + CPU-readable shared texture descriptor.
            unsafe {
                msg_void_usize(
                    tex_desc,
                    sel_set_usage,
                    MTL_TEXTURE_USAGE_RENDER_TARGET | MTL_TEXTURE_USAGE_SHADER_READ,
                );
                msg_void_usize(tex_desc, sel_set_storage, MTL_STORAGE_MODE_SHARED);
            }

            let sel_new_tex = get_sel(c"newTextureWithDescriptor:")?;
            // SAFETY: `newTextureWithDescriptor:` returns an owned (+1) `id<MTLTexture>`.
            let tex_ptr =
                unsafe { msg_obj_obj(self.device.as_non_null(), sel_new_tex, tex_desc) }
                    .ok_or_else(|| {
                        RenderError::CommandExecution("MTLDevice newTextureWithDescriptor failed".into())
                    })?;
            let texture = OwnedObjc::from_owned(tex_ptr);

            // 2. Configure render pass clearing to `scene.clear_color` and storing into `texture`.
            let pass_cls = get_class(c"MTLRenderPassDescriptor")?;
            let sel_pass_desc = get_sel(c"renderPassDescriptor")?;
            let sel_color_atts = get_sel(c"colorAttachments")?;
            let sel_subscript = get_sel(c"objectAtIndexedSubscript:")?;
            let sel_set_tex = get_sel(c"setTexture:")?;
            let sel_set_load = get_sel(c"setLoadAction:")?;
            let sel_set_store = get_sel(c"setStoreAction:")?;
            let sel_set_clear = get_sel(c"setClearColor:")?;

            // SAFETY: Autoreleased render pass descriptor and color attachment 0.
            let pass_desc = unsafe { msg_obj_0(pass_cls, sel_pass_desc) }.ok_or_else(|| {
                RenderError::CommandExecution("MTLRenderPassDescriptor returned nil".into())
            })?;
            let pass_atts = unsafe { msg_obj_0(pass_desc, sel_color_atts) }.ok_or_else(|| {
                RenderError::CommandExecution("render pass colorAttachments returned nil".into())
            })?;
            let pass_att0 = unsafe { msg_obj_usize(pass_atts, sel_subscript, 0) }.ok_or_else(|| {
                RenderError::CommandExecution("render pass colorAttachments[0] returned nil".into())
            })?;

            let clear = MtlClearColor {
                red: f64::from(scene.clear_color.r) / 255.0,
                green: f64::from(scene.clear_color.g) / 255.0,
                blue: f64::from(scene.clear_color.b) / 255.0,
                alpha: f64::from(scene.clear_color.a) / 255.0,
            };
            let set_clear_fn: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>, MtlClearColor) =
                // SAFETY: Exact signature for `-[MTLRenderPassColorAttachmentDescriptor setClearColor:]`.
                unsafe { std::mem::transmute(objc_msgSend as *const c_void) };

            // SAFETY: Valid attachment descriptor and texture.
            unsafe {
                msg_void_obj(pass_att0, sel_set_tex, texture.as_non_null());
                msg_void_usize(pass_att0, sel_set_load, MTL_LOAD_ACTION_CLEAR);
                msg_void_usize(pass_att0, sel_set_store, MTL_STORE_ACTION_STORE);
                set_clear_fn(pass_att0, sel_set_clear, clear);
            }

            // 3. Encode GPU draw pass for all scene quads.
            let sel_cmd_buf = get_sel(c"commandBuffer")?;
            let sel_encoder = get_sel(c"renderCommandEncoderWithDescriptor:")?;
            // SAFETY: Creates autoreleased command buffer and render command encoder.
            let cmd_buf =
                unsafe { msg_obj_0(self.command_queue.as_non_null(), sel_cmd_buf) }.ok_or_else(
                    || RenderError::CommandExecution("MTLCommandQueue commandBuffer returned nil".into()),
                )?;
            let encoder = unsafe { msg_obj_obj(cmd_buf, sel_encoder, pass_desc) }.ok_or_else(|| {
                RenderError::CommandExecution("renderCommandEncoderWithDescriptor returned nil".into())
            })?;

            let sel_set_viewport = get_sel(c"setViewport:")?;
            let set_vp_fn: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>, MtlViewport) =
                // SAFETY: Exact signature for `-[id<MTLRenderCommandEncoder> setViewport:]`.
                unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
            let viewport = MtlViewport {
                origin_x: 0.0,
                origin_y: 0.0,
                width: f64::from(phys_w),
                height: f64::from(phys_h),
                znear: 0.0,
                zfar: 1.0,
            };
            let sel_set_pso = get_sel(c"setRenderPipelineState:")?;
            // SAFETY: Valid render command encoder and pipeline state.
            unsafe {
                set_vp_fn(encoder, sel_set_viewport, viewport);
                msg_void_obj(encoder, sel_set_pso, self.pipeline_state.as_non_null());
            }

            let vertices = build_ndc_vertices(scene);
            let _vertex_buffer = if !vertices.is_empty() {
                let byte_len = vertices
                    .len()
                    .checked_mul(std::mem::size_of::<MetalVertex>())
                    .ok_or_else(|| {
                        RenderError::CommandExecution("vertex buffer size overflow".into())
                    })?;
                let sel_new_buf = get_sel(c"newBufferWithBytes:length:options:")?;
                let new_buf_fn: unsafe extern "C" fn(
                    NonNull<c_void>,
                    NonNull<c_void>,
                    *const c_void,
                    usize,
                    usize,
                ) -> Option<NonNull<c_void>> =
                    // SAFETY: Exact signature for `-[id<MTLDevice> newBufferWithBytes:length:options:]`.
                    unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
                // SAFETY: `vertices` slice is valid for `byte_len` bytes; returns owned (+1) `id<MTLBuffer>`.
                let vbuf_ptr = unsafe {
                    new_buf_fn(
                        self.device.as_non_null(),
                        sel_new_buf,
                        vertices.as_ptr().cast::<c_void>(),
                        byte_len,
                        MTL_RESOURCE_STORAGE_MODE_SHARED,
                    )
                }
                .ok_or_else(|| {
                    RenderError::CommandExecution("MTLDevice newBufferWithBytes failed".into())
                })?;
                let vbuf = OwnedObjc::from_owned(vbuf_ptr);

                let sel_set_vbuf = get_sel(c"setVertexBuffer:offset:atIndex:")?;
                let set_vbuf_fn: unsafe extern "C" fn(
                    NonNull<c_void>,
                    NonNull<c_void>,
                    NonNull<c_void>,
                    usize,
                    usize,
                ) =
                    // SAFETY: Exact signature for `setVertexBuffer:offset:atIndex:`.
                    unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
                let sel_draw = get_sel(c"drawPrimitives:vertexStart:vertexCount:")?;
                let draw_fn: unsafe extern "C" fn(
                    NonNull<c_void>,
                    NonNull<c_void>,
                    usize,
                    usize,
                    usize,
                ) =
                    // SAFETY: Exact signature for `drawPrimitives:vertexStart:vertexCount:`.
                    unsafe { std::mem::transmute(objc_msgSend as *const c_void) };

                // SAFETY: `vbuf` stays alive until after `waitUntilCompleted` via `_vertex_buffer`.
                unsafe {
                    set_vbuf_fn(encoder, sel_set_vbuf, vbuf.as_non_null(), 0, 0);
                    draw_fn(
                        encoder,
                        sel_draw,
                        MTL_PRIMITIVE_TYPE_TRIANGLE,
                        0,
                        vertices.len(),
                    );
                }
                Some(vbuf)
            } else {
                None
            };

            let sel_end = get_sel(c"endEncoding")?;
            let sel_commit = get_sel(c"commit")?;
            let sel_wait = get_sel(c"waitUntilCompleted")?;
            let sel_status = get_sel(c"status")?;
            let sel_error = get_sel(c"error")?;

            // SAFETY: Ends render pass, commits command buffer, and waits synchronously for GPU completion.
            unsafe {
                msg_void_0(encoder, sel_end);
                msg_void_0(cmd_buf, sel_commit);
                msg_void_0(cmd_buf, sel_wait);
            }

            let status_fn: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>) -> usize =
                // SAFETY: Exact signature for `-[id<MTLCommandBuffer> status]`.
                unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
            // SAFETY: Command buffer has completed execution.
            let status = unsafe { status_fn(cmd_buf, sel_status) };
            if status != MTL_COMMAND_BUFFER_STATUS_COMPLETED {
                // SAFETY: Reads optional `NSError*` from failed command buffer.
                let err = unsafe { msg_obj_0(cmd_buf, sel_error) };
                return Err(RenderError::CommandExecution(format!(
                    "command buffer status {status}: {}",
                    describe_nserror(err)
                )));
            }

            // 4. Read back GPU-rendered RGBA8 pixels into CPU memory via `MTLTexture::getBytes`.
            let bytes_per_row = (phys_w as usize)
                .checked_mul(4)
                .ok_or(RenderError::InvalidDimensions {
                    width: scene.logical_width,
                    height: scene.logical_height,
                    scale: scene.scale,
                })?;
            let total_bytes =
                bytes_per_row
                    .checked_mul(phys_h as usize)
                    .ok_or(RenderError::InvalidDimensions {
                        width: scene.logical_width,
                        height: scene.logical_height,
                        scale: scene.scale,
                    })?;
            let mut rgba_pixels = vec![0u8; total_bytes];

            let sel_get_bytes = get_sel(c"getBytes:bytesPerRow:fromRegion:mipmapLevel:")?;
            let get_bytes_fn: unsafe extern "C" fn(
                NonNull<c_void>,
                NonNull<c_void>,
                *mut c_void,
                usize,
                MtlRegion,
                usize,
            ) =
                // SAFETY: Exact signature for `-[id<MTLTexture> getBytes:bytesPerRow:fromRegion:mipmapLevel:]`.
                unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
            let region = MtlRegion {
                origin: MtlOrigin { x: 0, y: 0, z: 0 },
                size: MtlSize {
                    width: phys_w as usize,
                    height: phys_h as usize,
                    depth: 1,
                },
            };
            // SAFETY: `rgba_pixels` has length `bytes_per_row * phys_h`, matching `region`.
            unsafe {
                get_bytes_fn(
                    texture.as_non_null(),
                    sel_get_bytes,
                    rgba_pixels.as_mut_ptr().cast::<c_void>(),
                    bytes_per_row,
                    region,
                    0,
                );
            }

            let render_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            Ok(RenderedFrame {
                width: phys_w,
                height: phys_h,
                logical_width: scene.logical_width,
                logical_height: scene.logical_height,
                scale: scene.scale,
                rgba_pixels,
                render_ms,
                backend: RenderBackendInfo {
                    device_name: self.device_name.clone(),
                    activation_policy: self.activation_policy,
                },
            })
        }

        fn backend_name(&self) -> &str {
            &self.device_name
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod macos_metal {
    use super::{ActivationPolicy, MuxRenderTarget, RenderError, RenderScene, RenderedFrame};

    pub fn ensure_prohibited_activation_policy() -> Result<ActivationPolicy, RenderError> {
        Err(RenderError::MetalUnavailable(
            "NSApplicationActivationPolicyProhibited requires macOS".into(),
        ))
    }

    #[derive(Debug)]
    pub struct MetalOffscreenTarget;

    impl MetalOffscreenTarget {
        pub fn new() -> Result<Self, RenderError> {
            Err(RenderError::MetalUnavailable(
                "Metal offscreen rendering requires macOS Apple Silicon".into(),
            ))
        }

        #[must_use]
        pub const fn activation_policy(&self) -> ActivationPolicy {
            ActivationPolicy::Prohibited
        }
    }

    impl MuxRenderTarget for MetalOffscreenTarget {
        fn render_frame(&mut self, _scene: &RenderScene) -> Result<RenderedFrame, RenderError> {
            Err(RenderError::MetalUnavailable(
                "Metal offscreen rendering requires macOS Apple Silicon".into(),
            ))
        }

        fn backend_name(&self) -> &str {
            "unavailable"
        }
    }
}

pub use macos_metal::{MetalOffscreenTarget, ensure_prohibited_activation_policy};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metal_vertex_matches_msl_32_byte_layout() {
        assert_eq!(std::mem::size_of::<MetalVertex>(), 32);
    }

    #[test]
    fn validate_dimensions_enforces_bounds_and_oom_cap() {
        assert_eq!(validate_dimensions(1440, 900, 2.0).ok(), Some((2880, 1800)));
        assert!(validate_dimensions(0, 900, 1.0).is_err());
        assert!(validate_dimensions(1440, 0, 1.0).is_err());
        assert!(validate_dimensions(1440, 900, 0.0).is_err());
        assert!(validate_dimensions(1440, 900, f64::NAN).is_err());
        assert!(validate_dimensions(1440, 900, 9.0).is_err());
        // 16384 * 16384 * 4 = 1 GiB > 256 MiB framebuffer cap.
        assert!(validate_dimensions(16_384, 16_384, 1.0).is_err());
    }

    #[test]
    fn build_ndc_vertices_maps_top_left_quad_to_metal_ndc() {
        let scene = RenderScene {
            logical_width: 100,
            logical_height: 100,
            scale: 1.0,
            clear_color: ColorRgba::rgb(0, 0, 0),
            skin: "clean-studio".into(),
            display_mode: DisplayMode::Boring,
            frame_time_ms: 0,
            quads: vec![SceneQuad::new(
                "top_left",
                "chrome",
                0.0,
                0.0,
                50.0,
                50.0,
                ColorRgba::rgb(255, 0, 0),
            )],
        };
        let verts = build_ndc_vertices(&scene);
        assert_eq!(verts.len(), 6);
        assert_eq!(verts[0].pos, [-1.0, 1.0]);
        assert_eq!(verts[1].pos, [0.0, 1.0]);
        assert_eq!(verts[2].pos, [-1.0, 0.0]);
    }

    #[test]
    fn boring_slot_bridge_returns_none_in_all_modes() -> Result<(), RenderError> {
        let mut bridge = BoringSlotBridge;
        assert_eq!(bridge.slot_id(), "status_strip");
        assert!(bridge.sync_frame(0, DisplayMode::Boring)?.is_none());
        assert!(bridge.sync_frame(1_000, DisplayMode::Fun)?.is_none());
        Ok(())
    }
}
