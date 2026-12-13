//! Shared RGBA8 CPU + CoreText (`0xProto`) rasterizer implementing [`MuxRenderTarget`].
//!
//! Renders Variant `#16` scenes in strict order:
//! 1. `scene.clear_color`
//! 2. `scene.quads`: hard pixel shadows (`shadow_dx`, `shadow_dy`, `shadow_alpha`), alpha-blended
//!    fills (with optional `corner_radius`), and crisp `border_width` borders (`border_color`)
//! 3. `scene.sprites`: nearest-neighbor RGBA8 alpha-blended blits (supporting `flip_x`)
//! 4. `scene.texts`: clipped, aligned `0xProto-Regular` / `0xProto-Bold` glyphs via CoreText

use std::time::Instant;

use crate::render_target::{
    ActivationPolicy, ColorRgba, MuxRenderTarget, RenderBackendInfo, RenderError, RenderScene,
    RenderedFrame, SceneQuad, SceneSprite, SceneText, TextAlign,
};

#[cfg(target_os = "macos")]
const FONT_REGULAR_BYTES: &[u8] = include_bytes!("../assets/fonts/0xProto-Regular.ttf");
#[cfg(target_os = "macos")]
const FONT_BOLD_BYTES: &[u8] = include_bytes!("../assets/fonts/0xProto-Bold.ttf");

/// Shared CoreText + software RGBA8 [`MuxRenderTarget`] for Variant `#16` scenes.
#[derive(Debug)]
pub struct SceneRasterTarget {
    #[cfg(target_os = "macos")]
    text_cache: macos_text::CoreTextCache,
    backend_name: &'static str,
}

impl SceneRasterTarget {
    /// Initializes the shared `0xProto` CoreText rasterizer without creating any window or dock icon.
    pub fn new() -> Result<Self, RenderError> {
        #[cfg(target_os = "macos")]
        {
            let text_cache = macos_text::CoreTextCache::new()?;
            Ok(Self {
                text_cache,
                backend_name: "CoreText+RGBA8",
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(RenderError::MetalUnavailable(
                "SceneRasterTarget CoreText backend requires macOS".into(),
            ))
        }
    }
}

impl MuxRenderTarget for SceneRasterTarget {
    fn render_frame(&mut self, scene: &RenderScene) -> Result<RenderedFrame, RenderError> {
        let started = Instant::now();
        let (phys_w, phys_h) = scene.physical_dimensions()?;
        let total_bytes = (phys_w as usize)
            .checked_mul(phys_h as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(RenderError::InvalidDimensions {
                width: scene.logical_width,
                height: scene.logical_height,
                scale: scene.scale,
            })?;

        let mut rgba = vec![0u8; total_bytes];
        fill_clear_color(&mut rgba, scene.clear_color);

        let scale = scene.scale;
        for quad in &scene.quads {
            draw_quad(&mut rgba, phys_w, phys_h, scale, quad);
        }
        for sprite in &scene.sprites {
            draw_sprite(&mut rgba, phys_w, phys_h, scale, sprite);
        }

        #[cfg(target_os = "macos")]
        if !scene.texts.is_empty() {
            self.text_cache
                .draw_texts(&mut rgba, phys_w, phys_h, scale, &scene.texts)?;
        }

        let render_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(RenderedFrame {
            width: phys_w,
            height: phys_h,
            logical_width: scene.logical_width,
            logical_height: scene.logical_height,
            scale: scene.scale,
            rgba_pixels: rgba,
            render_ms,
            backend: RenderBackendInfo {
                device_name: self.backend_name.to_owned(),
                activation_policy: ActivationPolicy::Prohibited,
            },
        })
    }

    fn backend_name(&self) -> &str {
        self.backend_name
    }
}

fn fill_clear_color(buf: &mut [u8], color: ColorRgba) {
    if buf.len() < 4 {
        return;
    }
    if color.r == color.g && color.g == color.b && color.b == color.a {
        buf.fill(color.r);
        return;
    }
    buf[0] = color.r;
    buf[1] = color.g;
    buf[2] = color.b;
    buf[3] = color.a;
    let mut filled = 4usize;
    while filled < buf.len() {
        let step = filled.min(buf.len() - filled);
        buf.copy_within(0..step, filled);
        filled += step;
    }
}

fn scale_rect_to_pixels(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
    phys_w: u32,
    phys_h: u32,
) -> Option<(i32, i32, i32, i32)> {
    if !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
    {
        return None;
    }
    let rx0 = (x * scale).round() as i64;
    let ry0 = (y * scale).round() as i64;
    let rx1 = ((x + width) * scale).round() as i64;
    let ry1 = ((y + height) * scale).round() as i64;
    let x0 = rx0.clamp(0, i64::from(phys_w)) as i32;
    let y0 = ry0.clamp(0, i64::from(phys_h)) as i32;
    let x1 = rx1.clamp(0, i64::from(phys_w)) as i32;
    let y1 = ry1.clamp(0, i64::from(phys_h)) as i32;
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some((x0, y0, x1, y1))
    }
}

fn draw_quad(buf: &mut [u8], phys_w: u32, phys_h: u32, scale: f64, quad: &SceneQuad) {
    let quad_px =
        scale_rect_to_pixels(quad.x, quad.y, quad.width, quad.height, scale, phys_w, phys_h);

    if quad.shadow_alpha > 0 && (quad.shadow_dx != 0.0 || quad.shadow_dy != 0.0) {
        if let Some(srect) = scale_rect_to_pixels(
            quad.x + quad.shadow_dx,
            quad.y + quad.shadow_dy,
            quad.width,
            quad.height,
            scale,
            phys_w,
            phys_h,
        ) {
            let shadow_color = ColorRgba::rgba(0, 0, 0, quad.shadow_alpha);
            if quad.color.a == 255 && (quad.corner_radius <= 0.0 || !quad.corner_radius.is_finite())
            {
                if let Some(qrect) = quad_px {
                    draw_shadow_outside_opaque_quad(buf, phys_w, srect, qrect, shadow_color);
                } else {
                    fill_rect_solid(buf, phys_w, srect, shadow_color);
                }
            } else {
                fill_rect_solid(buf, phys_w, srect, shadow_color);
            }
        }
    }

    let Some((x0, y0, x1, y1)) = quad_px else {
        return;
    };

    if quad.color.a > 0 {
        if quad.corner_radius > 0.0 && quad.corner_radius.is_finite() {
            let r_px = (quad.corner_radius * scale).round().max(0.0) as i32;
            fill_rounded_rect(buf, phys_w, (x0, y0, x1, y1), r_px, quad.color);
        } else {
            fill_rect_solid(buf, phys_w, (x0, y0, x1, y1), quad.color);
        }
    }

    if quad.border_width > 0.0 && quad.border_width.is_finite() {
        if let Some(bc) = quad.border_color {
            if bc.a > 0 {
                let bw = ((quad.border_width * scale).round() as i32).max(1);
                stroke_rect_border(buf, phys_w, (x0, y0, x1, y1), bw, bc);
            }
        }
    }
}

fn draw_shadow_outside_opaque_quad(
    buf: &mut [u8],
    phys_w: u32,
    shadow: (i32, i32, i32, i32),
    opaque: (i32, i32, i32, i32),
    color: ColorRgba,
) {
    let (sx0, sy0, sx1, sy1) = shadow;
    let (qx0, qy0, qx1, qy1) = opaque;
    if sy0 < qy0 {
        let top_y1 = sy1.min(qy0);
        if top_y1 > sy0 {
            fill_rect_solid(buf, phys_w, (sx0, sy0, sx1, top_y1), color);
        }
    }
    if sy1 > qy1 {
        let bot_y0 = sy0.max(qy1);
        if sy1 > bot_y0 {
            fill_rect_solid(buf, phys_w, (sx0, bot_y0, sx1, sy1), color);
        }
    }
    let my0 = sy0.max(qy0);
    let my1 = sy1.min(qy1);
    if my1 > my0 {
        if sx0 < qx0 {
            let left_x1 = sx1.min(qx0);
            if left_x1 > sx0 {
                fill_rect_solid(buf, phys_w, (sx0, my0, left_x1, my1), color);
            }
        }
        if sx1 > qx1 {
            let right_x0 = sx0.max(qx1);
            if sx1 > right_x0 {
                fill_rect_solid(buf, phys_w, (right_x0, my0, sx1, my1), color);
            }
        }
    }
}

fn fill_rect_solid(buf: &mut [u8], phys_w: u32, rect: (i32, i32, i32, i32), color: ColorRgba) {
    if color.a == 0 {
        return;
    }
    let (x0, y0, x1, y1) = rect;
    let stride = (phys_w as usize) * 4;
    let x0_u = x0 as usize;
    let x1_u = x1 as usize;
    let row_bytes = (x1_u - x0_u) * 4;
    if row_bytes == 0 {
        return;
    }

    if color.a == 255 {
        let first_start = (y0 as usize) * stride + x0_u * 4;
        let first_row = &mut buf[first_start..first_start + row_bytes];
        fill_clear_color(first_row, color);
        for y in (y0 + 1)..y1 {
            let dst_start = (y as usize) * stride + x0_u * 4;
            buf.copy_within(first_start..first_start + row_bytes, dst_start);
        }
        return;
    }

    let sa = u16::from(color.a);
    let inv_a = 255 - sa;
    let sr = u16::from(color.r) * sa;
    let sg = u16::from(color.g) * sa;
    let sb = u16::from(color.b) * sa;
    for y in y0..y1 {
        let start = (y as usize) * stride + x0_u * 4;
        let row = &mut buf[start..start + row_bytes];
        for px in row.as_chunks_mut::<4>().0 {
            if px[3] == 0 {
                px.copy_from_slice(&[color.r, color.g, color.b, color.a]);
            } else {
                px[0] = ((sr + u16::from(px[0]) * inv_a + 127) / 255) as u8;
                px[1] = ((sg + u16::from(px[1]) * inv_a + 127) / 255) as u8;
                px[2] = ((sb + u16::from(px[2]) * inv_a + 127) / 255) as u8;
                px[3] = (sa + (u16::from(px[3]) * inv_a + 127) / 255).min(255) as u8;
            }
        }
    }
}

fn fill_rounded_rect(
    buf: &mut [u8],
    phys_w: u32,
    rect: (i32, i32, i32, i32),
    radius: i32,
    color: ColorRgba,
) {
    let (x0, y0, x1, y1) = rect;
    let w = x1 - x0;
    let h = y1 - y0;
    let r = radius.min(w / 2).min(h / 2);
    if r <= 0 {
        fill_rect_solid(buf, phys_w, rect, color);
        return;
    }
    let stride = (phys_w as usize) * 4;
    let r2 = i64::from(r) * i64::from(r);
    for y in y0..y1 {
        let dy = y - y0;
        let cy = if dy < r {
            Some(r - dy)
        } else if dy >= h - r {
            Some(dy - (h - r - 1))
        } else {
            None
        };
        let row_start = (y as usize) * stride;
        for x in x0..x1 {
            let dx = x - x0;
            if let Some(oy) = cy {
                let cx = if dx < r {
                    Some(r - dx)
                } else if dx >= w - r {
                    Some(dx - (w - r - 1))
                } else {
                    None
                };
                if let Some(ox) = cx {
                    if i64::from(ox) * i64::from(ox) + i64::from(oy) * i64::from(oy) > r2 {
                        continue;
                    }
                }
            }
            let idx = row_start + (x as usize) * 4;
            blend_pixel(&mut buf[idx..idx + 4], [color.r, color.g, color.b, color.a]);
        }
    }
}

fn stroke_rect_border(
    buf: &mut [u8],
    phys_w: u32,
    rect: (i32, i32, i32, i32),
    bw: i32,
    color: ColorRgba,
) {
    let (x0, y0, x1, y1) = rect;
    let bx = bw.min((x1 - x0 + 1) / 2);
    let by = bw.min((y1 - y0 + 1) / 2);
    if bx <= 0 || by <= 0 {
        return;
    }
    // Top and bottom full-width border strips.
    fill_rect_solid(buf, phys_w, (x0, y0, x1, y0 + by), color);
    if y1 - by > y0 + by {
        fill_rect_solid(buf, phys_w, (x0, y1 - by, x1, y1), color);
    } else if y1 > y0 + by {
        fill_rect_solid(buf, phys_w, (x0, y0 + by, x1, y1), color);
        return;
    }
    // Left and right inner vertical strips between top and bottom borders.
    let mid_y0 = y0 + by;
    let mid_y1 = y1 - by;
    if mid_y1 > mid_y0 {
        fill_rect_solid(buf, phys_w, (x0, mid_y0, x0 + bx, mid_y1), color);
        if x1 - bx > x0 + bx {
            fill_rect_solid(buf, phys_w, (x1 - bx, mid_y0, x1, mid_y1), color);
        } else if x1 > x0 + bx {
            fill_rect_solid(buf, phys_w, (x0 + bx, mid_y0, x1, mid_y1), color);
        }
    }
}

fn draw_sprite(buf: &mut [u8], phys_w: u32, phys_h: u32, scale: f64, sprite: &SceneSprite) {
    if sprite.tex_w == 0 || sprite.tex_h == 0 {
        return;
    }
    let expected_len = (sprite.tex_w as usize)
        .saturating_mul(sprite.tex_h as usize)
        .saturating_mul(4);
    if sprite.rgba_pixels.len() < expected_len {
        return;
    }
    if !sprite.x.is_finite()
        || !sprite.y.is_finite()
        || !sprite.width.is_finite()
        || !sprite.height.is_finite()
        || sprite.width <= 0.0
        || sprite.height <= 0.0
    {
        return;
    }

    let raw_x0 = i128::from((sprite.x * scale).round() as i64);
    let raw_y0 = i128::from((sprite.y * scale).round() as i64);
    let raw_x1 = i128::from(((sprite.x + sprite.width) * scale).round() as i64);
    let raw_y1 = i128::from(((sprite.y + sprite.height) * scale).round() as i64);
    let dst_w = raw_x1 - raw_x0;
    let dst_h = raw_y1 - raw_y0;
    if dst_w <= 0 || dst_h <= 0 {
        return;
    }

    let x0 = raw_x0.clamp(0, i128::from(phys_w));
    let y0 = raw_y0.clamp(0, i128::from(phys_h));
    let x1 = raw_x1.clamp(0, i128::from(phys_w));
    let y1 = raw_y1.clamp(0, i128::from(phys_h));
    if x1 <= x0 || y1 <= y0 {
        return;
    }

    let tex_w = i128::from(sprite.tex_w);
    let tex_h = i128::from(sprite.tex_h);
    let stride = (phys_w as usize) * 4;
    let tex_stride = (sprite.tex_w as usize) * 4;

    for dy in y0..y1 {
        let sy = (((dy - raw_y0) * tex_h) / dst_h).clamp(0, tex_h - 1) as usize;
        let src_row = &sprite.rgba_pixels[sy * tex_stride..(sy + 1) * tex_stride];
        let dst_row = &mut buf[(dy as usize) * stride..((dy as usize) + 1) * stride];
        for dx in x0..x1 {
            let raw_sx = (((dx - raw_x0) * tex_w) / dst_w).clamp(0, tex_w - 1);
            let sx = if sprite.flip_x {
                (tex_w - 1 - raw_sx) as usize
            } else {
                raw_sx as usize
            };
            let s_off = sx * 4;
            let sa = src_row[s_off + 3];
            if sa == 0 {
                continue;
            }
            let d_off = (dx as usize) * 4;
            if sa == 255 {
                dst_row[d_off..d_off + 4].copy_from_slice(&src_row[s_off..s_off + 4]);
            } else {
                blend_pixel(
                    &mut dst_row[d_off..d_off + 4],
                    [
                        src_row[s_off],
                        src_row[s_off + 1],
                        src_row[s_off + 2],
                        sa,
                    ],
                );
            }
        }
    }
}

#[inline]
fn blend_pixel(dst: &mut [u8], src: [u8; 4]) {
    let sa = u16::from(src[3]);
    if sa == 0 {
        return;
    }
    if sa == 255 || dst[3] == 0 {
        dst.copy_from_slice(&src);
        return;
    }
    let inv_a = 255 - sa;
    dst[0] = ((u16::from(src[0]) * sa + u16::from(dst[0]) * inv_a + 127) / 255) as u8;
    dst[1] = ((u16::from(src[1]) * sa + u16::from(dst[1]) * inv_a + 127) / 255) as u8;
    dst[2] = ((u16::from(src[2]) * sa + u16::from(dst[2]) * inv_a + 127) / 255) as u8;
    dst[3] = (sa + (u16::from(dst[3]) * inv_a + 127) / 255).min(255) as u8;
}

#[cfg(target_os = "macos")]
mod macos_text {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::ptr::{NonNull, null, null_mut};
    use std::sync::OnceLock;

    use super::{FONT_BOLD_BYTES, FONT_REGULAR_BYTES, RenderError, SceneText, TextAlign};

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const K_CG_IMAGE_BYTE_ORDER_32_BIG: u32 = 4 << 12;
    const RGBA_PREMUL_BITMAP_INFO: u32 =
        K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST | K_CG_IMAGE_BYTE_ORDER_32_BIG;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGAffineTransform {
        a: f64,
        b: f64,
        c: f64,
        d: f64,
        tx: f64,
        ty: f64,
    }

    impl CGAffineTransform {
        const IDENTITY: Self = Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;
        fn CFRelease(cf: *const c_void);
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        fn CFAttributedStringCreate(
            alloc: *const c_void,
            str_ref: *const c_void,
            attributes: *const c_void,
        ) -> *const c_void;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> *const c_void;
        fn CGColorCreate(space: *const c_void, components: *const f64) -> *const c_void;
        fn CGDataProviderCreateWithData(
            info: *mut c_void,
            data: *const c_void,
            size: usize,
            release_data: *const c_void,
        ) -> *const c_void;
        fn CGFontCreateWithDataProvider(provider: *const c_void) -> *const c_void;
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *const c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGContextSaveGState(c: *mut c_void);
        fn CGContextRestoreGState(c: *mut c_void);
        fn CGContextClipToRect(c: *mut c_void, rect: CGRect);
        fn CGContextSetTextMatrix(c: *mut c_void, t: CGAffineTransform);
        fn CGContextSetTextPosition(c: *mut c_void, x: f64, y: f64);
    }

    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        static kCTFontAttributeName: *const c_void;
        static kCTForegroundColorAttributeName: *const c_void;
        fn CTFontCreateWithGraphicsFont(
            graphics_font: *const c_void,
            size: f64,
            matrix: *const CGAffineTransform,
            attributes: *const c_void,
        ) -> *const c_void;
        fn CTFontGetAscent(font: *const c_void) -> f64;
        fn CTFontGetDescent(font: *const c_void) -> f64;
        fn CTLineCreateWithAttributedString(attr_string: *const c_void) -> *const c_void;
        fn CTLineGetTypographicBounds(
            line: *const c_void,
            ascent: *mut f64,
            descent: *mut f64,
            leading: *mut f64,
        ) -> f64;
        fn CTLineDraw(line: *const c_void, context: *mut c_void);
    }

    /// RAII wrapper releasing any retained CoreFoundation/CoreGraphics/CoreText object on drop.
    #[derive(Debug)]
    struct CfRef(NonNull<c_void>);

    // SAFETY: Cached immutable CTFont / CGFont / CGColorSpace references are thread-safe per Apple docs.
    unsafe impl Send for CfRef {}
    // SAFETY: Cached immutable CTFont / CGFont / CGColorSpace references are thread-safe per Apple docs.
    unsafe impl Sync for CfRef {}

    impl CfRef {
        fn from_raw(ptr: *const c_void, label: &str) -> Result<Self, RenderError> {
            NonNull::new(ptr.cast_mut()).map(Self).ok_or_else(|| {
                RenderError::CommandExecution(format!("CoreText/CoreGraphics returned null for {label}"))
            })
        }

        const fn as_ptr(&self) -> *const c_void {
            self.0.as_ptr().cast_const()
        }

        const fn as_mut_ptr(&self) -> *mut c_void {
            self.0.as_ptr()
        }
    }

    impl Drop for CfRef {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an owned CF/CG/CT object retained by a `Create` API.
            unsafe { CFRelease(self.0.as_ptr().cast_const()) };
        }
    }

    struct GlobalFontAssets {
        regular_cg: CfRef,
        bold_cg: CfRef,
        rgb_space: CfRef,
    }

    fn global_font_assets() -> Result<&'static GlobalFontAssets, RenderError> {
        static ASSETS: OnceLock<Result<GlobalFontAssets, String>> = OnceLock::new();
        let res = ASSETS.get_or_init(|| {
            let load_cg_font = |bytes: &'static [u8], name: &str| -> Result<CfRef, String> {
                // SAFETY: `bytes` is `'static`, so `release_data` can be null.
                let provider_ptr = unsafe {
                    CGDataProviderCreateWithData(
                        null_mut(),
                        bytes.as_ptr().cast::<c_void>(),
                        bytes.len(),
                        null(),
                    )
                };
                let provider = CfRef::from_raw(provider_ptr, name).map_err(|e| e.to_string())?;
                // SAFETY: `provider` is a valid CGDataProviderRef.
                let cg_font_ptr = unsafe { CGFontCreateWithDataProvider(provider.as_ptr()) };
                CfRef::from_raw(cg_font_ptr, name).map_err(|e| e.to_string())
            };
            let regular_cg = load_cg_font(FONT_REGULAR_BYTES, "0xProto-Regular.ttf")?;
            let bold_cg = load_cg_font(FONT_BOLD_BYTES, "0xProto-Bold.ttf")?;
            // SAFETY: `CGColorSpaceCreateDeviceRGB` takes no arguments and returns +1 ref.
            let space_ptr = unsafe { CGColorSpaceCreateDeviceRGB() };
            let rgb_space =
                CfRef::from_raw(space_ptr, "CGColorSpaceDeviceRGB").map_err(|e| e.to_string())?;
            Ok(GlobalFontAssets {
                regular_cg,
                bold_cg,
                rgb_space,
            })
        });
        res.as_ref()
            .map_err(|msg| RenderError::CommandExecution(msg.clone()))
    }

    #[derive(Debug)]
    pub(super) struct CoreTextCache {
        fonts: HashMap<(bool, u64), CfRef>,
    }

    impl CoreTextCache {
        pub(super) fn new() -> Result<Self, RenderError> {
            let _ = global_font_assets()?;
            Ok(Self {
                fonts: HashMap::new(),
            })
        }

        fn ct_font(&mut self, bold: bool, phys_size: f64) -> Result<*const c_void, RenderError> {
            let key = (bold, phys_size.to_bits());
            if let Some(existing) = self.fonts.get(&key) {
                return Ok(existing.as_ptr());
            }
            let assets = global_font_assets()?;
            let cg_font = if bold {
                assets.bold_cg.as_ptr()
            } else {
                assets.regular_cg.as_ptr()
            };
            // SAFETY: Valid `CGFontRef` and positive `phys_size`.
            let ct_ptr = unsafe { CTFontCreateWithGraphicsFont(cg_font, phys_size, null(), null()) };
            let ct_ref = CfRef::from_raw(ct_ptr, "CTFontCreateWithGraphicsFont")?;
            let raw = ct_ref.as_ptr();
            self.fonts.insert(key, ct_ref);
            Ok(raw)
        }

        pub(super) fn draw_texts(
            &mut self,
            rgba: &mut [u8],
            phys_w: u32,
            phys_h: u32,
            scale: f64,
            texts: &[SceneText],
        ) -> Result<(), RenderError> {
            let assets = global_font_assets()?;
            let stride = (phys_w as usize) * 4;
            // SAFETY: `rgba` is a valid mutable slice of `phys_w * phys_h * 4` bytes alive for
            // the entire lifetime of `ctx`, and `rgb_space` is a valid DeviceRGB color space.
            let ctx_ptr = unsafe {
                CGBitmapContextCreate(
                    rgba.as_mut_ptr().cast::<c_void>(),
                    phys_w as usize,
                    phys_h as usize,
                    8,
                    stride,
                    assets.rgb_space.as_ptr(),
                    RGBA_PREMUL_BITMAP_INFO,
                )
            };
            let ctx = CfRef::from_raw(ctx_ptr.cast_const(), "CGBitmapContextCreate")?;
            // SAFETY: `ctx` is a valid CGContextRef; identity text matrix keeps glyphs upright.
            unsafe { CGContextSetTextMatrix(ctx.as_mut_ptr(), CGAffineTransform::IDENTITY) };

            let phys_h_f = f64::from(phys_h);
            for item in texts {
                if item.text.is_empty()
                    || !item.x.is_finite()
                    || !item.y.is_finite()
                    || !item.width.is_finite()
                    || !item.height.is_finite()
                    || !item.font_size.is_finite()
                    || item.width <= 0.0
                    || item.height <= 0.0
                    || item.font_size <= 0.0
                    || item.color.a == 0
                {
                    continue;
                }

                let rx = item.x * scale;
                let ry = item.y * scale;
                let rw = item.width * scale;
                let rh = item.height * scale;
                let phys_font_size = (item.font_size * scale).max(1.0);
                if !rx.is_finite()
                    || !ry.is_finite()
                    || !rw.is_finite()
                    || !rh.is_finite()
                    || !phys_font_size.is_finite()
                {
                    continue;
                }
                let ct_font = self.ct_font(item.bold, phys_font_size)?;

                let components = [
                    f64::from(item.color.r) / 255.0,
                    f64::from(item.color.g) / 255.0,
                    f64::from(item.color.b) / 255.0,
                    f64::from(item.color.a) / 255.0,
                ];
                // SAFETY: `assets.rgb_space` is DeviceRGB and `components` has 4 `CGFloat`s.
                let color_ptr =
                    unsafe { CGColorCreate(assets.rgb_space.as_ptr(), components.as_ptr()) };
                let cg_color = CfRef::from_raw(color_ptr, "CGColorCreate")?;

                let keys = unsafe { [kCTFontAttributeName, kCTForegroundColorAttributeName] };
                let values = [ct_font, cg_color.as_ptr()];
                // SAFETY: `keys` and `values` hold 2 valid CF objects and standard CFType callbacks.
                let attrs_ptr = unsafe {
                    CFDictionaryCreate(
                        null(),
                        keys.as_ptr(),
                        values.as_ptr(),
                        2,
                        (&raw const kCFTypeDictionaryKeyCallBacks).cast::<c_void>(),
                        (&raw const kCFTypeDictionaryValueCallBacks).cast::<c_void>(),
                    )
                };
                let attrs = CfRef::from_raw(attrs_ptr, "CFDictionaryCreate")?;

                let bytes = item.text.as_bytes();
                let str_len = isize::try_from(bytes.len()).map_err(|_| {
                    RenderError::CommandExecution("text byte length exceeds CFIndex".into())
                })?;
                // SAFETY: `bytes` is valid UTF-8 of length `str_len`.
                let cf_str_ptr = unsafe {
                    CFStringCreateWithBytes(
                        null(),
                        bytes.as_ptr(),
                        str_len,
                        K_CF_STRING_ENCODING_UTF8,
                        0,
                    )
                };
                let cf_str = CfRef::from_raw(cf_str_ptr, "CFStringCreateWithBytes")?;

                // SAFETY: `cf_str` and `attrs` are valid CF objects.
                let attr_str_ptr =
                    unsafe { CFAttributedStringCreate(null(), cf_str.as_ptr(), attrs.as_ptr()) };
                let attr_str = CfRef::from_raw(attr_str_ptr, "CFAttributedStringCreate")?;

                // SAFETY: `attr_str` is a valid CFAttributedStringRef.
                let line_ptr = unsafe { CTLineCreateWithAttributedString(attr_str.as_ptr()) };
                let line = CfRef::from_raw(line_ptr, "CTLineCreateWithAttributedString")?;

                // SAFETY: `ct_font` and `line` are valid CoreText references.
                let (ascent, descent, line_width) = unsafe {
                    (
                        CTFontGetAscent(ct_font),
                        CTFontGetDescent(ct_font),
                        CTLineGetTypographicBounds(line.as_ptr(), null_mut(), null_mut(), null_mut()),
                    )
                };

                let line_h = ascent + descent;
                let y_top_baseline = if rh > line_h {
                    ry + (rh - line_h) * 0.5 + ascent
                } else {
                    ry + ascent
                };
                let cg_baseline_y = phys_h_f - y_top_baseline;
                let cg_x = match item.align {
                    TextAlign::Left => rx,
                    TextAlign::Center => rx + (rw - line_width) * 0.5,
                    TextAlign::Right => rx + rw - line_width,
                };

                let clip_rect = CGRect {
                    origin: CGPoint {
                        x: rx,
                        y: phys_h_f - (ry + rh),
                    },
                    size: CGSize {
                        width: rw,
                        height: rh,
                    },
                };

                // SAFETY: `ctx` and `line` are valid; SaveGState/RestoreGState are balanced.
                unsafe {
                    CGContextSaveGState(ctx.as_mut_ptr());
                    CGContextClipToRect(ctx.as_mut_ptr(), clip_rect);
                    CGContextSetTextPosition(ctx.as_mut_ptr(), cg_x, cg_baseline_y);
                    CTLineDraw(line.as_ptr(), ctx.as_mut_ptr());
                    CGContextRestoreGState(ctx.as_mut_ptr());
                }
            }

            Ok(())
        }
    }
}
