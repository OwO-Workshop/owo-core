//! Unified Apple Silicon Metal (`CAMetalLayer` + offscreen `MTLTexture`) GPU renderer for
//! `owo-mux` (`OwO-Workshop/owo-core-v2#103`, `CHARTER.md` §§6, 9).
//!
//! Compiles a single embedded MSL shader library once per renderer with six instanced
//! premultiplied-alpha pipelines targeting `MTLPixelFormatBGRA8Unorm` (80):
//! 1. `SceneGlow`: analytical 3-stop radial falloff evaluated per-pixel in the fragment shader.
//! 2. `SceneQuad`: analytical SDF rounded corners, crisp borders, outer outlines, TL/BR inset
//!    bevels, hard pixel offset shadows, and smooth analytical soft drop shadows.
//! 3. `SceneSprite`: nearest-neighbor pixel-art blits backed by a bounded `RGBA8Unorm` GPU
//!    shelf atlas (plus a bounded LRU fallback for oversized sprites), supporting `flip_x`,
//!    sub-rects, and color tint.
//! 4. `SceneText` (mono): CoreText (`0xProto` UI + configurable terminal font) tight-cropped
//!    `R8Unorm` alpha-mask GPU shelf-LRU atlas (color-independent reuse, 4 MiB) with gamma-1.8
//!    font smoothing and exact physical-pixel clipping.
//! 5. `SceneText` (color): `kCTFontTraitColorGlyphs` tight-cropped premultiplied `BGRA8Unorm`
//!    color-emoji GPU shelf-LRU atlas (4 MiB) with dim/alpha scaling.
//! 6. `Undercurl`: analytical anti-aliased sine-wave undercurl fragment shader matching CPU parity.

/// Total GPU texture atlas + dedicated sprite/Kitty cache budget (`32 MiB`; combined with
/// `16 MiB` `AtlasCache` and `12 MiB` decoded Buddy frames stays `<= 60 MiB < 64 MiB`,
/// `CHARTER.md` §10.6).
pub const MAX_GPU_ATLAS_BUDGET_BYTES: usize = 32 * 1024 * 1024;

/// Double-buffered `CAMetalLayer.maximumDrawableCount` ceiling (avoids triple-buffered IOSurface bloat).
pub const MAX_METAL_DRAWABLE_COUNT: usize = 2;

/// Double-buffered per-frame shared `MTLBuffer` staging ring length matching [`MAX_METAL_DRAWABLE_COUNT`].
pub const FRAME_BUFFER_RING_LEN: usize = 2;

/// Read-only residency and frame telemetry snapshot exposed by [`MetalSceneRenderer`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetalRendererStats {
    pub text_atlas_entries: usize,
    pub text_atlas_resets: u64,
    pub color_text_atlas_entries: usize,
    pub text_atlas_evictions: u64,
    pub color_text_atlas_evictions: u64,
    pub atlas_wait_stalls: u64,
    pub frame_buffer_allocations: u64,
    pub sprite_atlas_entries: usize,
    pub sprite_atlas_resets: u64,
    pub dedicated_sprite_entries: usize,
    pub dedicated_sprite_bytes: usize,
    pub dedicated_sprite_evictions: u64,
    pub total_gpu_atlas_bytes: usize,
    pub purge_rebuilds: u64,
    pub last_draw_calls: usize,
    pub last_gpu_ms: Option<f32>,
}

/// GPU frame timing metrics returned by [`MetalSceneRenderer::render_to_offscreen_texture`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OffscreenGpuTimings {
    pub encode_submit_us: u64,
    pub gpu_wait_us: u64,
    pub gpu_hardware_ms: Option<f32>,
    pub draw_calls: usize,
}

#[cfg(target_os = "macos")]
mod macos_gpu {
    use std::collections::{HashMap, VecDeque};
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::ptr::NonNull;
    use std::sync::{Arc, Weak};
    use std::time::Instant;

    use crate::raster::{
        font_family_style_hash, italic_overhang_px, normalize_terminal_font_family, CoreTextCache,
        GlyphBitmap, ShapedCellGlyph, DEFAULT_TERMINAL_FONT_FAMILY, MAX_PHYS_FONT_SIZE,
    };
    use crate::render_target::{
        compute_cell_decorations, effective_cell_color, iter_cell_grid_clusters, ActivationPolicy,
        CellDecorationParams, CellStrokeRect, ColorRgba, MuxRenderTarget, RenderBackendInfo,
        RenderError, RenderScene, RenderedFrame, SceneGlow, SceneQuad, SceneSprite, SceneText,
        TextAlign, UndercurlGeometry,
    };

    use super::{
        MetalRendererStats, OffscreenGpuTimings, FRAME_BUFFER_RING_LEN,
        MAX_GPU_ATLAS_BUDGET_BYTES,
    };

    /// `MTLPixelFormatR8Unorm` (alpha mask glyph atlas: 2048x2048 = 4 MiB).
    const MTL_PIXEL_FORMAT_R8_UNORM: usize = 10;
    /// `MTLPixelFormatRGBA8Unorm` (pixel-art sprite atlas: 2048x2048 = 16 MiB).
    const MTL_PIXEL_FORMAT_RGBA8_UNORM: usize = 70;
    /// `MTLPixelFormatBGRA8Unorm` (native `CAMetalLayer` presentation format, zero CPU swizzle).
    pub const MTL_PIXEL_FORMAT_BGRA8_UNORM: usize = 80;

    const MTL_TEXTURE_USAGE_SHADER_READ: usize = 0x0001;
    const MTL_TEXTURE_USAGE_RENDER_TARGET: usize = 0x0004;
    const MTL_STORAGE_MODE_SHARED: usize = 0;
    const MTL_RESOURCE_STORAGE_MODE_SHARED: usize = 0;
    const MTL_LOAD_ACTION_CLEAR: usize = 2;
    const MTL_STORE_ACTION_STORE: usize = 1;
    const MTL_PRIMITIVE_TYPE_TRIANGLE: usize = 3;
    const MTL_COMMAND_BUFFER_STATUS_COMPLETED: usize = 4;
    const MTL_COMMAND_BUFFER_STATUS_ERROR: usize = 5;
    const MTL_BLEND_OPERATION_ADD: usize = 0;
    const MTL_BLEND_FACTOR_ONE: usize = 1;
    const MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA: usize = 5;
    const MTL_SAMPLER_FILTER_NEAREST: usize = 0;
    const MTL_SAMPLER_ADDRESS_CLAMP_TO_EDGE: usize = 0;
    const MTL_PURGEABLE_STATE_KEEP_CURRENT: usize = 1;
    const MTL_PURGEABLE_STATE_NON_VOLATILE: usize = 2;
    const MTL_PURGEABLE_STATE_VOLATILE: usize = 3;
    const MTL_PURGEABLE_STATE_EMPTY: usize = 4;

    /// Square dimension for the `R8Unorm` glyph atlas (2048x2048 = 4 MiB).
    const ATLAS_DIM: u32 = 2048;
    /// Square dimension for the `BGRA8Unorm` color-glyph shelf atlas (1024x1024 = 4 MiB).
    const COLOR_ATLAS_DIM: u32 = 1024;
    /// Square dimension for the `RGBA8Unorm` pixel-art sprite shelf atlas (1024x1024 = 4 MiB).
    const SPRITE_ATLAS_DIM: u32 = 1024;
    /// Gutter pixels between packed shelf tiles to prevent edge bleed.
    const ATLAS_GUTTER: u32 = 1;
    /// Maximum cached monochrome glyph entries before non-blocking shelf-LRU eviction.
    const MAX_TEXT_ATLAS_ENTRIES: usize = 2048;
    /// Maximum cached color emoji entries before non-blocking shelf-LRU eviction.
    const MAX_COLOR_ATLAS_ENTRIES: usize = 512;
    /// Maximum cached sprite entries in the shelf atlas before non-blocking generation rotation.
    const MAX_SPRITE_ATLAS_ENTRIES: usize = 1024;
    /// Sprites larger than this threshold use the bounded dedicated `MTLTexture` LRU instead of the shelf atlas.
    const MAX_SHELF_SPRITE_DIM: u32 = 512;
    /// Fixed GPU residency of the three persistent shelf atlases (`4 MiB` mono + `4 MiB` color + `4 MiB` sprite = `12 MiB`).
    const FIXED_GPU_ATLAS_BYTES: usize = (ATLAS_DIM as usize) * (ATLAS_DIM as usize)
        + (COLOR_ATLAS_DIM as usize) * (COLOR_ATLAS_DIM as usize) * 4
        + (SPRITE_ATLAS_DIM as usize) * (SPRITE_ATLAS_DIM as usize) * 4;
    /// Byte ceiling for dedicated `MTLTexture` LRU entries (`20 MiB` >= `16 MiB` max Kitty/pack RGBA sheet)
    /// so total GPU cache strictly obeys the `32 MiB` GPU budget.
    const MAX_DEDICATED_SPRITE_BYTES: usize = MAX_GPU_ATLAS_BUDGET_BYTES - FIXED_GPU_ATLAS_BYTES;
    /// Bounded LRU entry capacity for oversized dedicated sprite/Kitty textures.
    const MAX_DEDICATED_SPRITE_TEXTURES: usize = 32;
    /// Maximum in-flight command buffers retained for non-blocking `GPUStartTime`/`GPUEndTime` readback.
    const MAX_PENDING_CMD_BUFS: usize = 4;
    /// Initial capacity per ring buffer slot (256 KiB covers typical 2880x1800 scenes without growth).
    const INITIAL_FRAME_BUF_BYTES: usize = 256 * 1024;
    /// Metal buffer offset alignment (256 bytes satisfies both Apple Silicon and Intel `constant`/`device` rules).
    const BUFFER_OFFSET_ALIGN: usize = 256;

    const SCENE_MSL_SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct FrameUniforms {
    float2 viewport_size;
    float2 inv_viewport;
};

struct GlowInstance {
    float4 center_rad;
    float4 inner_color;
    float4 mid_color;
    float4 outer_color;
};

struct QuadInstance {
    float4 bounds;
    float4 rect;
    float4 geom;
    float4 shadow;
    float4 shadow_extra;
    float4 fill_color;
    float4 border_color;
    float4 outer_outline_color;
    float4 bevel_tl_color;
    float4 bevel_br_color;
    float4 soft_shadow_color;
};

struct SpriteInstance {
    float4 dst_rect;
    float4 uv_rect;
    float4 uv_clamp;
    float4 tint;
};

struct TextInstance {
    float4 dst_rect;
    float4 uv_rect;
    float4 color;
};

struct UndercurlInstance {
    float4 dst_rect;
    float4 wave;
    float4 params;
    float4 color;
};

constant float2 UNIT_QUAD[6] = {
    float2(0.0, 0.0),
    float2(1.0, 0.0),
    float2(0.0, 1.0),
    float2(1.0, 0.0),
    float2(1.0, 1.0),
    float2(0.0, 1.0)
};

inline float4 px_to_clip(float2 px, constant FrameUniforms& u) {
    return float4(px.x * u.inv_viewport.x - 1.0, 1.0 - px.y * u.inv_viewport.y, 0.0, 1.0);
}

inline float4 over_straight(float4 dst_pm, float4 src) {
    if (src.a <= 0.0) {
        return dst_pm;
    }
    float a = clamp(src.a, 0.0, 1.0);
    float4 src_pm = float4(src.rgb * a, a);
    return src_pm + dst_pm * (1.0 - a);
}

inline float sd_rounded_box(float2 p, float2 half_size, float r) {
    float rr = min(r, min(half_size.x, half_size.y));
    float2 q = abs(p) - (half_size - float2(rr));
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - rr;
}

// --- 1. Analytical Radial Glow ---

struct GlowOut {
    float4 position [[position]];
    float4 center_rad [[flat]];
    float4 inner_color [[flat]];
    float4 mid_color [[flat]];
    float4 outer_color [[flat]];
};

vertex GlowOut glow_vert(
    constant FrameUniforms& u [[buffer(0)]],
    const device GlowInstance* instances [[buffer(1)]],
    uint vid [[vertex_id]],
    uint iid [[instance_id]]
) {
    GlowInstance inst = instances[iid];
    float2 c = inst.center_rad.xy;
    float rad = inst.center_rad.z;
    float2 corner = UNIT_QUAD[vid];
    float2 px = mix(c - float2(rad), c + float2(rad), corner);
    GlowOut out;
    out.position = px_to_clip(px, u);
    out.center_rad = inst.center_rad;
    out.inner_color = inst.inner_color;
    out.mid_color = inst.mid_color;
    out.outer_color = inst.outer_color;
    return out;
}

fragment float4 glow_frag(GlowOut in [[stage_in]]) {
    float rad = in.center_rad.z;
    if (rad <= 0.0) {
        discard_fragment();
    }
    float dist = length(in.position.xy - in.center_rad.xy);
    if (dist >= rad) {
        discard_fragment();
    }
    float t = clamp(dist / rad, 0.0, 1.0);
    float4 col = (t < 0.5)
        ? mix(in.inner_color, in.mid_color, t * 2.0)
        : mix(in.mid_color, in.outer_color, (t - 0.5) * 2.0);
    if (col.a <= 0.0001) {
        discard_fragment();
    }
    return float4(col.rgb * col.a, col.a);
}

// --- 2. Analytical SDF Quad (rounded corners, border, outline, bevels, hard+soft shadows) ---

struct QuadOut {
    float4 position [[position]];
    uint instance_idx [[flat]];
};

vertex QuadOut quad_vert(
    constant FrameUniforms& u [[buffer(0)]],
    const device QuadInstance* instances [[buffer(1)]],
    uint vid [[vertex_id]],
    uint iid [[instance_id]]
) {
    QuadInstance inst = instances[iid];
    float2 px = mix(inst.bounds.xy, inst.bounds.zw, UNIT_QUAD[vid]);
    QuadOut out;
    out.position = px_to_clip(px, u);
    out.instance_idx = iid;
    return out;
}

fragment float4 quad_frag(
    QuadOut in [[stage_in]],
    const device QuadInstance* instances [[buffer(1)]]
) {
    QuadInstance inst = instances[in.instance_idx];
    float2 p = in.position.xy;
    float qx0 = inst.rect.x;
    float qy0 = inst.rect.y;
    float qx1 = inst.rect.z;
    float qy1 = inst.rect.w;
    float2 center = 0.5 * (inst.rect.xy + inst.rect.zw);
    float2 half_size = 0.5 * (inst.rect.zw - inst.rect.xy);

    float r = min(inst.geom.x, min(half_size.x, half_size.y));
    float bw = inst.geom.y;
    float ow = inst.geom.z;
    float bevel_px = inst.geom.w;

    float sdx = inst.shadow.x;
    float sdy = inst.shadow.y;
    float hard_alpha = inst.shadow.z;
    float soft_blur = inst.shadow.w;
    float soft_y_off = inst.shadow_extra.x;

    bool inside_rect = (p.x >= qx0 && p.x < qx1 && p.y >= qy0 && p.y < qy1);
    bool opaque_square = (inst.fill_color.a >= 0.999 && r <= 0.0);

    float4 acc = float4(0.0);

    // 1. Soft diffused drop shadow
    if (soft_blur > 0.0 && inst.soft_shadow_color.a > 0.0 && !(opaque_square && inside_rect)) {
        float2 scenter = center + float2(0.0, soft_y_off);
        float d_soft = sd_rounded_box(p - scenter, half_size, r);
        float max_pad = max(soft_blur * 0.55, 1.0);
        if (d_soft < max_pad) {
            float t = clamp(d_soft / max_pad, 0.0, 1.0);
            float one_minus = 1.0 - t;
            float falloff = one_minus * one_minus * (1.0 - 0.35 * t);
            float a = inst.soft_shadow_color.a * 0.52 * falloff;
            acc = over_straight(acc, float4(inst.soft_shadow_color.rgb, a));
        }
    }

    // 2. Hard pixel offset shadow
    if (hard_alpha > 0.0 && (sdx != 0.0 || sdy != 0.0) && !(opaque_square && inside_rect)) {
        if (p.x >= qx0 + sdx && p.x < qx1 + sdx && p.y >= qy0 + sdy && p.y < qy1 + sdy) {
            acc = over_straight(acc, float4(0.0, 0.0, 0.0, hard_alpha));
        }
    }

    // 3. Outer outline
    if (ow > 0.0 && inst.outer_outline_color.a > 0.0 && !inside_rect) {
        if (p.x >= qx0 - ow && p.x < qx1 + ow && p.y >= qy0 - ow && p.y < qy1 + ow) {
            acc = over_straight(acc, inst.outer_outline_color);
        }
    }

    // 4. Fill
    float outer_cov = 0.0;
    if (r > 0.0) {
        float d_out = sd_rounded_box(p - center, half_size, r);
        outer_cov = clamp(0.5 - d_out, 0.0, 1.0);
        if (inst.fill_color.a > 0.0 && outer_cov > 0.0) {
            acc = over_straight(acc, float4(inst.fill_color.rgb, inst.fill_color.a * outer_cov));
        }
    } else if (inst.fill_color.a > 0.0 && inside_rect) {
        acc = over_straight(acc, inst.fill_color);
    }

    // 5. Border
    if (bw > 0.0 && inst.border_color.a > 0.0) {
        if (r > 0.0) {
            float2 inner_hs = half_size - float2(bw);
            float inner_cov = (inner_hs.x > 0.0 && inner_hs.y > 0.0)
                ? clamp(0.5 - sd_rounded_box(p - center, inner_hs, max(r - bw, 0.0)), 0.0, 1.0)
                : 0.0;
            float b_cov = clamp(outer_cov - inner_cov, 0.0, 1.0);
            if (b_cov > 0.0) {
                acc = over_straight(acc, float4(inst.border_color.rgb, inst.border_color.a * b_cov));
            }
        } else if (inside_rect && (p.x < qx0 + bw || p.x >= qx1 - bw || p.y < qy0 + bw || p.y >= qy1 - bw)) {
            acc = over_straight(acc, inst.border_color);
        }
    }

    // 6. Inset top-left and bottom-right bevel strips
    if (bevel_px > 0.0 && (inst.bevel_tl_color.a > 0.0 || inst.bevel_br_color.a > 0.0)) {
        float ix0 = qx0 + bw;
        float iy0 = qy0 + bw;
        float ix1 = qx1 - bw;
        float iy1 = qy1 - bw;
        if (ix1 > ix0 && iy1 > iy0 && p.x >= ix0 && p.x < ix1 && p.y >= iy0 && p.y < iy1) {
            float bx = min(bevel_px, floor((ix1 - ix0) * 0.5));
            float by = min(bevel_px, floor((iy1 - iy0) * 0.5));
            if (bx > 0.0 && by > 0.0) {
                if (inst.bevel_tl_color.a > 0.0 && (p.y < iy0 + by || p.x < ix0 + bx)) {
                    acc = over_straight(acc, inst.bevel_tl_color);
                }
                if (inst.bevel_br_color.a > 0.0 && (p.y >= iy1 - by || p.x >= ix1 - bx)) {
                    acc = over_straight(acc, inst.bevel_br_color);
                }
            }
        }
    }

    if (acc.a <= 0.0001) {
        discard_fragment();
    }
    return acc;
}

// --- 3. Nearest-Neighbor Pixel-Art Sprite ---

struct SpriteOut {
    float4 position [[position]];
    float2 uv;
    float4 uv_clamp [[flat]];
    float4 tint [[flat]];
};

vertex SpriteOut sprite_vert(
    constant FrameUniforms& u [[buffer(0)]],
    const device SpriteInstance* instances [[buffer(1)]],
    uint vid [[vertex_id]],
    uint iid [[instance_id]]
) {
    SpriteInstance inst = instances[iid];
    float2 corner = UNIT_QUAD[vid];
    float2 px = mix(inst.dst_rect.xy, inst.dst_rect.zw, corner);
    SpriteOut out;
    out.position = px_to_clip(px, u);
    out.uv = mix(inst.uv_rect.xy, inst.uv_rect.zw, corner);
    out.uv_clamp = inst.uv_clamp;
    out.tint = inst.tint;
    return out;
}

fragment float4 sprite_frag(
    SpriteOut in [[stage_in]],
    texture2d<float> sprite_tex [[texture(0)]],
    sampler nearest_sampler [[sampler(0)]]
) {
    float2 uv = clamp(in.uv, in.uv_clamp.xy, in.uv_clamp.zw);
    float4 texel = sprite_tex.sample(nearest_sampler, uv);
    float4 tinted = texel * in.tint;
    if (tinted.a <= 0.0001) {
        discard_fragment();
    }
    return float4(tinted.rgb * tinted.a, tinted.a);
}

// --- 4. CoreText R8Unorm Alpha-Mask Glyph Run ---

struct TextOut {
    float4 position [[position]];
    float2 uv;
    float4 color [[flat]];
};

vertex TextOut text_vert(
    constant FrameUniforms& u [[buffer(0)]],
    const device TextInstance* instances [[buffer(1)]],
    uint vid [[vertex_id]],
    uint iid [[instance_id]]
) {
    TextInstance inst = instances[iid];
    float2 corner = UNIT_QUAD[vid];
    float2 px = mix(inst.dst_rect.xy, inst.dst_rect.zw, corner);
    TextOut out;
    out.position = px_to_clip(px, u);
    out.uv = mix(inst.uv_rect.xy, inst.uv_rect.zw, corner);
    out.color = inst.color;
    return out;
}

fragment float4 text_frag(
    TextOut in [[stage_in]],
    texture2d<float> text_atlas [[texture(0)]],
    sampler nearest_sampler [[sampler(0)]]
) {
    float mask = clamp(text_atlas.sample(nearest_sampler, in.uv).r, 0.0, 1.0);
    if (mask <= 0.0001) {
        discard_fragment();
    }
    float corrected = mask;
    if (mask < 0.9999) {
        const float inv_gamma = 1.0 / 1.8;
        float a_light_fg = pow(mask, inv_gamma);
        float a_dark_fg = 1.0 - pow(1.0 - mask, inv_gamma);
        float lum = clamp(dot(in.color.rgb, float3(0.2126, 0.7152, 0.0722)), 0.0, 1.0);
        corrected = mix(a_dark_fg, a_light_fg, lum);
    }
    float a = in.color.a * corrected;
    if (a <= 0.0001) {
        discard_fragment();
    }
    return float4(in.color.rgb * a, a);
}

// --- 5. CoreText BGRA8Unorm Color Emoji Glyph Run ---

fragment float4 color_text_frag(
    TextOut in [[stage_in]],
    texture2d<float> color_atlas [[texture(0)]],
    sampler nearest_sampler [[sampler(0)]]
) {
    float4 texel = color_atlas.sample(nearest_sampler, in.uv);
    float4 out = texel * in.color.a;
    if (out.a <= 0.0001) {
        discard_fragment();
    }
    return out;
}

// --- 6. Analytical Anti-Aliased Sine-Wave Undercurl ---

struct UndercurlOut {
    float4 position [[position]];
    float4 wave [[flat]];
    float4 params [[flat]];
    float4 color [[flat]];
};

vertex UndercurlOut undercurl_vert(
    constant FrameUniforms& u [[buffer(0)]],
    const device UndercurlInstance* instances [[buffer(1)]],
    uint vid [[vertex_id]],
    uint iid [[instance_id]]
) {
    UndercurlInstance inst = instances[iid];
    float2 px = mix(inst.dst_rect.xy, inst.dst_rect.zw, UNIT_QUAD[vid]);
    UndercurlOut out;
    out.position = px_to_clip(px, u);
    out.wave = inst.wave;
    out.params = inst.params;
    out.color = inst.color;
    return out;
}

fragment float4 undercurl_frag(UndercurlOut in [[stage_in]]) {
    float2 p = in.position.xy;
    float k = in.wave.z;
    float phase = (p.x - in.wave.x) * k;
    float wave_y = in.wave.y + in.wave.w * sin(phase);
    float slope = in.wave.w * k * cos(phase);
    float dist = abs(p.y - wave_y) / sqrt(1.0 + slope * slope);
    float cov = clamp(in.params.x + 0.5 - dist, 0.0, 1.0);
    float a = in.color.a * cov;
    if (a <= 0.0001) {
        discard_fragment();
    }
    return float4(in.color.rgb * a, a);
}
"#;

    #[repr(C, align(16))]
    #[derive(Debug, Clone, Copy)]
    pub(super) struct FrameUniforms {
        viewport_size: [f32; 2],
        inv_viewport: [f32; 2],
    }

    #[repr(C, align(16))]
    #[derive(Debug, Clone, Copy)]
    pub(super) struct GlowInstance {
        center_rad: [f32; 4],
        inner_color: [f32; 4],
        mid_color: [f32; 4],
        outer_color: [f32; 4],
    }

    #[repr(C, align(16))]
    #[derive(Debug, Clone, Copy)]
    pub(super) struct QuadInstance {
        bounds: [f32; 4],
        rect: [f32; 4],
        geom: [f32; 4],
        shadow: [f32; 4],
        shadow_extra: [f32; 4],
        fill_color: [f32; 4],
        border_color: [f32; 4],
        outer_outline_color: [f32; 4],
        bevel_tl_color: [f32; 4],
        bevel_br_color: [f32; 4],
        soft_shadow_color: [f32; 4],
    }

    #[repr(C, align(16))]
    #[derive(Debug, Clone, Copy)]
    pub(super) struct SpriteInstance {
        dst_rect: [f32; 4],
        uv_rect: [f32; 4],
        uv_clamp: [f32; 4],
        tint: [f32; 4],
    }

    #[repr(C, align(16))]
    #[derive(Debug, Clone, Copy)]
    pub(super) struct TextInstance {
        dst_rect: [f32; 4],
        uv_rect: [f32; 4],
        color: [f32; 4],
    }

    #[repr(C, align(16))]
    #[derive(Debug, Clone, Copy)]
    pub(super) struct UndercurlInstance {
        dst_rect: [f32; 4],
        wave: [f32; 4],
        params: [f32; 4],
        color: [f32; 4],
    }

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
        fn objc_retain(obj: NonNull<c_void>) -> Option<NonNull<c_void>>;
        fn objc_release(obj: NonNull<c_void>);
        fn objc_getClass(name: *const c_char) -> Option<NonNull<c_void>>;
        fn sel_registerName(name: *const c_char) -> Option<NonNull<c_void>>;
        fn objc_msgSend();
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "QuartzCore", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "Metal", kind = "framework")]
    unsafe extern "C" {
        fn MTLCreateSystemDefaultDevice() -> Option<NonNull<c_void>>;
    }

    macro_rules! msg_send {
        ($target:expr, $sel:expr $(, ($arg:expr, $arg_ty:ty))* => $ret:ty) => {{
            let f: unsafe extern "C" fn(
                NonNull<c_void>,
                NonNull<c_void>
                $(, $arg_ty)*
            ) -> $ret = std::mem::transmute(objc_msgSend as *const c_void);
            f($target, $sel $(, $arg)*)
        }};
    }

    struct AutoreleasePool {
        token: Option<NonNull<c_void>>,
    }

    impl AutoreleasePool {
        fn push() -> Self {
            // SAFETY: Paired with `objc_autoreleasePoolPop` on drop in LIFO order.
            Self {
                token: unsafe { objc_autoreleasePoolPush() },
            }
        }
    }

    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            if let Some(token) = self.token.take() {
                // SAFETY: `token` came from `objc_autoreleasePoolPush` on this thread.
                unsafe { objc_autoreleasePoolPop(token) };
            }
        }
    }

    struct OwnedObjc {
        ptr: NonNull<c_void>,
    }

    impl OwnedObjc {
        const fn from_owned(ptr: NonNull<c_void>) -> Self {
            Self { ptr }
        }

        fn retain(ptr: NonNull<c_void>) -> Option<Self> {
            // SAFETY: Valid ObjC object pointer; increments retain count by +1.
            unsafe { objc_retain(ptr) }.map(Self::from_owned)
        }

        const fn as_non_null(&self) -> NonNull<c_void> {
            self.ptr
        }
    }

    impl Drop for OwnedObjc {
        fn drop(&mut self) {
            // SAFETY: Releases owned +1 ObjC object once.
            unsafe { objc_release(self.ptr) };
        }
    }

    // SAFETY: Metal devices, command queues, pipelines, textures, samplers, and command buffers
    // are documented by Apple as thread-safe to move across threads.
    unsafe impl Send for OwnedObjc {}

    /// RAII guard guaranteeing `-[MTLRenderCommandEncoder endEncoding]` runs even on early error.
    struct RenderEncoderGuard {
        encoder: NonNull<c_void>,
        sel_end: NonNull<c_void>,
        ended: bool,
    }

    impl RenderEncoderGuard {
        const fn new(encoder: NonNull<c_void>, sel_end: NonNull<c_void>) -> Self {
            Self {
                encoder,
                sel_end,
                ended: false,
            }
        }

        const fn as_non_null(&self) -> NonNull<c_void> {
            self.encoder
        }

        fn finish(mut self) {
            // SAFETY: Ends encoding exactly once while encoder is active.
            unsafe { msg_send!(self.encoder, self.sel_end => ()) };
            self.ended = true;
        }
    }

    impl Drop for RenderEncoderGuard {
        fn drop(&mut self) {
            if !self.ended {
                // SAFETY: Guarantees Metal never deallocates an active un-ended command encoder.
                unsafe { msg_send!(self.encoder, self.sel_end => ()) };
                self.ended = true;
            }
        }
    }

    fn get_class(name: &CStr) -> Result<NonNull<c_void>, RenderError> {
        // SAFETY: Valid NUL-terminated C string.
        unsafe { objc_getClass(name.as_ptr()) }.ok_or_else(|| {
            RenderError::MetalUnavailable(format!(
                "Objective-C class '{}' not found",
                name.to_string_lossy()
            ))
        })
    }

    fn get_sel(name: &CStr) -> Result<NonNull<c_void>, RenderError> {
        // SAFETY: Valid NUL-terminated C string.
        unsafe { sel_registerName(name.as_ptr()) }.ok_or_else(|| {
            RenderError::MetalUnavailable(format!(
                "Objective-C selector '{}' registration failed",
                name.to_string_lossy()
            ))
        })
    }

    fn nsstring_to_rust(ns_str: NonNull<c_void>) -> Result<String, RenderError> {
        let sel_utf8 = get_sel(c"UTF8String")?;
        // SAFETY: `ns_str` is a valid `NSString*`.
        let c_ptr = unsafe { msg_send!(ns_str, sel_utf8 => *const c_char) };
        if c_ptr.is_null() {
            return Ok(String::new());
        }
        // SAFETY: `UTF8String` returns NUL-terminated UTF-8 alive for the autorelease pool.
        Ok(unsafe { CStr::from_ptr(c_ptr) }
            .to_string_lossy()
            .into_owned())
    }

    fn rust_to_nsstring(text: &str) -> Result<NonNull<c_void>, RenderError> {
        let c_text = CString::new(text).map_err(|_| {
            RenderError::ShaderCompilation("string contains interior NUL byte".into())
        })?;
        let cls = get_class(c"NSString")?;
        let sel = get_sel(c"stringWithUTF8String:")?;
        // SAFETY: `cls` is `NSString`, `c_text` is valid NUL-terminated UTF-8.
        unsafe { msg_send!(cls, sel, (c_text.as_ptr(), *const c_char) => Option<NonNull<c_void>>) }
            .ok_or_else(|| {
                RenderError::MetalUnavailable("NSString stringWithUTF8String: returned nil".into())
            })
    }

    fn describe_nserror(err: Option<NonNull<c_void>>) -> String {
        let Some(err_ptr) = err else {
            return "unknown Metal error".to_owned();
        };
        let Ok(sel_desc) = get_sel(c"localizedDescription") else {
            return "unknown Metal error".to_owned();
        };
        // SAFETY: `err_ptr` is an `NSError*` returned by Metal.
        let desc = unsafe { msg_send!(err_ptr, sel_desc => Option<NonNull<c_void>>) };
        desc.and_then(|ns| nsstring_to_rust(ns).ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown Metal error".to_owned())
    }

    /// Cached ObjC classes and selectors resolved once at renderer initialization so hot frames
    /// perform zero `objc_getClass` / `sel_registerName` lookups.
    struct MetalSelectors {
        pass_desc_cls: NonNull<c_void>,
        sel_pass_desc: NonNull<c_void>,
        sel_color_atts: NonNull<c_void>,
        sel_subscript: NonNull<c_void>,
        sel_set_tex: NonNull<c_void>,
        sel_set_load: NonNull<c_void>,
        sel_set_store: NonNull<c_void>,
        sel_set_clear: NonNull<c_void>,
        sel_cmd_buf: NonNull<c_void>,
        sel_blit_encoder: NonNull<c_void>,
        sel_copy_buf_to_tex: NonNull<c_void>,
        sel_encoder: NonNull<c_void>,
        sel_set_viewport: NonNull<c_void>,
        sel_set_pso: NonNull<c_void>,
        sel_set_vbuf: NonNull<c_void>,
        sel_set_fbuf: NonNull<c_void>,
        sel_set_ftex: NonNull<c_void>,
        sel_set_fsamp: NonNull<c_void>,
        sel_draw_instanced: NonNull<c_void>,
        sel_end: NonNull<c_void>,
        sel_present: NonNull<c_void>,
        sel_commit: NonNull<c_void>,
        sel_wait_scheduled: NonNull<c_void>,
        sel_wait: NonNull<c_void>,
        sel_status: NonNull<c_void>,
        sel_error: NonNull<c_void>,
        sel_gpu_start: NonNull<c_void>,
        sel_gpu_end: NonNull<c_void>,
        sel_next_drawable: NonNull<c_void>,
        sel_drawable_texture: NonNull<c_void>,
        sel_drawable_present: NonNull<c_void>,
        sel_new_buf_len: NonNull<c_void>,
        sel_buf_contents: NonNull<c_void>,
        sel_replace_region: NonNull<c_void>,
        sel_get_bytes: NonNull<c_void>,
        sel_set_purgeable_state: NonNull<c_void>,
    }

    // SAFETY: Objective-C Class and SEL pointers are immutable process-global runtime identifiers.
    unsafe impl Send for MetalSelectors {}

    impl MetalSelectors {
        fn resolve() -> Result<Self, RenderError> {
            Ok(Self {
                pass_desc_cls: get_class(c"MTLRenderPassDescriptor")?,
                sel_pass_desc: get_sel(c"renderPassDescriptor")?,
                sel_color_atts: get_sel(c"colorAttachments")?,
                sel_subscript: get_sel(c"objectAtIndexedSubscript:")?,
                sel_set_tex: get_sel(c"setTexture:")?,
                sel_set_load: get_sel(c"setLoadAction:")?,
                sel_set_store: get_sel(c"setStoreAction:")?,
                sel_set_clear: get_sel(c"setClearColor:")?,
                sel_cmd_buf: get_sel(c"commandBuffer")?,
                sel_blit_encoder: get_sel(c"blitCommandEncoder")?,
                sel_copy_buf_to_tex: get_sel(
                    c"copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                )?,
                sel_encoder: get_sel(c"renderCommandEncoderWithDescriptor:")?,
                sel_set_viewport: get_sel(c"setViewport:")?,
                sel_set_pso: get_sel(c"setRenderPipelineState:")?,
                sel_set_vbuf: get_sel(c"setVertexBuffer:offset:atIndex:")?,
                sel_set_fbuf: get_sel(c"setFragmentBuffer:offset:atIndex:")?,
                sel_set_ftex: get_sel(c"setFragmentTexture:atIndex:")?,
                sel_set_fsamp: get_sel(c"setFragmentSamplerState:atIndex:")?,
                sel_draw_instanced: get_sel(
                    c"drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:",
                )?,
                sel_end: get_sel(c"endEncoding")?,
                sel_present: get_sel(c"presentDrawable:")?,
                sel_commit: get_sel(c"commit")?,
                sel_wait_scheduled: get_sel(c"waitUntilScheduled")?,
                sel_wait: get_sel(c"waitUntilCompleted")?,
                sel_status: get_sel(c"status")?,
                sel_error: get_sel(c"error")?,
                sel_gpu_start: get_sel(c"GPUStartTime")?,
                sel_gpu_end: get_sel(c"GPUEndTime")?,
                sel_next_drawable: get_sel(c"nextDrawable")?,
                sel_drawable_texture: get_sel(c"texture")?,
                sel_drawable_present: get_sel(c"present")?,
                sel_new_buf_len: get_sel(c"newBufferWithLength:options:")?,
                sel_buf_contents: get_sel(c"contents")?,
                sel_replace_region: get_sel(c"replaceRegion:mipmapLevel:withBytes:bytesPerRow:")?,
                sel_get_bytes: get_sel(c"getBytes:bytesPerRow:fromRegion:mipmapLevel:")?,
                sel_set_purgeable_state: get_sel(c"setPurgeableState:")?,
            })
        }
    }

    fn set_resource_purgeable_state(
        resource: NonNull<c_void>,
        sel_set_purgeable_state: NonNull<c_void>,
        state: usize,
    ) -> usize {
        // SAFETY: Valid retained `id<MTLResource>` and `setPurgeableState:` selector.
        unsafe { msg_send!(resource, sel_set_purgeable_state, (state, usize) => usize) }
    }

    /// Bounded 2D shelf atlas allocator with 1px gutters.
    #[derive(Debug, Clone)]
    struct ShelfPacker {
        width: u32,
        height: u32,
        gutter: u32,
        cursor_x: u32,
        cursor_y: u32,
        shelf_height: u32,
    }

    impl ShelfPacker {
        const fn new(width: u32, height: u32, gutter: u32) -> Self {
            Self {
                width,
                height,
                gutter,
                cursor_x: 0,
                cursor_y: 0,
                shelf_height: 0,
            }
        }

        fn allocate(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
            if w == 0 || h == 0 || w > self.width || h > self.height {
                return None;
            }
            if self.cursor_x.saturating_add(w) > self.width {
                self.cursor_y = self
                    .cursor_y
                    .saturating_add(self.shelf_height)
                    .saturating_add(self.gutter);
                self.cursor_x = 0;
                self.shelf_height = 0;
            }
            if self.cursor_y.saturating_add(h) > self.height {
                return None;
            }
            let pos = (self.cursor_x, self.cursor_y);
            self.cursor_x = self.cursor_x.saturating_add(w).saturating_add(self.gutter);
            if h > self.shelf_height {
                self.shelf_height = h;
            }
            Some(pos)
        }

        fn reset(&mut self) {
            self.cursor_x = 0;
            self.cursor_y = 0;
            self.shelf_height = 0;
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct TextMaskStyleKey {
        family_hash: u64,
        phys_size_tenths: u32,
        bold: bool,
        italic: bool,
    }

    #[derive(Debug, Clone, Copy)]
    struct CachedGlyphTile {
        atlas_x: u32,
        atlas_y: u32,
        width: u32,
        height: u32,
        pad_x: i32,
        baseline_from_top: i32,
        line_width: f64,
        is_color: bool,
        atlas_dim: u32,
        shelf_idx: usize,
    }

    /// Reserved solid `255` alpha patch size at `(0, 0)` in `TextGlyphAtlas` for underline/strikethrough.
    const SOLID_PATCH_DIM: u32 = 2;
    /// Maximum cached zero-area glyph metrics (spaces / control chars) outside GPU shelf storage.
    const MAX_EMPTY_GLYPH_ENTRIES: usize = 512;

    struct PendingTextureUpload {
        texture: OwnedObjc,
        rect: TextureUploadRect,
        src_offset: usize,
        bytes_per_row: usize,
    }

    /// Staged GPU texture uploads flushed via `MTLBlitCommandEncoder` on the frame's `MTLCommandBuffer`
    /// so writes into shared atlases are strictly GPU-queue-serialized with zero `waitUntilCompleted`.
    struct PendingUploadQueue {
        bytes: Vec<u8>,
        ops: Vec<PendingTextureUpload>,
    }

    impl PendingUploadQueue {
        fn new() -> Self {
            Self {
                bytes: Vec::with_capacity(64 * 1024),
                ops: Vec::with_capacity(64),
            }
        }

        fn push(
            &mut self,
            texture: NonNull<c_void>,
            rect: TextureUploadRect,
            src_bytes: &[u8],
            src_bytes_per_row: usize,
            bytes_per_pixel: usize,
        ) {
            if rect.width == 0 || rect.height == 0 || src_bytes.is_empty() {
                return;
            }
            let Some(retained) = OwnedObjc::retain(texture) else {
                return;
            };
            let dst_bpr = (rect.width as usize).saturating_mul(bytes_per_pixel);
            let src_offset = align_vec(&mut self.bytes, 16);
            if src_bytes_per_row == dst_bpr {
                let total = dst_bpr.saturating_mul(rect.height as usize);
                if let Some(slice) = src_bytes.get(..total) {
                    self.bytes.extend_from_slice(slice);
                } else {
                    return;
                }
            } else {
                for row in 0..(rect.height as usize) {
                    let row_start = row.saturating_mul(src_bytes_per_row);
                    let row_end = row_start.saturating_add(dst_bpr);
                    if let Some(slice) = src_bytes.get(row_start..row_end) {
                        self.bytes.extend_from_slice(slice);
                    } else {
                        return;
                    }
                }
            }
            self.ops.push(PendingTextureUpload {
                texture: retained,
                rect,
                src_offset,
                bytes_per_row: dst_bpr,
            });
        }

        fn clear(&mut self) {
            self.bytes.clear();
            self.ops.clear();
        }

        fn purge(&mut self) {
            self.bytes.clear();
            self.bytes.shrink_to_fit();
            self.ops.clear();
            self.ops.shrink_to_fit();
        }

        fn drop_for_texture(&mut self, texture: NonNull<c_void>) {
            self.ops.retain(|op| op.texture.as_non_null() != texture);
            if self.ops.is_empty() {
                self.bytes.clear();
            }
        }
    }

    fn reclaim_retired_textures(retired: &mut VecDeque<(u64, OwnedObjc)>, completed_frame: u64) {
        while let Some(&(retire_frame, _)) = retired.front() {
            if retire_frame > completed_frame {
                break;
            }
            let _ = retired.pop_front();
        }
    }

    struct LruShelf {
        y: u32,
        height: u32,
        cursor_x: u32,
        last_used_frame: u64,
        keys: Vec<(TextMaskStyleKey, String)>,
    }

    #[derive(Clone, Copy)]
    pub(super) struct ShelfAtlasConfig {
        pub(super) pixel_format: usize,
        pub(super) bytes_per_pixel: usize,
        pub(super) dim: u32,
        pub(super) max_entries: usize,
        pub(super) pin_solid_patch: bool,
        pub(super) is_color: bool,
    }

    #[derive(Clone, Copy)]
    pub(super) struct FrameAtlasContext {
        pub(super) current_frame: u64,
        pub(super) completed_frame: u64,
        pub(super) device: NonNull<c_void>,
        pub(super) sel_replace_region: NonNull<c_void>,
    }

    /// Bounded shelf-LRU GPU atlas with non-blocking generation rotation (zero `waitUntilCompleted`).
    pub(super) struct ShelfLruBacking {
        cfg: ShelfAtlasConfig,
        texture: OwnedObjc,
        shelves: Vec<LruShelf>,
        next_y: u32,
        entries: HashMap<TextMaskStyleKey, HashMap<String, CachedGlyphTile>>,
        entry_count: usize,
        evictions: u64,
        resets: u64,
        retired: VecDeque<(u64, OwnedObjc)>,
    }

    impl ShelfLruBacking {
        pub(super) fn new(
            device: NonNull<c_void>,
            sel_replace_region: NonNull<c_void>,
            cfg: ShelfAtlasConfig,
        ) -> Result<Self, RenderError> {
            let texture = create_2d_texture(
                device,
                cfg.pixel_format,
                cfg.dim,
                cfg.dim,
                MTL_TEXTURE_USAGE_SHADER_READ,
            )?;
            if cfg.pin_solid_patch {
                upload_solid_patch(texture.as_non_null(), sel_replace_region);
            }
            let next_y = Self::reserved_y(cfg);
            Ok(Self {
                cfg,
                texture,
                shelves: Vec::new(),
                next_y,
                entries: HashMap::new(),
                entry_count: 0,
                evictions: 0,
                resets: 0,
                retired: VecDeque::new(),
            })
        }

        const fn reserved_y(cfg: ShelfAtlasConfig) -> u32 {
            if cfg.pin_solid_patch {
                SOLID_PATCH_DIM + ATLAS_GUTTER
            } else {
                0
            }
        }

        pub(super) fn reclaim_retired(&mut self, completed_frame: u64) {
            reclaim_retired_textures(&mut self.retired, completed_frame);
        }

        fn clear_metadata(&mut self) {
            self.entries.clear();
            self.shelves.clear();
            self.entry_count = 0;
            self.next_y = Self::reserved_y(self.cfg);
        }

        fn reset_in_place(&mut self, sel_replace_region: NonNull<c_void>) {
            self.clear_metadata();
            if self.cfg.pin_solid_patch {
                upload_solid_patch(self.texture.as_non_null(), sel_replace_region);
            }
        }

        fn lookup(&mut self, style: TextMaskStyleKey, text: &str, current_frame: u64) -> Option<CachedGlyphTile> {
            let tile = *self.entries.get(&style).and_then(|m| m.get(text))?;
            if let Some(shelf) = self.shelves.get_mut(tile.shelf_idx) {
                shelf.last_used_frame = current_frame;
            }
            Some(tile)
        }

        fn evict_shelf_at(&mut self, shelf_idx: usize) {
            let Some(shelf) = self.shelves.get_mut(shelf_idx) else {
                return;
            };
            let keys = std::mem::take(&mut shelf.keys);
            shelf.cursor_x = 0;
            shelf.last_used_frame = 0;
            for (style_key, text_key) in keys {
                if let Some(bucket) = self.entries.get_mut(&style_key) {
                    if bucket.remove(&text_key).is_some() {
                        self.entry_count = self.entry_count.saturating_sub(1);
                        self.evictions = self.evictions.saturating_add(1);
                    }
                    if bucket.is_empty() {
                        self.entries.remove(&style_key);
                    }
                }
            }
        }

        fn find_coldest_evictable_shelf(
            &self,
            current_frame: u64,
            completed_frame: u64,
            min_height: u32,
        ) -> Option<usize> {
            self.shelves
                .iter()
                .enumerate()
                .filter(|(_, s)| {
                    !s.keys.is_empty()
                        && s.last_used_frame < current_frame
                        && s.last_used_frame <= completed_frame
                        && s.height >= min_height
                })
                .min_by_key(|(_, s)| s.last_used_frame)
                .map(|(idx, _)| idx)
        }

        fn evict_completed_entries_below_cap(&mut self, current_frame: u64, completed_frame: u64) {
            while self.entry_count >= self.cfg.max_entries {
                if let Some(idx) = self.find_coldest_evictable_shelf(current_frame, completed_frame, 0)
                {
                    self.evict_shelf_at(idx);
                } else {
                    break;
                }
            }
        }

        fn open_new_shelf(&mut self, w: u32, h: u32, current_frame: u64) -> Option<(usize, u32, u32)> {
            if w > self.cfg.dim || self.next_y.saturating_add(h) > self.cfg.dim {
                return None;
            }
            let y = self.next_y;
            self.next_y = self.next_y.saturating_add(h).saturating_add(ATLAS_GUTTER);
            let idx = self.shelves.len();
            self.shelves.push(LruShelf {
                y,
                height: h,
                cursor_x: w.saturating_add(ATLAS_GUTTER),
                last_used_frame: current_frame,
                keys: Vec::new(),
            });
            Some((idx, 0, y))
        }

        fn rotate_generation(&mut self, ctx: FrameAtlasContext) -> Result<(), RenderError> {
            let new_tex = create_2d_texture(
                ctx.device,
                self.cfg.pixel_format,
                self.cfg.dim,
                self.cfg.dim,
                MTL_TEXTURE_USAGE_SHADER_READ,
            )?;
            if self.cfg.pin_solid_patch {
                upload_solid_patch(new_tex.as_non_null(), ctx.sel_replace_region);
            }
            let old_tex = std::mem::replace(&mut self.texture, new_tex);
            self.retired.push_back((ctx.current_frame, old_tex));
            self.evictions = self.evictions.saturating_add(self.entry_count as u64);
            self.clear_metadata();
            self.resets = self.resets.saturating_add(1);
            Ok(())
        }

        pub(super) fn allocate_slot(
            &mut self,
            w: u32,
            h: u32,
            ctx: FrameAtlasContext,
        ) -> Result<(usize, u32, u32, bool), RenderError> {
            self.reclaim_retired(ctx.completed_frame);
            self.evict_completed_entries_below_cap(ctx.current_frame, ctx.completed_frame);

            let mut did_rotate = false;
            if self.entry_count >= self.cfg.max_entries {
                // Only rotate if prior-frame in-flight shelves are blocking reclamation;
                // never discard glyphs already emitted in `current_frame`.
                let has_prior_frame_shelves = self
                    .shelves
                    .iter()
                    .any(|s| !s.keys.is_empty() && s.last_used_frame < ctx.current_frame);
                if has_prior_frame_shelves {
                    self.rotate_generation(ctx)?;
                    did_rotate = true;
                }
            }

            // 1. Fit into an existing height-compatible shelf (prevents small glyphs stranding tall evicted shelves).
            let max_fit_h = h.saturating_add(h / 2).max(h.saturating_add(8));
            if let Some((idx, shelf)) = self.shelves.iter_mut().enumerate().find(|(_, s)| {
                s.height >= h && s.height <= max_fit_h && s.cursor_x.saturating_add(w) <= self.cfg.dim
            }) {
                let x = shelf.cursor_x;
                let y = shelf.y;
                shelf.cursor_x = shelf.cursor_x.saturating_add(w).saturating_add(ATLAS_GUTTER);
                shelf.last_used_frame = ctx.current_frame;
                return Ok((idx, x, y, did_rotate));
            }

            // 2. Open a new shelf if vertical space remains.
            if let Some((idx, x, y)) = self.open_new_shelf(w, h, ctx.current_frame) {
                return Ok((idx, x, y, did_rotate));
            }

            // 3. Vertically full: reuse the shortest empty shelf tall enough for `h`, else evict the coldest completed shelf.
            if let Some(idx) = self
                .shelves
                .iter()
                .enumerate()
                .filter(|(_, s)| s.keys.is_empty() && s.height >= h && w <= self.cfg.dim)
                .min_by_key(|(_, s)| s.height)
                .map(|(idx, _)| idx)
            {
                let shelf = &mut self.shelves[idx];
                let y = shelf.y;
                shelf.cursor_x = w.saturating_add(ATLAS_GUTTER);
                shelf.last_used_frame = ctx.current_frame;
                return Ok((idx, 0, y, did_rotate));
            }

            if let Some(idx) =
                self.find_coldest_evictable_shelf(ctx.current_frame, ctx.completed_frame, h)
            {
                self.evict_shelf_at(idx);
                let shelf = &mut self.shelves[idx];
                let y = shelf.y;
                shelf.cursor_x = w.saturating_add(ATLAS_GUTTER);
                shelf.last_used_frame = ctx.current_frame;
                return Ok((idx, 0, y, did_rotate));
            }

            // 4. All tall shelves are still in flight on the GPU: rotate generation non-blockingly.
            self.rotate_generation(ctx)?;
            let (idx, x, y) = self.open_new_shelf(w, h, ctx.current_frame).ok_or_else(|| {
                RenderError::CommandExecution(format!(
                    "glyph tile {w}x{h} exceeds {}x{} atlas",
                    self.cfg.dim, self.cfg.dim
                ))
            })?;
            Ok((idx, x, y, true))
        }

        fn insert_tile(
            &mut self,
            style: TextMaskStyleKey,
            text: &str,
            glyph: &crate::raster::RasterizedGlyphRun,
            bytes: &[u8],
            ctx: FrameAtlasContext,
            uploads: &mut PendingUploadQueue,
        ) -> Result<(CachedGlyphTile, bool), RenderError> {
            let max_h = self.cfg.dim.saturating_sub(Self::reserved_y(self.cfg));
            let upload_w = glyph.width.min(self.cfg.dim);
            let upload_h = glyph.height.min(max_h);
            let (shelf_idx, atlas_x, atlas_y, did_rotate) =
                self.allocate_slot(upload_w, upload_h, ctx)?;

            uploads.push(
                self.texture.as_non_null(),
                TextureUploadRect {
                    x: atlas_x,
                    y: atlas_y,
                    width: upload_w,
                    height: upload_h,
                },
                bytes,
                (glyph.width as usize).saturating_mul(self.cfg.bytes_per_pixel),
                self.cfg.bytes_per_pixel,
            );

            let tile = CachedGlyphTile {
                atlas_x,
                atlas_y,
                width: upload_w,
                height: upload_h,
                pad_x: glyph.pad_x,
                baseline_from_top: glyph.baseline_from_top,
                line_width: glyph.line_width,
                is_color: self.cfg.is_color,
                atlas_dim: self.cfg.dim,
                shelf_idx,
            };
            let owned = text.to_owned();
            if let Some(shelf) = self.shelves.get_mut(shelf_idx) {
                shelf.keys.push((style, owned.clone()));
            }
            self.entries.entry(style).or_default().insert(owned, tile);
            self.entry_count = self.entry_count.saturating_add(1);
            Ok((tile, did_rotate))
        }

        #[cfg(test)]
        pub(super) fn debug_counts(&self) -> (usize, u64, u64, usize, usize) {
            (
                self.entry_count,
                self.evictions,
                self.resets,
                self.retired.len(),
                self.shelves.len(),
            )
        }

        #[cfg(test)]
        pub(super) fn record_test_entry(
            &mut self,
            shelf_idx: usize,
            key: (u32, &str),
            frame: u64,
        ) {
            let style = TextMaskStyleKey {
                family_hash: 0,
                phys_size_tenths: key.0,
                bold: false,
                italic: false,
            };
            let owned = key.1.to_owned();
            if let Some(shelf) = self.shelves.get_mut(shelf_idx) {
                shelf.keys.push((style, owned.clone()));
                shelf.last_used_frame = frame;
            }
            self.entries.entry(style).or_default().insert(
                owned,
                CachedGlyphTile {
                    atlas_x: 0,
                    atlas_y: 0,
                    width: 1,
                    height: 1,
                    pad_x: 0,
                    baseline_from_top: 0,
                    line_width: 1.0,
                    is_color: self.cfg.is_color,
                    atlas_dim: self.cfg.dim,
                    shelf_idx,
                },
            );
            self.entry_count = self.entry_count.saturating_add(1);
        }
    }

    fn upload_solid_patch(texture: NonNull<c_void>, sel_replace_region: NonNull<c_void>) {
        let solid = [255u8; (SOLID_PATCH_DIM * SOLID_PATCH_DIM) as usize];
        upload_texture_region(
            texture,
            sel_replace_region,
            TextureUploadRect {
                x: 0,
                y: 0,
                width: SOLID_PATCH_DIM,
                height: SOLID_PATCH_DIM,
            },
            &solid,
            SOLID_PATCH_DIM as usize,
        );
    }

    struct TextGlyphAtlas {
        mono: ShelfLruBacking,
        color: ShelfLruBacking,
        /// Bounded cache for zero-area glyphs (spaces, control chars) kept outside `mono.entry_count`.
        empty_entries: HashMap<TextMaskStyleKey, HashMap<String, CachedGlyphTile>>,
        empty_count: usize,
        coretext: CoreTextCache,
    }

    impl TextGlyphAtlas {
        fn new(
            device: NonNull<c_void>,
            sel_replace_region: NonNull<c_void>,
        ) -> Result<Self, RenderError> {
            let mono = ShelfLruBacking::new(
                device,
                sel_replace_region,
                ShelfAtlasConfig {
                    pixel_format: MTL_PIXEL_FORMAT_R8_UNORM,
                    bytes_per_pixel: 1,
                    dim: ATLAS_DIM,
                    max_entries: MAX_TEXT_ATLAS_ENTRIES,
                    pin_solid_patch: true,
                    is_color: false,
                },
            )?;
            let color = ShelfLruBacking::new(
                device,
                sel_replace_region,
                ShelfAtlasConfig {
                    pixel_format: MTL_PIXEL_FORMAT_BGRA8_UNORM,
                    bytes_per_pixel: 4,
                    dim: COLOR_ATLAS_DIM,
                    max_entries: MAX_COLOR_ATLAS_ENTRIES,
                    pin_solid_patch: false,
                    is_color: true,
                },
            )?;
            let coretext = CoreTextCache::new()?;
            Ok(Self {
                mono,
                color,
                empty_entries: HashMap::new(),
                empty_count: 0,
                coretext,
            })
        }

        fn reclaim_retired(&mut self, completed_frame: u64) {
            self.mono.reclaim_retired(completed_frame);
            self.color.reclaim_retired(completed_frame);
        }

        fn clear_all_caches(&mut self) {
            self.mono.clear_metadata();
            self.color.clear_metadata();
            self.empty_entries.clear();
            self.empty_count = 0;
            self.coretext.purge_caches();
        }

        fn font_metrics(&mut self, style: TextMaskStyleKey) -> Result<(f64, f64), RenderError> {
            self.coretext
                .font_metrics(style.bold, style.italic, style.phys_size_tenths)
        }

        fn font_metrics_for_family(
            &mut self,
            family: &str,
            style: TextMaskStyleKey,
        ) -> Result<(f64, f64), RenderError> {
            self.coretext.font_metrics_for_family(
                family,
                style.bold,
                style.italic,
                style.phys_size_tenths,
            )
        }

        fn cache_empty_tile(
            &mut self,
            style: TextMaskStyleKey,
            key: &str,
            glyph: &crate::raster::RasterizedGlyphRun,
        ) -> CachedGlyphTile {
            let empty_tile = CachedGlyphTile {
                atlas_x: 0,
                atlas_y: 0,
                width: 0,
                height: 0,
                pad_x: glyph.pad_x,
                baseline_from_top: glyph.baseline_from_top,
                line_width: glyph.line_width,
                is_color: matches!(glyph.bitmap, GlyphBitmap::ColorBgra8(_)),
                atlas_dim: ATLAS_DIM,
                shelf_idx: usize::MAX,
            };
            if self.empty_count >= MAX_EMPTY_GLYPH_ENTRIES {
                self.empty_entries.clear();
                self.empty_count = 0;
            }
            self.empty_entries
                .entry(style)
                .or_default()
                .insert(key.to_owned(), empty_tile);
            self.empty_count = self.empty_count.saturating_add(1);
            empty_tile
        }

        fn get_or_upload_entry(
            &mut self,
            style: TextMaskStyleKey,
            key: &str,
            shaped: Option<(&str, &ShapedCellGlyph)>,
            ctx: FrameAtlasContext,
            uploads: &mut PendingUploadQueue,
        ) -> Result<(CachedGlyphTile, bool), RenderError> {
            if let Some(tile) = self.mono.lookup(style, key, ctx.current_frame) {
                return Ok((tile, false));
            }
            if let Some(tile) = self.color.lookup(style, key, ctx.current_frame) {
                return Ok((tile, false));
            }
            if let Some(&tile) = self.empty_entries.get(&style).and_then(|m| m.get(key)) {
                return Ok((tile, false));
            }

            let glyph = match shaped {
                Some((family, g)) => self.coretext.rasterize_shaped_glyph(
                    family,
                    style.bold,
                    style.italic,
                    style.phys_size_tenths,
                    &g.source,
                )?,
                None => self.coretext.rasterize_glyph(
                    style.bold,
                    style.italic,
                    style.phys_size_tenths,
                    key,
                )?,
            };
            if glyph.width == 0 || glyph.height == 0 {
                return Ok((self.cache_empty_tile(style, key, &glyph), false));
            }

            let (backing, bytes) = match &glyph.bitmap {
                GlyphBitmap::AlphaMask(alpha) => (&mut self.mono, alpha.as_slice()),
                GlyphBitmap::ColorBgra8(bgra) => (&mut self.color, bgra.as_slice()),
            };
            backing.insert_tile(style, key, &glyph, bytes, ctx, uploads)
        }

        /// Looks up or rasterizes and queues a shaped cell-grid glyph upload (`CTLine`/`CTRun`)
        /// into either the `R8Unorm` monochrome shelf atlas or the `BGRA8Unorm` color emoji atlas.
        fn get_or_upload_shaped(
            &mut self,
            family: &str,
            style: TextMaskStyleKey,
            shaped: &ShapedCellGlyph,
            ctx: FrameAtlasContext,
            uploads: &mut PendingUploadQueue,
        ) -> Result<(CachedGlyphTile, bool), RenderError> {
            self.get_or_upload_entry(
                style,
                shaped.cache_key.as_str(),
                Some((family, shaped)),
                ctx,
                uploads,
            )
        }

        /// Looks up or rasterizes and queues a glyph upload into either the `R8Unorm` monochrome
        /// shelf atlas or the `BGRA8Unorm` color emoji shelf atlas without blocking the GPU.
        fn get_or_upload(
            &mut self,
            style: TextMaskStyleKey,
            text: &str,
            ctx: FrameAtlasContext,
            uploads: &mut PendingUploadQueue,
        ) -> Result<(CachedGlyphTile, bool), RenderError> {
            self.get_or_upload_entry(style, text, None, ctx, uploads)
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct SpriteContentKey {
        tex_w: u32,
        tex_h: u32,
        byte_len: usize,
        hash: u64,
    }

    #[derive(Debug, Clone, Copy)]
    struct CachedSpriteTile {
        atlas_x: u32,
        atlas_y: u32,
    }

    struct FastArcSpriteHit {
        weak: Weak<Vec<u8>>,
        tex_w: u32,
        tex_h: u32,
        resolved: ResolvedSprite,
    }

    struct DedicatedSpriteEntry {
        texture: OwnedObjc,
        byte_len: usize,
        last_used: u64,
        last_frame: u64,
    }

    #[derive(Debug, Clone, Copy)]
    enum ResolvedSprite {
        Atlas(CachedSpriteTile),
        Dedicated(SpriteContentKey),
        /// Image exceeds `MAX_DEDICATED_SPRITE_BYTES` and is skipped to enforce `CHARTER.md` §10.6.
        Oversized,
    }

    struct SpriteTextureCache {
        atlas: OwnedObjc,
        packer: ShelfPacker,
        ptr_cache: HashMap<usize, FastArcSpriteHit>,
        content_cache: HashMap<SpriteContentKey, CachedSpriteTile>,
        dedicated: HashMap<SpriteContentKey, DedicatedSpriteEntry>,
        dedicated_bytes: usize,
        dedicated_evictions: u64,
        retired: VecDeque<(u64, usize, OwnedObjc)>,
        retired_dedicated_bytes: usize,
        tick: u64,
        resets: u64,
    }

    impl SpriteTextureCache {
        fn new(device: NonNull<c_void>) -> Result<Self, RenderError> {
            let atlas = create_2d_texture(
                device,
                MTL_PIXEL_FORMAT_RGBA8_UNORM,
                SPRITE_ATLAS_DIM,
                SPRITE_ATLAS_DIM,
                MTL_TEXTURE_USAGE_SHADER_READ,
            )?;
            Ok(Self {
                atlas,
                packer: ShelfPacker::new(SPRITE_ATLAS_DIM, SPRITE_ATLAS_DIM, ATLAS_GUTTER),
                ptr_cache: HashMap::new(),
                content_cache: HashMap::new(),
                dedicated: HashMap::new(),
                dedicated_bytes: 0,
                dedicated_evictions: 0,
                retired: VecDeque::new(),
                retired_dedicated_bytes: 0,
                tick: 0,
                resets: 0,
            })
        }

        fn reclaim_retired(&mut self, completed_frame: u64) {
            while let Some((retire_frame, _, _)) = self.retired.front() {
                if *retire_frame <= completed_frame {
                    if let Some((_, bytes, _)) = self.retired.pop_front() {
                        self.retired_dedicated_bytes =
                            self.retired_dedicated_bytes.saturating_sub(bytes);
                    }
                } else {
                    break;
                }
            }
        }

        fn live_dedicated_bytes(&self) -> usize {
            self.dedicated_bytes
                .saturating_add(self.retired_dedicated_bytes)
        }

        fn reset_atlas_metadata(&mut self) {
            self.ptr_cache
                .retain(|_, v| matches!(v.resolved, ResolvedSprite::Dedicated(_)));
            self.content_cache.clear();
            self.packer.reset();
        }

        fn clear_all(&mut self) {
            self.dedicated.clear();
            self.dedicated_bytes = 0;
            self.ptr_cache.clear();
            self.content_cache.clear();
            self.packer.reset();
        }

        fn rotate_atlas(
            &mut self,
            device: NonNull<c_void>,
            current_frame: u64,
            completed_frame: u64,
        ) -> Result<(), RenderError> {
            self.reclaim_retired(completed_frame);
            let new_tex = create_2d_texture(
                device,
                MTL_PIXEL_FORMAT_RGBA8_UNORM,
                SPRITE_ATLAS_DIM,
                SPRITE_ATLAS_DIM,
                MTL_TEXTURE_USAGE_SHADER_READ,
            )?;
            let old_tex = std::mem::replace(&mut self.atlas, new_tex);
            self.retired.push_back((current_frame, 0, old_tex));
            self.reset_atlas_metadata();
            self.resets = self.resets.saturating_add(1);
            Ok(())
        }

        fn insert_ptr_hit(
            &mut self,
            ptr_key: usize,
            pixels: &Arc<Vec<u8>>,
            tex_w: u32,
            tex_h: u32,
            resolved: ResolvedSprite,
        ) {
            if self.ptr_cache.len() >= MAX_SPRITE_ATLAS_ENTRIES * 2 {
                self.ptr_cache.retain(|_, v| v.weak.strong_count() > 0);
                if self.ptr_cache.len() >= MAX_SPRITE_ATLAS_ENTRIES * 2 {
                    self.ptr_cache.clear();
                }
            }
            self.ptr_cache.insert(
                ptr_key,
                FastArcSpriteHit {
                    weak: Arc::downgrade(pixels),
                    tex_w,
                    tex_h,
                    resolved,
                },
            );
        }

        fn resolve_or_upload(
            &mut self,
            device: NonNull<c_void>,
            sprite: &SceneSprite,
            current_frame: u64,
            completed_frame: u64,
            uploads: &mut PendingUploadQueue,
        ) -> Result<(ResolvedSprite, bool), RenderError> {
            let ptr_key = Arc::as_ptr(&sprite.rgba_pixels) as usize;
            if let Some(hit) = self.ptr_cache.get(&ptr_key) {
                if hit.weak.strong_count() > 0
                    && hit.weak.as_ptr() as usize == ptr_key
                    && hit.tex_w == sprite.tex_w
                    && hit.tex_h == sprite.tex_h
                {
                    match hit.resolved {
                        ResolvedSprite::Atlas(tile) => {
                            return Ok((ResolvedSprite::Atlas(tile), false));
                        }
                        ResolvedSprite::Dedicated(key) => {
                            if let Some(entry) = self.dedicated.get_mut(&key) {
                                self.tick = self.tick.wrapping_add(1);
                                entry.last_used = self.tick;
                                entry.last_frame = current_frame;
                                return Ok((ResolvedSprite::Dedicated(key), false));
                            }
                        }
                        ResolvedSprite::Oversized => {}
                    }
                }
            }

            let expected_len = (sprite.tex_w as usize)
                .saturating_mul(sprite.tex_h as usize)
                .saturating_mul(4);
            let pixels = &sprite.rgba_pixels[..expected_len];
            let content_key = SpriteContentKey {
                tex_w: sprite.tex_w,
                tex_h: sprite.tex_h,
                byte_len: expected_len,
                hash: fnv1a_64_fast(pixels),
            };

            if sprite.tex_w <= MAX_SHELF_SPRITE_DIM && sprite.tex_h <= MAX_SHELF_SPRITE_DIM {
                if let Some(&tile) = self.content_cache.get(&content_key) {
                    self.insert_ptr_hit(
                        ptr_key,
                        &sprite.rgba_pixels,
                        sprite.tex_w,
                        sprite.tex_h,
                        ResolvedSprite::Atlas(tile),
                    );
                    return Ok((ResolvedSprite::Atlas(tile), false));
                }

                let mut did_reset = false;
                let pos = if self.content_cache.len() >= MAX_SPRITE_ATLAS_ENTRIES {
                    self.rotate_atlas(device, current_frame, completed_frame)?;
                    did_reset = true;
                    self.packer.allocate(sprite.tex_w, sprite.tex_h)
                } else if let Some(p) = self.packer.allocate(sprite.tex_w, sprite.tex_h) {
                    Some(p)
                } else {
                    self.rotate_atlas(device, current_frame, completed_frame)?;
                    did_reset = true;
                    self.packer.allocate(sprite.tex_w, sprite.tex_h)
                };

                let Some((atlas_x, atlas_y)) = pos else {
                    return Err(RenderError::CommandExecution(format!(
                        "sprite {}x{} exceeds {}x{} atlas",
                        sprite.tex_w, sprite.tex_h, SPRITE_ATLAS_DIM, SPRITE_ATLAS_DIM
                    )));
                };

                uploads.push(
                    self.atlas.as_non_null(),
                    TextureUploadRect {
                        x: atlas_x,
                        y: atlas_y,
                        width: sprite.tex_w,
                        height: sprite.tex_h,
                    },
                    pixels,
                    (sprite.tex_w as usize) * 4,
                    4,
                );

                let tile = CachedSpriteTile { atlas_x, atlas_y };
                self.content_cache.insert(content_key, tile);
                self.insert_ptr_hit(
                    ptr_key,
                    &sprite.rgba_pixels,
                    sprite.tex_w,
                    sprite.tex_h,
                    ResolvedSprite::Atlas(tile),
                );
                return Ok((ResolvedSprite::Atlas(tile), did_reset));
            }

            // Oversized sprite / large Kitty image (>512px): bounded byte-budget LRU `MTLTexture`.
            if expected_len > MAX_DEDICATED_SPRITE_BYTES {
                return Ok((ResolvedSprite::Oversized, false));
            }

            self.tick = self.tick.wrapping_add(1);
            let tick = self.tick;
            if let Some(entry) = self.dedicated.get_mut(&content_key) {
                entry.last_used = tick;
                entry.last_frame = current_frame;
                self.insert_ptr_hit(
                    ptr_key,
                    &sprite.rgba_pixels,
                    sprite.tex_w,
                    sprite.tex_h,
                    ResolvedSprite::Dedicated(content_key),
                );
                return Ok((ResolvedSprite::Dedicated(content_key), false));
            }

            self.reclaim_retired(completed_frame);
            while !self.dedicated.is_empty()
                && (self.dedicated.len() >= MAX_DEDICATED_SPRITE_TEXTURES
                    || self.live_dedicated_bytes().saturating_add(expected_len)
                        > MAX_DEDICATED_SPRITE_BYTES)
            {
                // Prefer evicting completed-frame entries first so live GPU residency frees immediately.
                let Some(lru) = self
                    .dedicated
                    .iter()
                    .min_by_key(|(_, v)| (v.last_frame > completed_frame, v.last_used))
                    .map(|(k, _)| *k)
                else {
                    break;
                };
                if let Some(removed) = self.dedicated.remove(&lru) {
                    self.dedicated_bytes = self.dedicated_bytes.saturating_sub(removed.byte_len);
                    self.dedicated_evictions = self.dedicated_evictions.saturating_add(1);
                    if removed.last_frame > completed_frame {
                        self.retired_dedicated_bytes = self
                            .retired_dedicated_bytes
                            .saturating_add(removed.byte_len);
                        self.retired
                            .push_back((removed.last_frame, removed.byte_len, removed.texture));
                    }
                }
            }
            if self.live_dedicated_bytes().saturating_add(expected_len) > MAX_DEDICATED_SPRITE_BYTES
            {
                return Ok((ResolvedSprite::Oversized, false));
            }

            let tex = create_2d_texture(
                device,
                MTL_PIXEL_FORMAT_RGBA8_UNORM,
                sprite.tex_w,
                sprite.tex_h,
                MTL_TEXTURE_USAGE_SHADER_READ,
            )?;
            uploads.push(
                tex.as_non_null(),
                TextureUploadRect {
                    x: 0,
                    y: 0,
                    width: sprite.tex_w,
                    height: sprite.tex_h,
                },
                pixels,
                (sprite.tex_w as usize) * 4,
                4,
            );
            self.dedicated_bytes = self.dedicated_bytes.saturating_add(expected_len);
            self.dedicated.insert(
                content_key,
                DedicatedSpriteEntry {
                    texture: tex,
                    byte_len: expected_len,
                    last_used: tick,
                    last_frame: current_frame,
                },
            );
            self.insert_ptr_hit(
                ptr_key,
                &sprite.rgba_pixels,
                sprite.tex_w,
                sprite.tex_h,
                ResolvedSprite::Dedicated(content_key),
            );
            Ok((ResolvedSprite::Dedicated(content_key), false))
        }
    }

    struct FrameBufferSlot {
        buffer: OwnedObjc,
        capacity: usize,
        contents: NonNull<u8>,
        in_flight_cmd: Option<OwnedObjc>,
    }

    // SAFETY: Shared `MTLBuffer` contents pointer is only written by `&mut self` after verifying
    // no GPU command buffer still reads from this ring slot.
    unsafe impl Send for FrameBufferSlot {}

    /// Double-buffered ring of shared `MTLBuffer`s eliminating per-frame `newBufferWithBytes`.
    struct FrameBufferRing {
        slots: [Option<FrameBufferSlot>; FRAME_BUFFER_RING_LEN],
        cursor: usize,
        allocations: u64,
    }

    impl FrameBufferRing {
        const fn new() -> Self {
            Self {
                slots: [const { None }; FRAME_BUFFER_RING_LEN],
                cursor: 0,
                allocations: 0,
            }
        }

        fn clear(&mut self) {
            for slot in &mut self.slots {
                *slot = None;
            }
            self.cursor = 0;
        }

        fn slot_is_free(slot: &FrameBufferSlot, sel_status: NonNull<c_void>) -> bool {
            let Some(cmd) = slot.in_flight_cmd.as_ref() else {
                return true;
            };
            // SAFETY: `cmd` is a retained `id<MTLCommandBuffer>`.
            let status: usize = unsafe { msg_send!(cmd.as_non_null(), sel_status => usize) };
            status == MTL_COMMAND_BUFFER_STATUS_COMPLETED
                || status == MTL_COMMAND_BUFFER_STATUS_ERROR
        }

        fn upload_staging(
            &mut self,
            device: NonNull<c_void>,
            sel_new_buf_len: NonNull<c_void>,
            sel_buf_contents: NonNull<c_void>,
            sel_status: NonNull<c_void>,
            staging: &[u8],
        ) -> Result<(usize, NonNull<c_void>), RenderError> {
            let byte_len = staging.len().max(BUFFER_OFFSET_ALIGN);
            let mut chosen = self.cursor % FRAME_BUFFER_RING_LEN;
            for offset in 0..FRAME_BUFFER_RING_LEN {
                let idx = (self.cursor + offset) % FRAME_BUFFER_RING_LEN;
                let free = self.slots[idx]
                    .as_ref()
                    .is_none_or(|s| Self::slot_is_free(s, sel_status));
                if free {
                    chosen = idx;
                    break;
                }
            }

            let needs_alloc = self.slots[chosen]
                .as_ref()
                .is_none_or(|s| s.capacity < byte_len || !Self::slot_is_free(s, sel_status));
            if needs_alloc {
                let alloc_cap = byte_len
                    .max(INITIAL_FRAME_BUF_BYTES)
                    .checked_next_power_of_two()
                    .ok_or_else(|| {
                        RenderError::CommandExecution("frame staging buffer size overflow".into())
                    })?;
                // SAFETY: Allocates one shared-memory `MTLBuffer` reused across frames in the ring.
                let buf_ptr = unsafe {
                    msg_send!(
                        device,
                        sel_new_buf_len,
                        (alloc_cap, usize),
                        (MTL_RESOURCE_STORAGE_MODE_SHARED, usize)
                        => Option<NonNull<c_void>>
                    )
                }
                .ok_or_else(|| {
                    RenderError::CommandExecution("MTLDevice newBufferWithLength failed".into())
                })?;
                let buffer = OwnedObjc::from_owned(buf_ptr);
                // SAFETY: Shared storage `MTLBuffer` exposes a stable CPU-mapped `contents` pointer.
                let contents_ptr = unsafe {
                    msg_send!(buffer.as_non_null(), sel_buf_contents => Option<NonNull<c_void>>)
                }
                .ok_or_else(|| {
                    RenderError::CommandExecution("MTLBuffer contents returned nil".into())
                })?;
                self.slots[chosen] = Some(FrameBufferSlot {
                    buffer,
                    capacity: alloc_cap,
                    contents: contents_ptr.cast::<u8>(),
                    in_flight_cmd: None,
                });
                self.allocations = self.allocations.saturating_add(1);
            }

            let slot = self.slots[chosen].as_mut().ok_or_else(|| {
                RenderError::CommandExecution("frame ring buffer slot missing after alloc".into())
            })?;
            slot.in_flight_cmd = None;
            // SAFETY: `slot.capacity >= staging.len()` and no in-flight GPU work reads this slot.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    staging.as_ptr(),
                    slot.contents.as_ptr(),
                    staging.len(),
                );
            }
            self.cursor = (chosen + 1) % FRAME_BUFFER_RING_LEN;
            Ok((chosen, slot.buffer.as_non_null()))
        }

        fn mark_in_flight(&mut self, slot_idx: usize, cmd_buf: NonNull<c_void>) {
            if let Some(slot) = self.slots.get_mut(slot_idx).and_then(Option::as_mut) {
                slot.in_flight_cmd = OwnedObjc::retain(cmd_buf);
            }
        }
    }

    enum DrawBatch {
        Glows { base: usize, count: usize },
        Quads { base: usize, count: usize },
        AtlasSprites { base: usize, count: usize, tex_idx: usize },
        DedicatedSprite { base: usize, tex_idx: usize },
        Texts { base: usize, count: usize, tex_idx: usize },
        ColorTexts { base: usize, count: usize, tex_idx: usize },
        Undercurls { base: usize, count: usize },
    }

    struct PreparedFrame {
        glows: Vec<GlowInstance>,
        quads: Vec<QuadInstance>,
        sprites: Vec<SpriteInstance>,
        texts: Vec<TextInstance>,
        color_texts: Vec<TextInstance>,
        undercurls: Vec<UndercurlInstance>,
        ui_glyph_scratch: Vec<(CachedGlyphTile, usize)>,
        /// Retained atlas `MTLTexture` handles referenced by `DrawBatch::*::tex_idx` so even a
        /// single frame that rotates an atlas mid-frame binds the exact texture generation per batch.
        frame_textures: Vec<OwnedObjc>,
        batches: Vec<DrawBatch>,
        staging: Vec<u8>,
        glow_offset: usize,
        quad_offset: usize,
        sprite_offset: usize,
        text_offset: usize,
        color_text_offset: usize,
        undercurl_offset: usize,
    }

    impl PreparedFrame {
        fn new() -> Self {
            Self {
                glows: Vec::with_capacity(64),
                quads: Vec::with_capacity(512),
                sprites: Vec::with_capacity(128),
                texts: Vec::with_capacity(512),
                color_texts: Vec::with_capacity(64),
                undercurls: Vec::with_capacity(32),
                ui_glyph_scratch: Vec::with_capacity(64),
                frame_textures: Vec::with_capacity(4),
                batches: Vec::with_capacity(32),
                staging: Vec::with_capacity(128 * 1024),
                glow_offset: 0,
                quad_offset: 0,
                sprite_offset: 0,
                text_offset: 0,
                color_text_offset: 0,
                undercurl_offset: 0,
            }
        }

        fn clear(&mut self) {
            self.glows.clear();
            self.quads.clear();
            self.sprites.clear();
            self.texts.clear();
            self.color_texts.clear();
            self.undercurls.clear();
            self.ui_glyph_scratch.clear();
            self.frame_textures.clear();
            self.batches.clear();
            self.staging.clear();
            self.glow_offset = 0;
            self.quad_offset = 0;
            self.sprite_offset = 0;
            self.text_offset = 0;
            self.color_text_offset = 0;
            self.undercurl_offset = 0;
        }

        fn intern_texture(&mut self, tex: NonNull<c_void>) -> Option<usize> {
            if let Some(pos) = self
                .frame_textures
                .iter()
                .position(|t| t.as_non_null() == tex)
            {
                return Some(pos);
            }
            let retained = OwnedObjc::retain(tex)?;
            let idx = self.frame_textures.len();
            self.frame_textures.push(retained);
            Some(idx)
        }

        fn push_atlas_sprite(&mut self, inst: SpriteInstance, tex_idx: usize) {
            let idx = self.sprites.len();
            self.sprites.push(inst);
            if let Some(DrawBatch::AtlasSprites {
                base,
                count,
                tex_idx: batch_tex,
            }) = self.batches.last_mut()
            {
                if *batch_tex == tex_idx && *base + *count == idx {
                    *count += 1;
                    return;
                }
            }
            self.batches.push(DrawBatch::AtlasSprites {
                base: idx,
                count: 1,
                tex_idx,
            });
        }

        fn push_mono_text(&mut self, inst: TextInstance, tex_idx: usize) {
            let idx = self.texts.len();
            self.texts.push(inst);
            if let Some(DrawBatch::Texts {
                base,
                count,
                tex_idx: batch_tex,
            }) = self.batches.last_mut()
            {
                if *batch_tex == tex_idx && *base + *count == idx {
                    *count += 1;
                    return;
                }
            }
            self.batches.push(DrawBatch::Texts {
                base: idx,
                count: 1,
                tex_idx,
            });
        }

        fn push_color_text(&mut self, inst: TextInstance, tex_idx: usize) {
            let idx = self.color_texts.len();
            self.color_texts.push(inst);
            if let Some(DrawBatch::ColorTexts {
                base,
                count,
                tex_idx: batch_tex,
            }) = self.batches.last_mut()
            {
                if *batch_tex == tex_idx && *base + *count == idx {
                    *count += 1;
                    return;
                }
            }
            self.batches.push(DrawBatch::ColorTexts {
                base: idx,
                count: 1,
                tex_idx,
            });
        }

        fn push_undercurl(&mut self, inst: UndercurlInstance) {
            let idx = self.undercurls.len();
            self.undercurls.push(inst);
            if let Some(DrawBatch::Undercurls { base, count }) = self.batches.last_mut() {
                if *base + *count == idx {
                    *count += 1;
                    return;
                }
            }
            self.batches.push(DrawBatch::Undercurls {
                base: idx,
                count: 1,
            });
        }

        fn pack_staging_buffer(&mut self, phys_w: u32, phys_h: u32) {
            self.staging.clear();
            let uniforms = FrameUniforms {
                viewport_size: [phys_w as f32, phys_h as f32],
                inv_viewport: [2.0 / (phys_w as f32), 2.0 / (phys_h as f32)],
            };
            push_struct_bytes(&mut self.staging, &uniforms);

            self.glow_offset = align_vec(&mut self.staging, BUFFER_OFFSET_ALIGN);
            push_slice_bytes(&mut self.staging, &self.glows);

            self.quad_offset = align_vec(&mut self.staging, BUFFER_OFFSET_ALIGN);
            push_slice_bytes(&mut self.staging, &self.quads);

            self.sprite_offset = align_vec(&mut self.staging, BUFFER_OFFSET_ALIGN);
            push_slice_bytes(&mut self.staging, &self.sprites);

            self.text_offset = align_vec(&mut self.staging, BUFFER_OFFSET_ALIGN);
            push_slice_bytes(&mut self.staging, &self.texts);

            self.color_text_offset = align_vec(&mut self.staging, BUFFER_OFFSET_ALIGN);
            push_slice_bytes(&mut self.staging, &self.color_texts);

            self.undercurl_offset = align_vec(&mut self.staging, BUFFER_OFFSET_ALIGN);
            push_slice_bytes(&mut self.staging, &self.undercurls);

            if self.staging.len() < BUFFER_OFFSET_ALIGN {
                self.staging.resize(BUFFER_OFFSET_ALIGN, 0);
            }
        }
    }

    /// Apple Silicon Metal GPU renderer supporting both live `CAMetalLayer` presentation
    /// (`present_to_metal_layer`) and headless offscreen `MTLTexture` capture
    /// (`render_to_offscreen_texture`).
    pub struct MetalSceneRenderer {
        device: OwnedObjc,
        command_queue: OwnedObjc,
        glow_pso: OwnedObjc,
        quad_pso: OwnedObjc,
        sprite_pso: OwnedObjc,
        text_pso: OwnedObjc,
        color_text_pso: OwnedObjc,
        undercurl_pso: OwnedObjc,
        nearest_sampler: OwnedObjc,
        text_atlas: TextGlyphAtlas,
        sprite_cache: SpriteTextureCache,
        pending_uploads: PendingUploadQueue,
        frame_buffers: FrameBufferRing,
        selectors: MetalSelectors,
        prepared: PreparedFrame,
        pending_cmd_bufs: VecDeque<(u64, OwnedObjc)>,
        frame_seq: u64,
        completed_frame_seq: u64,
        atlas_wait_stalls: u64,
        offscreen_texture: Option<(u32, u32, OwnedObjc)>,
        resources_volatile: bool,
        purge_rebuilds: u64,
        device_name: String,
        last_draw_calls: usize,
        last_gpu_ms: Option<f32>,
    }

    impl std::fmt::Debug for MetalSceneRenderer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MetalSceneRenderer")
                .field("device_name", &self.device_name)
                .field("last_draw_calls", &self.last_draw_calls)
                .field("last_gpu_ms", &self.last_gpu_ms)
                .finish()
        }
    }

    impl MetalSceneRenderer {
        /// Initializes the Metal device, command queue, unified MSL shader library, instanced
        /// pipelines (`MTLPixelFormatBGRA8Unorm`), nearest sampler, and bounded GPU atlases.
        pub fn new() -> Result<Self, RenderError> {
            let _pool = AutoreleasePool::push();

            // SAFETY: Returns an owned (+1) `id<MTLDevice>` or `None` if no Metal GPU exists.
            let device_ptr = unsafe { MTLCreateSystemDefaultDevice() }.ok_or_else(|| {
                RenderError::MetalUnavailable("MTLCreateSystemDefaultDevice returned nil".into())
            })?;
            let device = OwnedObjc::from_owned(device_ptr);

            let sel_name = get_sel(c"name")?;
            // SAFETY: `-[id<MTLDevice> name]` returns an autoreleased `NSString*`.
            let device_name =
                unsafe { msg_send!(device.as_non_null(), sel_name => Option<NonNull<c_void>>) }
                    .map(nsstring_to_rust)
                    .transpose()?
                    .unwrap_or_else(|| "Apple Metal Device".to_owned());

            let sel_queue = get_sel(c"newCommandQueue")?;
            // SAFETY: `newCommandQueue` returns an owned (+1) `id<MTLCommandQueue>`.
            let queue_ptr =
                unsafe { msg_send!(device.as_non_null(), sel_queue => Option<NonNull<c_void>>) }
                    .ok_or_else(|| {
                        RenderError::MetalUnavailable(
                            "MTLDevice newCommandQueue returned nil".into(),
                        )
                    })?;
            let command_queue = OwnedObjc::from_owned(queue_ptr);

            let library = compile_shader_library(device.as_non_null())?;
            let glow_pso = build_pipeline(
                device.as_non_null(),
                library.as_non_null(),
                "glow_vert",
                "glow_frag",
                MTL_PIXEL_FORMAT_BGRA8_UNORM,
            )?;
            let quad_pso = build_pipeline(
                device.as_non_null(),
                library.as_non_null(),
                "quad_vert",
                "quad_frag",
                MTL_PIXEL_FORMAT_BGRA8_UNORM,
            )?;
            let sprite_pso = build_pipeline(
                device.as_non_null(),
                library.as_non_null(),
                "sprite_vert",
                "sprite_frag",
                MTL_PIXEL_FORMAT_BGRA8_UNORM,
            )?;
            let text_pso = build_pipeline(
                device.as_non_null(),
                library.as_non_null(),
                "text_vert",
                "text_frag",
                MTL_PIXEL_FORMAT_BGRA8_UNORM,
            )?;
            let color_text_pso = build_pipeline(
                device.as_non_null(),
                library.as_non_null(),
                "text_vert",
                "color_text_frag",
                MTL_PIXEL_FORMAT_BGRA8_UNORM,
            )?;
            let undercurl_pso = build_pipeline(
                device.as_non_null(),
                library.as_non_null(),
                "undercurl_vert",
                "undercurl_frag",
                MTL_PIXEL_FORMAT_BGRA8_UNORM,
            )?;
            let nearest_sampler = create_nearest_sampler(device.as_non_null())?;
            let selectors = MetalSelectors::resolve()?;
            let text_atlas =
                TextGlyphAtlas::new(device.as_non_null(), selectors.sel_replace_region)?;
            let sprite_cache = SpriteTextureCache::new(device.as_non_null())?;

            Ok(Self {
                device,
                command_queue,
                glow_pso,
                quad_pso,
                sprite_pso,
                text_pso,
                color_text_pso,
                undercurl_pso,
                nearest_sampler,
                text_atlas,
                sprite_cache,
                pending_uploads: PendingUploadQueue::new(),
                frame_buffers: FrameBufferRing::new(),
                selectors,
                prepared: PreparedFrame::new(),
                pending_cmd_bufs: VecDeque::with_capacity(MAX_PENDING_CMD_BUFS),
                frame_seq: 0,
                completed_frame_seq: 0,
                atlas_wait_stalls: 0,
                offscreen_texture: None,
                resources_volatile: false,
                purge_rebuilds: 0,
                device_name,
                last_draw_calls: 0,
                last_gpu_ms: None,
            })
        }

        /// Returns `true` when an offscreen readback texture is currently allocated.
        #[doc(hidden)]
        #[must_use]
        pub const fn has_offscreen_texture(&self) -> bool {
            self.offscreen_texture.is_some()
        }

        /// Returns `true` when GPU atlases and dedicated textures are currently marked volatile/empty.
        #[must_use]
        pub const fn is_resources_volatile(&self) -> bool {
            self.resources_volatile
        }

        fn tracked_textures(&self) -> impl Iterator<Item = NonNull<c_void>> + '_ {
            [
                self.text_atlas.mono.texture.as_non_null(),
                self.text_atlas.color.texture.as_non_null(),
                self.sprite_cache.atlas.as_non_null(),
            ]
            .into_iter()
            .chain(
                self.sprite_cache
                    .dedicated
                    .values()
                    .map(|entry| entry.texture.as_non_null()),
            )
        }

        /// Blocks until all in-flight command buffers finish and reclaims all retired textures so
        /// `setPurgeableState:` never runs on a resource still referenced by the GPU.
        fn wait_for_in_flight_gpu_work(&mut self) {
            while let Some((seq, cmd)) = self.pending_cmd_bufs.pop_front() {
                // SAFETY: `cmd` is a retained `id<MTLCommandBuffer>`.
                let status: usize =
                    unsafe { msg_send!(cmd.as_non_null(), self.selectors.sel_status => usize) };
                if status != MTL_COMMAND_BUFFER_STATUS_COMPLETED
                    && status != MTL_COMMAND_BUFFER_STATUS_ERROR
                {
                    // SAFETY: Valid retained `id<MTLCommandBuffer>`.
                    unsafe { msg_send!(cmd.as_non_null(), self.selectors.sel_wait => ()) };
                }
                if seq > self.completed_frame_seq {
                    self.completed_frame_seq = seq;
                }
                let final_status: usize =
                    unsafe { msg_send!(cmd.as_non_null(), self.selectors.sel_status => usize) };
                if final_status == MTL_COMMAND_BUFFER_STATUS_COMPLETED {
                    self.record_cmd_buf_gpu_time(cmd.as_non_null());
                }
            }
            if self.frame_seq > self.completed_frame_seq {
                self.completed_frame_seq = self.frame_seq;
            }
            self.text_atlas.reclaim_retired(self.completed_frame_seq);
            self.sprite_cache.reclaim_retired(self.completed_frame_seq);
        }

        /// Marks persistent GPU atlases and dedicated textures `MTLPurgeableStateVolatile` while
        /// the window is occluded so macOS can reclaim IOAccelerator pages under memory pressure.
        pub fn mark_resources_volatile(&mut self) {
            if self.resources_volatile {
                return;
            }
            self.wait_for_in_flight_gpu_work();
            self.offscreen_texture = None;
            let sel = self.selectors.sel_set_purgeable_state;
            for tex in self.tracked_textures() {
                let _ = set_resource_purgeable_state(tex, sel, MTL_PURGEABLE_STATE_VOLATILE);
            }
            self.resources_volatile = true;
        }

        /// Restores GPU textures to `MTLPurgeableStateNonVolatile` before encoding.
        ///
        /// Returns `true` if any texture had been purged by macOS (`MTLPurgeableStateEmpty`) and
        /// had its cache metadata reset for clean repopulation on the upcoming frame.
        pub fn restore_resources_non_volatile(&mut self) -> bool {
            if !self.resources_volatile {
                return false;
            }
            let sel = self.selectors.sel_set_purgeable_state;
            let mut rebuilt = false;

            let mono_tex = self.text_atlas.mono.texture.as_non_null();
            if set_resource_purgeable_state(mono_tex, sel, MTL_PURGEABLE_STATE_NON_VOLATILE)
                == MTL_PURGEABLE_STATE_EMPTY
            {
                self.pending_uploads.drop_for_texture(mono_tex);
                self.text_atlas
                    .mono
                    .reset_in_place(self.selectors.sel_replace_region);
                self.purge_rebuilds = self.purge_rebuilds.saturating_add(1);
                rebuilt = true;
            } else if self.text_atlas.mono.entry_count == 0 && self.text_atlas.mono.shelves.is_empty()
            {
                // Ensure the pinned 2x2 solid-alpha patch is resident after `purge_caches()` even
                // if the driver kept backing pages intact.
                upload_solid_patch(mono_tex, self.selectors.sel_replace_region);
            }
            let color_tex = self.text_atlas.color.texture.as_non_null();
            if set_resource_purgeable_state(color_tex, sel, MTL_PURGEABLE_STATE_NON_VOLATILE)
                == MTL_PURGEABLE_STATE_EMPTY
            {
                self.pending_uploads.drop_for_texture(color_tex);
                self.text_atlas
                    .color
                    .reset_in_place(self.selectors.sel_replace_region);
                self.purge_rebuilds = self.purge_rebuilds.saturating_add(1);
                rebuilt = true;
            }
            let sprite_tex = self.sprite_cache.atlas.as_non_null();
            if set_resource_purgeable_state(sprite_tex, sel, MTL_PURGEABLE_STATE_NON_VOLATILE)
                == MTL_PURGEABLE_STATE_EMPTY
            {
                self.pending_uploads.drop_for_texture(sprite_tex);
                self.sprite_cache.reset_atlas_metadata();
                self.purge_rebuilds = self.purge_rebuilds.saturating_add(1);
                rebuilt = true;
            }

            let mut emptied_dedicated = Vec::new();
            for (&key, entry) in &self.sprite_cache.dedicated {
                let tex = entry.texture.as_non_null();
                if set_resource_purgeable_state(tex, sel, MTL_PURGEABLE_STATE_NON_VOLATILE)
                    == MTL_PURGEABLE_STATE_EMPTY
                {
                    emptied_dedicated.push((key, tex));
                }
            }
            if !emptied_dedicated.is_empty() {
                for &(key, tex) in &emptied_dedicated {
                    self.pending_uploads.drop_for_texture(tex);
                    if let Some(removed) = self.sprite_cache.dedicated.remove(&key) {
                        self.sprite_cache.dedicated_bytes = self
                            .sprite_cache
                            .dedicated_bytes
                            .saturating_sub(removed.byte_len);
                        self.purge_rebuilds = self.purge_rebuilds.saturating_add(1);
                    }
                }
                self.sprite_cache.ptr_cache.retain(|_, v| {
                    !matches!(
                        v.resolved,
                        ResolvedSprite::Dedicated(k)
                            if emptied_dedicated.iter().any(|(ek, _)| *ek == k)
                    )
                });
                rebuilt = true;
            }

            self.resources_volatile = false;
            rebuilt
        }

        /// Aggressively purges Metal glyph/sprite/dedicated/staging caches on macOS memory
        /// pressure (`WARN | CRITICAL`), immediately releasing dedicated textures, staging
        /// buffers, pending uploads, and offscreen textures and marking persistent atlases
        /// `MTLPurgeableStateEmpty`.
        pub fn purge_caches(&mut self) {
            self.wait_for_in_flight_gpu_work();
            self.offscreen_texture = None;
            self.pending_uploads.purge();
            self.frame_buffers.clear();
            self.prepared.clear();
            self.sprite_cache.clear_all();
            self.text_atlas.clear_all_caches();
            let sel = self.selectors.sel_set_purgeable_state;
            for tex in self.tracked_textures() {
                let _ = set_resource_purgeable_state(tex, sel, MTL_PURGEABLE_STATE_EMPTY);
            }
            self.resources_volatile = true;
        }

        /// Queries current `MTLPurgeableState` values (`2=NonVolatile`, `3=Volatile`, `4=Empty`)
        /// for all persistent atlas and dedicated textures without mutating state.
        #[doc(hidden)]
        #[must_use]
        pub fn query_purgeable_states(&self) -> Vec<usize> {
            let sel = self.selectors.sel_set_purgeable_state;
            self.tracked_textures()
                .map(|tex| {
                    set_resource_purgeable_state(tex, sel, MTL_PURGEABLE_STATE_KEEP_CURRENT)
                })
                .collect()
        }

        /// Transitions all tracked atlas and dedicated textures to `MTLPurgeableStateEmpty` via
        /// Metal's real `setPurgeableState:` API so tests can deterministically verify OS-purge
        /// recovery without blank textures.
        #[doc(hidden)]
        pub fn simulate_os_purge_empty(&mut self) {
            self.wait_for_in_flight_gpu_work();
            let sel = self.selectors.sel_set_purgeable_state;
            for tex in self.tracked_textures() {
                let _ = set_resource_purgeable_state(tex, sel, MTL_PURGEABLE_STATE_EMPTY);
            }
            self.resources_volatile = true;
        }

        #[cfg(test)]
        pub(super) fn test_prepare_scene_and_pending_upload_count(
            &mut self,
            scene: &RenderScene,
        ) -> Result<usize, RenderError> {
            let (phys_w, phys_h) = scene.physical_dimensions()?;
            self.prepare_scene(scene, phys_w, phys_h)?;
            Ok(self.pending_uploads.ops.len())
        }

        #[cfg(test)]
        pub(super) fn test_pending_upload_count(&self) -> usize {
            self.pending_uploads.ops.len()
        }

        /// Returns the raw `id<MTLDevice>` pointer for configuring `CAMetalLayer.device`.
        #[must_use]
        pub const fn device_ptr(&self) -> NonNull<c_void> {
            self.device.as_non_null()
        }

        #[cfg(test)]
        pub(super) const fn test_sel_replace_region(&self) -> NonNull<c_void> {
            self.selectors.sel_replace_region
        }

        #[must_use]
        pub fn device_name(&self) -> &str {
            &self.device_name
        }

        /// Returns the most recently completed hardware Metal GPU frame duration in milliseconds
        /// (`GPUEndTime - GPUStartTime`), or `None` if no command buffer has completed yet.
        #[must_use]
        pub const fn last_gpu_ms(&self) -> Option<f32> {
            self.last_gpu_ms
        }

        /// Returns current GPU atlas residency, eviction/reset counts, buffer allocations, and GPU duration.
        #[must_use]
        pub fn stats(&self) -> MetalRendererStats {
            MetalRendererStats {
                text_atlas_entries: self.text_atlas.mono.entry_count,
                text_atlas_resets: self.text_atlas.mono.resets,
                color_text_atlas_entries: self.text_atlas.color.entry_count,
                text_atlas_evictions: self.text_atlas.mono.evictions,
                color_text_atlas_evictions: self.text_atlas.color.evictions,
                atlas_wait_stalls: self.atlas_wait_stalls,
                frame_buffer_allocations: self.frame_buffers.allocations,
                sprite_atlas_entries: self.sprite_cache.content_cache.len(),
                sprite_atlas_resets: self.sprite_cache.resets,
                dedicated_sprite_entries: self.sprite_cache.dedicated.len(),
                dedicated_sprite_bytes: self.sprite_cache.live_dedicated_bytes(),
                dedicated_sprite_evictions: self.sprite_cache.dedicated_evictions,
                total_gpu_atlas_bytes: FIXED_GPU_ATLAS_BYTES
                    .saturating_add(self.sprite_cache.live_dedicated_bytes()),
                purge_rebuilds: self.purge_rebuilds,
                last_draw_calls: self.last_draw_calls,
                last_gpu_ms: self.last_gpu_ms,
            }
        }

        /// Drains any completed in-flight command buffers to update [`Self::last_gpu_ms`] and
        /// reclaim retired atlas textures without blocking.
        fn poll_completed_gpu_timings(&mut self) {
            while let Some((_, front)) = self.pending_cmd_bufs.front() {
                // SAFETY: `front` is a retained `id<MTLCommandBuffer>`.
                let status: usize =
                    unsafe { msg_send!(front.as_non_null(), self.selectors.sel_status => usize) };
                if status != MTL_COMMAND_BUFFER_STATUS_COMPLETED
                    && status != MTL_COMMAND_BUFFER_STATUS_ERROR
                {
                    break;
                }
                if let Some((seq, done)) = self.pending_cmd_bufs.pop_front() {
                    if seq > self.completed_frame_seq {
                        self.completed_frame_seq = seq;
                    }
                    if status == MTL_COMMAND_BUFFER_STATUS_COMPLETED {
                        self.record_cmd_buf_gpu_time(done.as_non_null());
                    }
                }
            }
            self.text_atlas.reclaim_retired(self.completed_frame_seq);
            self.sprite_cache.reclaim_retired(self.completed_frame_seq);
        }

        fn record_cmd_buf_gpu_time(&mut self, cmd_buf: NonNull<c_void>) {
            // SAFETY: Valid completed `id<MTLCommandBuffer>` exposing `GPUStartTime`/`GPUEndTime`.
            let start: f64 = unsafe { msg_send!(cmd_buf, self.selectors.sel_gpu_start => f64) };
            let end: f64 = unsafe { msg_send!(cmd_buf, self.selectors.sel_gpu_end => f64) };
            let delta = end - start;
            if start > 0.0 && delta.is_finite() && delta > 0.0 {
                self.last_gpu_ms = Some((delta * 1000.0) as f32);
            }
        }

        /// Prepares all instanced batches for `scene` with zero blocking `waitUntilCompleted`
        /// stalls. Retries once cleanly if an atlas rotates its texture generation mid-frame;
        /// per-batch texture handles guarantee valid UVs even if a single frame exceeds one atlas.
        fn prepare_scene(
            &mut self,
            scene: &RenderScene,
            phys_w: u32,
            phys_h: u32,
        ) -> Result<(), RenderError> {
            let _ = self.restore_resources_non_volatile();
            self.frame_seq = self.frame_seq.saturating_add(1);
            let current_frame = self.frame_seq;
            let completed_frame = self.completed_frame_seq;

            let term_family = normalize_terminal_font_family(
                scene
                    .terminal_font_family
                    .as_deref()
                    .unwrap_or(DEFAULT_TERMINAL_FONT_FAMILY),
            );
            let term_family_hash = font_family_style_hash(&term_family);

            'prepare: for attempt in 0..2 {
                self.prepared.clear();
                let scale = scene.scale;

                let mut active_layers = [false; 256];
                for g in &scene.glows {
                    active_layers[usize::from(g.z_layer)] = true;
                }
                for q in &scene.quads {
                    active_layers[usize::from(q.z_layer)] = true;
                }
                for s in &scene.sprites {
                    active_layers[usize::from(s.z_layer)] = true;
                }
                for t in &scene.texts {
                    active_layers[usize::from(t.z_layer)] = true;
                }

                for (layer_idx, &is_active) in active_layers.iter().enumerate() {
                    if !is_active {
                        continue;
                    }
                    let z = layer_idx as u8;

                    // 1. Glows
                    let glow_base = self.prepared.glows.len();
                    for glow in scene.glows.iter().filter(|g| g.z_layer == z) {
                        if let Some(inst) = build_glow_instance(glow, scale, phys_w, phys_h) {
                            self.prepared.glows.push(inst);
                        }
                    }
                    let glow_count = self.prepared.glows.len() - glow_base;
                    if glow_count > 0 {
                        self.prepared.batches.push(DrawBatch::Glows {
                            base: glow_base,
                            count: glow_count,
                        });
                    }

                    // 2. Quads
                    let quad_base = self.prepared.quads.len();
                    for quad in scene.quads.iter().filter(|q| q.z_layer == z) {
                        if let Some(inst) = build_quad_instance(quad, scale, phys_w, phys_h) {
                            self.prepared.quads.push(inst);
                        }
                    }
                    let quad_count = self.prepared.quads.len() - quad_base;
                    if quad_count > 0 {
                        self.prepared.batches.push(DrawBatch::Quads {
                            base: quad_base,
                            count: quad_count,
                        });
                    }

                    // 3. Sprites (batch consecutive atlas sprites per texture generation; dedicated sprites break cleanly)
                    for sprite in scene.sprites.iter().filter(|s| s.z_layer == z) {
                        let Some(dst_rect) = compute_sprite_dst_rect(sprite, scale, phys_w, phys_h)
                        else {
                            continue;
                        };
                        let Some(src_bounds) = resolve_sprite_src_bounds(sprite) else {
                            continue;
                        };
                        let (resolved, rotated) = self.sprite_cache.resolve_or_upload(
                            self.device.as_non_null(),
                            sprite,
                            current_frame,
                            completed_frame,
                            &mut self.pending_uploads,
                        )?;
                        if rotated && attempt == 0 {
                            continue 'prepare;
                        }
                        match resolved {
                            ResolvedSprite::Atlas(tile) => {
                                if let Some(tex_idx) = self
                                    .prepared
                                    .intern_texture(self.sprite_cache.atlas.as_non_null())
                                {
                                    self.prepared.push_atlas_sprite(
                                        build_atlas_sprite_instance(
                                            dst_rect,
                                            tile,
                                            src_bounds,
                                            sprite.flip_x,
                                        ),
                                        tex_idx,
                                    );
                                }
                            }
                            ResolvedSprite::Dedicated(key) => {
                                if let Some(entry) = self.sprite_cache.dedicated.get(&key) {
                                    if let Some(tex_idx) =
                                        self.prepared.intern_texture(entry.texture.as_non_null())
                                    {
                                        let base = self.prepared.sprites.len();
                                        self.prepared.sprites.push(
                                            build_dedicated_sprite_instance(
                                                dst_rect,
                                                sprite.tex_w,
                                                sprite.tex_h,
                                                src_bounds,
                                                sprite.flip_x,
                                            ),
                                        );
                                        self.prepared
                                            .batches
                                            .push(DrawBatch::DedicatedSprite { base, tex_idx });
                                    }
                                }
                            }
                            ResolvedSprite::Oversized => {}
                        }
                    }

                    // 4. Texts (monochrome R8Unorm + color BGRA8Unorm + styled underlines/undercurls)
                    let atlas_ctx = FrameAtlasContext {
                        current_frame,
                        completed_frame,
                        device: self.device.as_non_null(),
                        sel_replace_region: self.selectors.sel_replace_region,
                    };
                    for item in scene.texts.iter().filter(|t| t.z_layer == z) {
                        let Some((mut style, text_box)) =
                            validate_text_item(item, scale, phys_w, phys_h)
                        else {
                            continue;
                        };
                        if let Some(grid_style) = item.cell_grid_style() {
                            style.family_hash = term_family_hash;
                            let cell_advance_px = f64::from(grid_style.cell_advance()) * scale;
                            if !cell_advance_px.is_finite() || cell_advance_px <= 0.0 {
                                continue;
                            }
                            let fg = effective_cell_color(item.color, grid_style.dim);
                            if fg.a == 0 {
                                continue;
                            }
                            let fg_f32 = fg.to_f32_array();
                            let (ascent, descent) =
                                self.text_atlas.font_metrics_for_family(&term_family, style)?;
                            let line_h = ascent + descent;
                            let y_top_baseline = if text_box.rh > line_h {
                                text_box.ry + (text_box.rh - line_h) * 0.5 + ascent
                            } else {
                                text_box.ry + ascent
                            };
                            let overhang =
                                italic_overhang_px(grid_style.italic, text_box.phys_font_size);
                            let base_clip_x0 =
                                (text_box.rx.floor() as i64).clamp(0, i64::from(text_box.phys_w));
                            let base_clip_x1 = ((text_box.rx + text_box.rw).ceil() as i64)
                                .clamp(0, i64::from(text_box.phys_w));
                            let clip_x0_i = (base_clip_x0 - 2).clamp(0, i64::from(text_box.phys_w));
                            let clip_x1_i =
                                (base_clip_x1 + overhang).clamp(0, i64::from(text_box.phys_w));
                            let clip_x0_f = clip_x0_i as f64;
                            let clip_x1_f = clip_x1_i as f64;
                            let (shaped, total_cols) =
                                self.text_atlas.coretext.shape_cell_grid_item(
                                    &term_family,
                                    style.phys_size_tenths,
                                    (text_box.rx, text_box.ry, text_box.rh, cell_advance_px),
                                    item,
                                )?;
                            let mut rotated_mid_run = false;
                            for g in &shaped {
                                let cell_x = text_box.rx
                                    + (g.col as f64) * cell_advance_px
                                    + g.x_offset_px;
                                let span_w = f64::from(g.span_width) * cell_advance_px;
                                if cell_x + span_w + text_box.phys_font_size * 2.0 < clip_x0_f
                                    || cell_x - text_box.phys_font_size * 2.0 > clip_x1_f
                                {
                                    continue;
                                }
                                let (tile, rotated) = self.text_atlas.get_or_upload_shaped(
                                    &term_family,
                                    style,
                                    g,
                                    atlas_ctx,
                                    &mut self.pending_uploads,
                                )?;
                                if rotated && attempt == 0 {
                                    rotated_mid_run = true;
                                    break;
                                }
                                let (y_anchor, glyph_clip_x) = if g.cell_anchored {
                                    (text_box.ry.round(), (base_clip_x0, base_clip_x1))
                                } else {
                                    (y_top_baseline - g.y_offset_px, (clip_x0_i, clip_x1_i))
                                };
                                if let Some(inst) = build_cell_glyph_instance_clipped(
                                    &tile,
                                    cell_x,
                                    y_anchor,
                                    text_box,
                                    glyph_clip_x,
                                    fg_f32,
                                ) {
                                    if tile.is_color {
                                        if let Some(tex_idx) = self
                                            .prepared
                                            .intern_texture(self.text_atlas.color.texture.as_non_null())
                                        {
                                            self.prepared.push_color_text(inst, tex_idx);
                                        }
                                    } else if let Some(tex_idx) = self
                                        .prepared
                                        .intern_texture(self.text_atlas.mono.texture.as_non_null())
                                    {
                                        self.prepared.push_mono_text(inst, tex_idx);
                                    }
                                }
                            }
                            if rotated_mid_run {
                                continue 'prepare;
                            }

                            let deco = compute_cell_decorations(CellDecorationParams {
                                rx: text_box.rx,
                                ry: text_box.ry,
                                rw: text_box.rw,
                                rh: text_box.rh,
                                phys_w: text_box.phys_w,
                                phys_h: text_box.phys_h,
                                scale,
                                ascent,
                                descent,
                                total_cols,
                                cell_advance_px,
                                style: grid_style,
                            });
                            let mono_tex_idx = self
                                .prepared
                                .intern_texture(self.text_atlas.mono.texture.as_non_null());
                            let ul_color = grid_style.effective_underline_color(fg);
                            if ul_color.a > 0 {
                                let ul_f32 = ul_color.to_f32_array();
                                if let Some(tex_idx) = mono_tex_idx {
                                    for stroke in deco.underline_rects {
                                        self.prepared.push_mono_text(
                                            build_solid_text_stroke_instance(stroke, ul_f32),
                                            tex_idx,
                                        );
                                    }
                                }
                                if let Some(wave) = deco.undercurl {
                                    self.prepared
                                        .push_undercurl(build_undercurl_instance(wave, ul_f32));
                                }
                            }
                            if let (Some(strike), Some(tex_idx)) = (deco.strikethrough, mono_tex_idx)
                            {
                                self.prepared.push_mono_text(
                                    build_solid_text_stroke_instance(strike, fg_f32),
                                    tex_idx,
                                );
                            }
                            continue;
                        }

                        // Non-CellGrid monospace UI text (Left/Center/Right): route per-grapheme
                        // through the shared R8Unorm/BGRA8Unorm glyph cache so live counters
                        // reuse cached glyph tiles and color emoji render in full RGB.
                        let fg_f32 = item.color.to_f32_array();
                        let (ascent, descent) = self.text_atlas.font_metrics(style)?;
                        let line_h = ascent + descent;
                        let y_top_baseline = if text_box.rh > line_h {
                            text_box.ry + (text_box.rh - line_h) * 0.5 + ascent
                        } else {
                            text_box.ry + ascent
                        };
                        let clip_x0_f = (text_box.rx.floor() as i64)
                            .clamp(0, i64::from(text_box.phys_w))
                            as f64;
                        let clip_x1_f = ((text_box.rx + text_box.rw).ceil() as i64)
                            .clamp(0, i64::from(text_box.phys_w))
                            as f64;

                        self.prepared.ui_glyph_scratch.clear();
                        let mut total_width = 0.0f64;
                        for cluster in iter_cell_grid_clusters(&item.text) {
                            let (tile, rotated) = self.text_atlas.get_or_upload(
                                style,
                                cluster.grapheme,
                                atlas_ctx,
                                &mut self.pending_uploads,
                            )?;
                            if rotated && attempt == 0 {
                                continue 'prepare;
                            }
                            let tex_ptr = if tile.is_color {
                                self.text_atlas.color.texture.as_non_null()
                            } else {
                                self.text_atlas.mono.texture.as_non_null()
                            };
                            let tex_idx = self.prepared.intern_texture(tex_ptr).unwrap_or(0);
                            total_width += tile.line_width;
                            self.prepared.ui_glyph_scratch.push((tile, tex_idx));
                            if matches!(item.align, TextAlign::Left)
                                && text_box.rx + total_width - text_box.phys_font_size > clip_x1_f
                            {
                                break;
                            }
                        }

                        let mut pen_x = match item.align {
                            TextAlign::Left | TextAlign::CellGrid(_) => text_box.rx,
                            TextAlign::Center => {
                                (text_box.rx + (text_box.rw - total_width) * 0.5).max(text_box.rx)
                            }
                            TextAlign::Right => text_box.rx + text_box.rw - total_width,
                        };
                        for tile_idx in 0..self.prepared.ui_glyph_scratch.len() {
                            let (tile, tex_idx) = self.prepared.ui_glyph_scratch[tile_idx];
                            if tile.width > 0
                                && tile.height > 0
                                && pen_x + tile.line_width + text_box.phys_font_size >= clip_x0_f
                                && pen_x - text_box.phys_font_size <= clip_x1_f
                            {
                                if let Some(inst) = build_cell_glyph_instance(
                                    &tile,
                                    pen_x,
                                    y_top_baseline,
                                    text_box,
                                    fg_f32,
                                ) {
                                    if tile.is_color {
                                        self.prepared.push_color_text(inst, tex_idx);
                                    } else {
                                        self.prepared.push_mono_text(inst, tex_idx);
                                    }
                                }
                            }
                            pen_x += tile.line_width;
                        }
                    }
                }

                break 'prepare;
            }

            self.prepared.pack_staging_buffer(phys_w, phys_h);
            self.last_draw_calls = self.prepared.batches.len();
            Ok(())
        }

        fn encode_pass_into_texture(
            &mut self,
            cmd_buf: NonNull<c_void>,
            target_texture: NonNull<c_void>,
            phys_w: u32,
            phys_h: u32,
            clear_color: ColorRgba,
        ) -> Result<usize, RenderError> {
            // Append queued GPU texture uploads into the same double-buffered staging buffer so
            // `MTLBlitCommandEncoder` copies them in strict GPU command-queue order (zero races).
            let upload_base = if !self.pending_uploads.ops.is_empty() {
                let base = align_vec(&mut self.prepared.staging, 16);
                self.prepared
                    .staging
                    .extend_from_slice(&self.pending_uploads.bytes);
                base
            } else {
                0
            };

            let (slot_idx, buf_ptr) = self.frame_buffers.upload_staging(
                self.device.as_non_null(),
                self.selectors.sel_new_buf_len,
                self.selectors.sel_buf_contents,
                self.selectors.sel_status,
                &self.prepared.staging,
            )?;
            let sel = &self.selectors;

            if !self.pending_uploads.ops.is_empty() {
                // SAFETY: Creates autoreleased `MTLBlitCommandEncoder` guarded by RAII `endEncoding`.
                let blit_ptr = unsafe {
                    msg_send!(cmd_buf, sel.sel_blit_encoder => Option<NonNull<c_void>>)
                }
                .ok_or_else(|| {
                    RenderError::CommandExecution("MTLCommandBuffer blitCommandEncoder nil".into())
                })?;
                let blit = RenderEncoderGuard::new(blit_ptr, sel.sel_end);
                let blit_enc = blit.as_non_null();
                for op in &self.pending_uploads.ops {
                    let src_offset = upload_base.saturating_add(op.src_offset);
                    let bytes_per_image = op.bytes_per_row.saturating_mul(op.rect.height as usize);
                    let size = MtlSize {
                        width: op.rect.width as usize,
                        height: op.rect.height as usize,
                        depth: 1,
                    };
                    let origin = MtlOrigin {
                        x: op.rect.x as usize,
                        y: op.rect.y as usize,
                        z: 0,
                    };
                    // SAFETY: `buf_ptr` covers `src_offset + bytes_per_image`; `op.texture` is retained.
                    unsafe {
                        msg_send!(
                            blit_enc,
                            sel.sel_copy_buf_to_tex,
                            (buf_ptr, NonNull<c_void>),
                            (src_offset, usize),
                            (op.bytes_per_row, usize),
                            (bytes_per_image, usize),
                            (size, MtlSize),
                            (op.texture.as_non_null(), NonNull<c_void>),
                            (0usize, usize),
                            (0usize, usize),
                            (origin, MtlOrigin)
                            => ()
                        );
                    }
                }
                blit.finish();
                self.pending_uploads.clear();
            }

            // SAFETY: Creates autoreleased render pass descriptor and color attachment 0.
            let pass_desc = unsafe {
                msg_send!(sel.pass_desc_cls, sel.sel_pass_desc => Option<NonNull<c_void>>)
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("MTLRenderPassDescriptor returned nil".into())
            })?;
            let pass_atts =
                unsafe { msg_send!(pass_desc, sel.sel_color_atts => Option<NonNull<c_void>>) }
                    .ok_or_else(|| {
                        RenderError::CommandExecution(
                            "render pass colorAttachments returned nil".into(),
                        )
                    })?;
            let pass_att0 = unsafe {
                msg_send!(pass_atts, sel.sel_subscript, (0usize, usize) => Option<NonNull<c_void>>)
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("render pass colorAttachments[0] returned nil".into())
            })?;

            let ca = f64::from(clear_color.a) / 255.0;
            let clear = MtlClearColor {
                red: (f64::from(clear_color.r) / 255.0) * ca,
                green: (f64::from(clear_color.g) / 255.0) * ca,
                blue: (f64::from(clear_color.b) / 255.0) * ca,
                alpha: ca,
            };
            // SAFETY: Valid color attachment descriptor and target `MTLTexture`.
            unsafe {
                msg_send!(pass_att0, sel.sel_set_tex, (target_texture, NonNull<c_void>) => ());
                msg_send!(pass_att0, sel.sel_set_load, (MTL_LOAD_ACTION_CLEAR, usize) => ());
                msg_send!(pass_att0, sel.sel_set_store, (MTL_STORE_ACTION_STORE, usize) => ());
                msg_send!(pass_att0, sel.sel_set_clear, (clear, MtlClearColor) => ());
            }

            // SAFETY: Creates autoreleased `MTLRenderCommandEncoder` wrapped by RAII `endEncoding` guard.
            let encoder_ptr = unsafe {
                msg_send!(cmd_buf, sel.sel_encoder, (pass_desc, NonNull<c_void>) => Option<NonNull<c_void>>)
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("renderCommandEncoderWithDescriptor nil".into())
            })?;
            let encoder = RenderEncoderGuard::new(encoder_ptr, sel.sel_end);

            let viewport = MtlViewport {
                origin_x: 0.0,
                origin_y: 0.0,
                width: f64::from(phys_w),
                height: f64::from(phys_h),
                znear: 0.0,
                zfar: 1.0,
            };

            let enc = encoder.as_non_null();
            // SAFETY: Valid encoder, pipeline states, textures, sampler, and 256-byte-aligned buffer offsets.
            unsafe {
                msg_send!(enc, sel.sel_set_viewport, (viewport, MtlViewport) => ());
                msg_send!(enc, sel.sel_set_vbuf, (buf_ptr, NonNull<c_void>), (0usize, usize), (0usize, usize) => ());
                msg_send!(enc, sel.sel_set_fsamp, (self.nearest_sampler.as_non_null(), NonNull<c_void>), (0usize, usize) => ());

                for batch in &self.prepared.batches {
                    match *batch {
                        DrawBatch::Glows { base, count } => {
                            msg_send!(enc, sel.sel_set_pso, (self.glow_pso.as_non_null(), NonNull<c_void>) => ());
                            msg_send!(enc, sel.sel_set_vbuf, (buf_ptr, NonNull<c_void>), (self.prepared.glow_offset, usize), (1usize, usize) => ());
                            msg_send!(
                                enc,
                                sel.sel_draw_instanced,
                                (MTL_PRIMITIVE_TYPE_TRIANGLE, usize),
                                (0usize, usize),
                                (6usize, usize),
                                (count, usize),
                                (base, usize)
                                => ()
                            );
                        }
                        DrawBatch::Quads { base, count } => {
                            msg_send!(enc, sel.sel_set_pso, (self.quad_pso.as_non_null(), NonNull<c_void>) => ());
                            msg_send!(enc, sel.sel_set_vbuf, (buf_ptr, NonNull<c_void>), (self.prepared.quad_offset, usize), (1usize, usize) => ());
                            msg_send!(enc, sel.sel_set_fbuf, (buf_ptr, NonNull<c_void>), (self.prepared.quad_offset, usize), (1usize, usize) => ());
                            msg_send!(
                                enc,
                                sel.sel_draw_instanced,
                                (MTL_PRIMITIVE_TYPE_TRIANGLE, usize),
                                (0usize, usize),
                                (6usize, usize),
                                (count, usize),
                                (base, usize)
                                => ()
                            );
                        }
                        DrawBatch::AtlasSprites {
                            base,
                            count,
                            tex_idx,
                        } => {
                            if let Some(tex) = self.prepared.frame_textures.get(tex_idx) {
                                msg_send!(enc, sel.sel_set_pso, (self.sprite_pso.as_non_null(), NonNull<c_void>) => ());
                                msg_send!(enc, sel.sel_set_vbuf, (buf_ptr, NonNull<c_void>), (self.prepared.sprite_offset, usize), (1usize, usize) => ());
                                msg_send!(enc, sel.sel_set_ftex, (tex.as_non_null(), NonNull<c_void>), (0usize, usize) => ());
                                msg_send!(
                                    enc,
                                    sel.sel_draw_instanced,
                                    (MTL_PRIMITIVE_TYPE_TRIANGLE, usize),
                                    (0usize, usize),
                                    (6usize, usize),
                                    (count, usize),
                                    (base, usize)
                                    => ()
                                );
                            }
                        }
                        DrawBatch::DedicatedSprite { base, tex_idx } => {
                            if let Some(tex) = self.prepared.frame_textures.get(tex_idx) {
                                msg_send!(enc, sel.sel_set_pso, (self.sprite_pso.as_non_null(), NonNull<c_void>) => ());
                                msg_send!(enc, sel.sel_set_vbuf, (buf_ptr, NonNull<c_void>), (self.prepared.sprite_offset, usize), (1usize, usize) => ());
                                msg_send!(enc, sel.sel_set_ftex, (tex.as_non_null(), NonNull<c_void>), (0usize, usize) => ());
                                msg_send!(
                                    enc,
                                    sel.sel_draw_instanced,
                                    (MTL_PRIMITIVE_TYPE_TRIANGLE, usize),
                                    (0usize, usize),
                                    (6usize, usize),
                                    (1usize, usize),
                                    (base, usize)
                                    => ()
                                );
                            }
                        }
                        DrawBatch::Texts {
                            base,
                            count,
                            tex_idx,
                        } => {
                            if let Some(tex) = self.prepared.frame_textures.get(tex_idx) {
                                msg_send!(enc, sel.sel_set_pso, (self.text_pso.as_non_null(), NonNull<c_void>) => ());
                                msg_send!(enc, sel.sel_set_vbuf, (buf_ptr, NonNull<c_void>), (self.prepared.text_offset, usize), (1usize, usize) => ());
                                msg_send!(enc, sel.sel_set_ftex, (tex.as_non_null(), NonNull<c_void>), (0usize, usize) => ());
                                msg_send!(
                                    enc,
                                    sel.sel_draw_instanced,
                                    (MTL_PRIMITIVE_TYPE_TRIANGLE, usize),
                                    (0usize, usize),
                                    (6usize, usize),
                                    (count, usize),
                                    (base, usize)
                                    => ()
                                );
                            }
                        }
                        DrawBatch::ColorTexts {
                            base,
                            count,
                            tex_idx,
                        } => {
                            if let Some(tex) = self.prepared.frame_textures.get(tex_idx) {
                                msg_send!(enc, sel.sel_set_pso, (self.color_text_pso.as_non_null(), NonNull<c_void>) => ());
                                msg_send!(enc, sel.sel_set_vbuf, (buf_ptr, NonNull<c_void>), (self.prepared.color_text_offset, usize), (1usize, usize) => ());
                                msg_send!(enc, sel.sel_set_ftex, (tex.as_non_null(), NonNull<c_void>), (0usize, usize) => ());
                                msg_send!(
                                    enc,
                                    sel.sel_draw_instanced,
                                    (MTL_PRIMITIVE_TYPE_TRIANGLE, usize),
                                    (0usize, usize),
                                    (6usize, usize),
                                    (count, usize),
                                    (base, usize)
                                    => ()
                                );
                            }
                        }
                        DrawBatch::Undercurls { base, count } => {
                            msg_send!(enc, sel.sel_set_pso, (self.undercurl_pso.as_non_null(), NonNull<c_void>) => ());
                            msg_send!(enc, sel.sel_set_vbuf, (buf_ptr, NonNull<c_void>), (self.prepared.undercurl_offset, usize), (1usize, usize) => ());
                            msg_send!(
                                enc,
                                sel.sel_draw_instanced,
                                (MTL_PRIMITIVE_TYPE_TRIANGLE, usize),
                                (0usize, usize),
                                (6usize, usize),
                                (count, usize),
                                (base, usize)
                                => ()
                            );
                        }
                    }
                }
            }

            encoder.finish();
            Ok(slot_idx)
        }

        /// Encodes and presents `scene` directly onto a live `CAMetalLayer` without blocking on
        /// GPU completion (`prepare_scene` -> `nextDrawable` -> encode -> `presentDrawable:` -> `commit`).
        pub fn present_to_metal_layer(
            &mut self,
            metal_layer: NonNull<c_void>,
            scene: &RenderScene,
        ) -> Result<bool, RenderError> {
            self.present_to_metal_layer_with_transaction(metal_layer, scene, false)
        }

        /// Encodes and presents `scene` onto `metal_layer`, honoring Apple's
        /// `CAMetalLayer.presentsWithTransaction` contract (`#350`):
        /// - When `presents_with_transaction` is `true` (live window resize inside a CoreAnimation
        ///   transaction), commits, waits until scheduled, and calls `-[CAMetalDrawable present]`.
        /// - When `false` (normal steady state), uses non-blocking `presentDrawable:` + `commit`.
        pub fn present_to_metal_layer_with_transaction(
            &mut self,
            metal_layer: NonNull<c_void>,
            scene: &RenderScene,
            presents_with_transaction: bool,
        ) -> Result<bool, RenderError> {
            let (phys_w, phys_h) = scene.physical_dimensions()?;
            let _pool = AutoreleasePool::push();

            self.poll_completed_gpu_timings();
            self.prepare_scene(scene, phys_w, phys_h)?;

            // SAFETY: `metal_layer` is a valid `CAMetalLayer*`; `nextDrawable` is autoreleased inside `_pool`.
            let Some(drawable) = (unsafe {
                msg_send!(metal_layer, self.selectors.sel_next_drawable => Option<NonNull<c_void>>)
            }) else {
                // No GPU work was submitted for `self.frame_seq`; advance completion if idle so
                // skipped frames never stall retired texture reclamation.
                if self.pending_cmd_bufs.is_empty() && self.frame_seq > self.completed_frame_seq {
                    self.completed_frame_seq = self.frame_seq;
                    self.text_atlas.reclaim_retired(self.completed_frame_seq);
                    self.sprite_cache.reclaim_retired(self.completed_frame_seq);
                }
                return Ok(false);
            };
            // SAFETY: `-[id<CAMetalDrawable> texture]` returns the drawable's `id<MTLTexture>`.
            let target_texture = unsafe {
                msg_send!(drawable, self.selectors.sel_drawable_texture => Option<NonNull<c_void>>)
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("CAMetalDrawable texture returned nil".into())
            })?;

            // SAFETY: Creates an autoreleased `MTLCommandBuffer` on the owned queue.
            let cmd_buf = unsafe {
                msg_send!(
                    self.command_queue.as_non_null(),
                    self.selectors.sel_cmd_buf => Option<NonNull<c_void>>
                )
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("MTLCommandQueue commandBuffer returned nil".into())
            })?;

            let slot_idx = self.encode_pass_into_texture(
                cmd_buf,
                target_texture,
                phys_w,
                phys_h,
                scene.clear_color,
            )?;
            self.frame_buffers.mark_in_flight(slot_idx, cmd_buf);

            // Drain any buffers that completed during prepare/encode. Never drop an uncompleted
            // handle silently (which would freeze `completed_frame_seq` and leak retired VRAM);
            // only apply backpressure if >16 uncompleted frames somehow backlog without vsync.
            self.poll_completed_gpu_timings();
            if self.pending_cmd_bufs.len() >= MAX_PENDING_CMD_BUFS * 4 {
                if let Some((oldest_seq, oldest_cmd)) = self.pending_cmd_bufs.pop_front() {
                    // SAFETY: Valid retained `id<MTLCommandBuffer>`.
                    unsafe { msg_send!(oldest_cmd.as_non_null(), self.selectors.sel_wait => ()) };
                    self.atlas_wait_stalls = self.atlas_wait_stalls.saturating_add(1);
                    if oldest_seq > self.completed_frame_seq {
                        self.completed_frame_seq = oldest_seq;
                    }
                    self.record_cmd_buf_gpu_time(oldest_cmd.as_non_null());
                    self.text_atlas.reclaim_retired(self.completed_frame_seq);
                    self.sprite_cache.reclaim_retired(self.completed_frame_seq);
                }
            }
            if let Some(retained_cmd) = OwnedObjc::retain(cmd_buf) {
                self.pending_cmd_bufs
                    .push_back((self.frame_seq, retained_cmd));
            }

            if presents_with_transaction {
                // SAFETY: Apple `CAMetalLayer.presentsWithTransaction = YES` requires committing,
                // waiting until scheduled, and presenting the drawable synchronously in the
                // active CoreAnimation transaction (never `presentDrawable:`).
                unsafe {
                    msg_send!(cmd_buf, self.selectors.sel_commit => ());
                    msg_send!(cmd_buf, self.selectors.sel_wait_scheduled => ());
                    msg_send!(drawable, self.selectors.sel_drawable_present => ());
                }
            } else {
                // SAFETY: Schedules async presentation and non-blocking GPU submission.
                unsafe {
                    msg_send!(cmd_buf, self.selectors.sel_present, (drawable, NonNull<c_void>) => ());
                    msg_send!(cmd_buf, self.selectors.sel_commit => ());
                }
            }

            Ok(true)
        }

        /// Renders `scene` into a reusable offscreen `MTLTexture` (`BGRA8Unorm`) on the real
        /// Apple Silicon GPU, optionally reading back RGBA8 pixels for headless verification.
        pub fn render_to_offscreen_texture(
            &mut self,
            scene: &RenderScene,
        ) -> Result<(RenderedFrame, OffscreenGpuTimings), RenderError> {
            let (phys_w, phys_h) = scene.physical_dimensions()?;
            let _pool = AutoreleasePool::push();

            let timings_res = self.render_to_offscreen_texture_no_readback(scene);
            // Release offscreen readback texture unconditionally (including error paths) so idle
            // captures retain 0 extra VRAM.
            let offscreen = self.offscreen_texture.take();
            let timings = timings_res?;
            let texture = offscreen
                .as_ref()
                .map(|(_, _, tex)| tex.as_non_null())
                .ok_or_else(|| {
                    RenderError::CommandExecution("offscreen texture missing after render".into())
                })?;

            let rgba_pixels =
                readback_bgra_as_rgba(texture, self.selectors.sel_get_bytes, phys_w, phys_h);
            let render_ms = (timings.encode_submit_us + timings.gpu_wait_us) / 1000;

            Ok((
                RenderedFrame {
                    width: phys_w,
                    height: phys_h,
                    logical_width: scene.logical_width,
                    logical_height: scene.logical_height,
                    scale: scene.scale,
                    rgba_pixels,
                    render_ms,
                    backend: RenderBackendInfo {
                        device_name: self.device_name.clone(),
                        activation_policy: ActivationPolicy::Prohibited,
                    },
                },
                timings,
            ))
        }

        /// Renders `scene` onto the reusable offscreen `MTLTexture` and waits for GPU completion
        /// without performing CPU pixel readback, returning separate CPU encode+submit and GPU wait timings.
        pub fn render_to_offscreen_texture_no_readback(
            &mut self,
            scene: &RenderScene,
        ) -> Result<OffscreenGpuTimings, RenderError> {
            let (phys_w, phys_h) = scene.physical_dimensions()?;
            let _pool = AutoreleasePool::push();

            let needs_new_tex = !matches!(
                self.offscreen_texture,
                Some((w, h, _)) if w == phys_w && h == phys_h
            );
            if needs_new_tex {
                let tex = create_2d_texture(
                    self.device.as_non_null(),
                    MTL_PIXEL_FORMAT_BGRA8_UNORM,
                    phys_w,
                    phys_h,
                    MTL_TEXTURE_USAGE_RENDER_TARGET | MTL_TEXTURE_USAGE_SHADER_READ,
                )?;
                self.offscreen_texture = Some((phys_w, phys_h, tex));
            }
            let target_texture = self
                .offscreen_texture
                .as_ref()
                .map(|(_, _, tex)| tex.as_non_null())
                .ok_or_else(|| {
                    RenderError::CommandExecution("offscreen texture allocation missing".into())
                })?;

            let encode_started = Instant::now();
            self.prepare_scene(scene, phys_w, phys_h)?;

            // SAFETY: Creates autoreleased `MTLCommandBuffer`.
            let cmd_buf = unsafe {
                msg_send!(
                    self.command_queue.as_non_null(),
                    self.selectors.sel_cmd_buf => Option<NonNull<c_void>>
                )
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("MTLCommandQueue commandBuffer returned nil".into())
            })?;

            let slot_idx = self.encode_pass_into_texture(
                cmd_buf,
                target_texture,
                phys_w,
                phys_h,
                scene.clear_color,
            )?;
            self.frame_buffers.mark_in_flight(slot_idx, cmd_buf);

            // SAFETY: Commits command buffer to the Metal queue.
            unsafe {
                msg_send!(cmd_buf, self.selectors.sel_commit => ());
            }
            let encode_submit_us =
                u64::try_from(encode_started.elapsed().as_micros()).unwrap_or(u64::MAX);

            let wait_started = Instant::now();
            // SAFETY: Blocks until GPU finishes executing offscreen render pass.
            unsafe {
                msg_send!(cmd_buf, self.selectors.sel_wait => ());
            }
            let gpu_wait_us = u64::try_from(wait_started.elapsed().as_micros()).unwrap_or(u64::MAX);

            // SAFETY: Reads terminal command buffer status.
            let status: usize = unsafe { msg_send!(cmd_buf, self.selectors.sel_status => usize) };
            if status != MTL_COMMAND_BUFFER_STATUS_COMPLETED {
                // SAFETY: Reads optional `NSError*`.
                let err = unsafe {
                    msg_send!(cmd_buf, self.selectors.sel_error => Option<NonNull<c_void>>)
                };
                return Err(RenderError::CommandExecution(format!(
                    "command buffer status {status}: {}",
                    describe_nserror(err)
                )));
            }
            self.poll_completed_gpu_timings();
            if self.pending_cmd_bufs.is_empty() && self.frame_seq > self.completed_frame_seq {
                self.completed_frame_seq = self.frame_seq;
                self.text_atlas.reclaim_retired(self.completed_frame_seq);
                self.sprite_cache.reclaim_retired(self.completed_frame_seq);
            }
            self.record_cmd_buf_gpu_time(cmd_buf);

            Ok(OffscreenGpuTimings {
                encode_submit_us,
                gpu_wait_us,
                gpu_hardware_ms: self.last_gpu_ms,
                draw_calls: self.last_draw_calls,
            })
        }
    }

    impl MuxRenderTarget for MetalSceneRenderer {
        fn render_frame(&mut self, scene: &RenderScene) -> Result<RenderedFrame, RenderError> {
            self.render_to_offscreen_texture(scene)
                .map(|(frame, _)| frame)
        }

        fn backend_name(&self) -> &str {
            self.device_name()
        }
    }

    fn compile_shader_library(device: NonNull<c_void>) -> Result<OwnedObjc, RenderError> {
        let source_ns = rust_to_nsstring(SCENE_MSL_SOURCE)?;
        let sel_new_lib = get_sel(c"newLibraryWithSource:options:error:")?;
        let mut lib_err: Option<NonNull<c_void>> = None;
        // SAFETY: Valid `MTLDevice` and `NSString*` MSL source.
        let lib_ptr = unsafe {
            msg_send!(
                device,
                sel_new_lib,
                (source_ns, NonNull<c_void>),
                (None, Option<NonNull<c_void>>),
                (&raw mut lib_err, *mut Option<NonNull<c_void>>)
                => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| RenderError::ShaderCompilation(describe_nserror(lib_err)))?;
        Ok(OwnedObjc::from_owned(lib_ptr))
    }

    fn build_pipeline(
        device: NonNull<c_void>,
        library: NonNull<c_void>,
        vert_fn_name: &str,
        frag_fn_name: &str,
        pixel_format: usize,
    ) -> Result<OwnedObjc, RenderError> {
        let sel_new_fn = get_sel(c"newFunctionWithName:")?;
        let vert_name = rust_to_nsstring(vert_fn_name)?;
        let frag_name = rust_to_nsstring(frag_fn_name)?;

        // SAFETY: `newFunctionWithName:` returns owned (+1) `id<MTLFunction>`.
        let vert_ptr = unsafe {
            msg_send!(library, sel_new_fn, (vert_name, NonNull<c_void>) => Option<NonNull<c_void>>)
        }
        .ok_or_else(|| {
            RenderError::ShaderCompilation(format!("missing MSL vertex function '{vert_fn_name}'"))
        })?;
        let vert_fn = OwnedObjc::from_owned(vert_ptr);

        let frag_ptr = unsafe {
            msg_send!(library, sel_new_fn, (frag_name, NonNull<c_void>) => Option<NonNull<c_void>>)
        }
        .ok_or_else(|| {
            RenderError::ShaderCompilation(format!(
                "missing MSL fragment function '{frag_fn_name}'"
            ))
        })?;
        let frag_fn = OwnedObjc::from_owned(frag_ptr);

        let desc_cls = get_class(c"MTLRenderPipelineDescriptor")?;
        let sel_new = get_sel(c"new")?;
        let desc_ptr = unsafe { msg_send!(desc_cls, sel_new => Option<NonNull<c_void>>) }
            .ok_or_else(|| {
                RenderError::ShaderCompilation(
                    "MTLRenderPipelineDescriptor new returned nil".into(),
                )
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
        let sel_new_pso = get_sel(c"newRenderPipelineStateWithDescriptor:error:")?;

        // SAFETY: Configures premultiplied-alpha blending (`One`, `OneMinusSourceAlpha`) on attachment 0.
        let att0 = unsafe {
            msg_send!(desc.as_non_null(), sel_set_vert, (vert_fn.as_non_null(), NonNull<c_void>) => ());
            msg_send!(desc.as_non_null(), sel_set_frag, (frag_fn.as_non_null(), NonNull<c_void>) => ());
            let atts = msg_send!(desc.as_non_null(), sel_color_atts => Option<NonNull<c_void>>)
                .ok_or_else(|| {
                    RenderError::ShaderCompilation("pipeline colorAttachments returned nil".into())
                })?;
            msg_send!(atts, sel_subscript, (0usize, usize) => Option<NonNull<c_void>>).ok_or_else(
                || {
                    RenderError::ShaderCompilation(
                        "pipeline colorAttachments[0] returned nil".into(),
                    )
                },
            )?
        };

        // SAFETY: Valid `MTLRenderPipelineColorAttachmentDescriptor`.
        unsafe {
            msg_send!(att0, sel_set_pf, (pixel_format, usize) => ());
            msg_send!(att0, sel_set_blend, (1i8, i8) => ());
            msg_send!(att0, sel_rgb_op, (MTL_BLEND_OPERATION_ADD, usize) => ());
            msg_send!(att0, sel_alpha_op, (MTL_BLEND_OPERATION_ADD, usize) => ());
            msg_send!(att0, sel_src_rgb, (MTL_BLEND_FACTOR_ONE, usize) => ());
            msg_send!(att0, sel_src_alpha, (MTL_BLEND_FACTOR_ONE, usize) => ());
            msg_send!(att0, sel_dst_rgb, (MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA, usize) => ());
            msg_send!(att0, sel_dst_alpha, (MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA, usize) => ());
        }

        let mut pso_err: Option<NonNull<c_void>> = None;
        // SAFETY: Valid device and pipeline descriptor; returns owned (+1) `id<MTLRenderPipelineState>`.
        let pso_ptr = unsafe {
            msg_send!(
                device,
                sel_new_pso,
                (desc.as_non_null(), NonNull<c_void>),
                (&raw mut pso_err, *mut Option<NonNull<c_void>>)
                => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| RenderError::ShaderCompilation(describe_nserror(pso_err)))?;
        Ok(OwnedObjc::from_owned(pso_ptr))
    }

    fn create_nearest_sampler(device: NonNull<c_void>) -> Result<OwnedObjc, RenderError> {
        let cls = get_class(c"MTLSamplerDescriptor")?;
        let sel_new = get_sel(c"new")?;
        let sel_min = get_sel(c"setMinFilter:")?;
        let sel_mag = get_sel(c"setMagFilter:")?;
        let sel_s = get_sel(c"setSAddressMode:")?;
        let sel_t = get_sel(c"setTAddressMode:")?;
        let sel_build = get_sel(c"newSamplerStateWithDescriptor:")?;

        // SAFETY: Creates owned `MTLSamplerDescriptor` configured for crisp nearest-neighbor pixel art.
        let desc_ptr =
            unsafe { msg_send!(cls, sel_new => Option<NonNull<c_void>>) }.ok_or_else(|| {
                RenderError::CommandExecution("MTLSamplerDescriptor new returned nil".into())
            })?;
        let desc = OwnedObjc::from_owned(desc_ptr);
        unsafe {
            msg_send!(desc.as_non_null(), sel_min, (MTL_SAMPLER_FILTER_NEAREST, usize) => ());
            msg_send!(desc.as_non_null(), sel_mag, (MTL_SAMPLER_FILTER_NEAREST, usize) => ());
            msg_send!(desc.as_non_null(), sel_s, (MTL_SAMPLER_ADDRESS_CLAMP_TO_EDGE, usize) => ());
            msg_send!(desc.as_non_null(), sel_t, (MTL_SAMPLER_ADDRESS_CLAMP_TO_EDGE, usize) => ());
        }
        let samp_ptr = unsafe {
            msg_send!(
                device,
                sel_build,
                (desc.as_non_null(), NonNull<c_void>)
                => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| {
            RenderError::CommandExecution("MTLDevice newSamplerStateWithDescriptor nil".into())
        })?;
        Ok(OwnedObjc::from_owned(samp_ptr))
    }

    fn create_2d_texture(
        device: NonNull<c_void>,
        pixel_format: usize,
        width: u32,
        height: u32,
        usage: usize,
    ) -> Result<OwnedObjc, RenderError> {
        let tex_desc_cls = get_class(c"MTLTextureDescriptor")?;
        let sel_tex_2d = get_sel(c"texture2DDescriptorWithPixelFormat:width:height:mipmapped:")?;
        let sel_set_usage = get_sel(c"setUsage:")?;
        let sel_set_storage = get_sel(c"setStorageMode:")?;
        let sel_new_tex = get_sel(c"newTextureWithDescriptor:")?;

        // SAFETY: Valid non-zero texture descriptor parameters.
        let tex_desc = unsafe {
            msg_send!(
                tex_desc_cls,
                sel_tex_2d,
                (pixel_format, usize),
                (width as usize, usize),
                (height as usize, usize),
                (0i8, i8)
                => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| {
            RenderError::CommandExecution("MTLTextureDescriptor factory returned nil".into())
        })?;

        // SAFETY: Unified-memory shared storage allows zero-staging `replaceRegion:` and readback.
        unsafe {
            msg_send!(tex_desc, sel_set_usage, (usage, usize) => ());
            msg_send!(tex_desc, sel_set_storage, (MTL_STORAGE_MODE_SHARED, usize) => ());
        }

        let tex_ptr = unsafe {
            msg_send!(
                device,
                sel_new_tex,
                (tex_desc, NonNull<c_void>)
                => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| {
            RenderError::CommandExecution("MTLDevice newTextureWithDescriptor failed".into())
        })?;
        Ok(OwnedObjc::from_owned(tex_ptr))
    }

    #[derive(Clone, Copy)]
    struct TextureUploadRect {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    }

    fn upload_texture_region(
        texture: NonNull<c_void>,
        sel_replace_region: NonNull<c_void>,
        rect: TextureUploadRect,
        bytes: &[u8],
        bytes_per_row: usize,
    ) {
        if rect.width == 0 || rect.height == 0 || bytes.is_empty() {
            return;
        }
        let region = MtlRegion {
            origin: MtlOrigin {
                x: rect.x as usize,
                y: rect.y as usize,
                z: 0,
            },
            size: MtlSize {
                width: rect.width as usize,
                height: rect.height as usize,
                depth: 1,
            },
        };
        // SAFETY: `bytes` covers at least `bytes_per_row * rect.height` valid bytes for `region`.
        unsafe {
            msg_send!(
                texture,
                sel_replace_region,
                (region, MtlRegion),
                (0usize, usize),
                (bytes.as_ptr().cast::<c_void>(), *const c_void),
                (bytes_per_row, usize)
                => ()
            );
        }
    }

    fn readback_bgra_as_rgba(
        texture: NonNull<c_void>,
        sel_get_bytes: NonNull<c_void>,
        phys_w: u32,
        phys_h: u32,
    ) -> Vec<u8> {
        let bytes_per_row = (phys_w as usize).saturating_mul(4);
        let total_bytes = bytes_per_row.saturating_mul(phys_h as usize);
        let mut pixels = vec![0u8; total_bytes];
        let region = MtlRegion {
            origin: MtlOrigin { x: 0, y: 0, z: 0 },
            size: MtlSize {
                width: phys_w as usize,
                height: phys_h as usize,
                depth: 1,
            },
        };
        // SAFETY: `pixels` holds exact `bytes_per_row * phys_h` bytes matching `region`.
        unsafe {
            msg_send!(
                texture,
                sel_get_bytes,
                (pixels.as_mut_ptr().cast::<c_void>(), *mut c_void),
                (bytes_per_row, usize),
                (region, MtlRegion),
                (0usize, usize)
                => ()
            );
        }
        // Convert BGRA8Unorm -> RGBA8 in place for CPU `RenderedFrame` parity checks.
        for px in pixels.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        pixels
    }

    fn build_glow_instance(
        glow: &SceneGlow,
        scale: f64,
        phys_w: u32,
        phys_h: u32,
    ) -> Option<GlowInstance> {
        if !glow.x.is_finite()
            || !glow.y.is_finite()
            || !glow.radius.is_finite()
            || glow.radius <= 0.0
        {
            return None;
        }
        if glow.inner_color.a == 0 && glow.mid_color.a == 0 && glow.outer_color.a == 0 {
            return None;
        }
        let cx = glow.x * scale;
        let cy = glow.y * scale;
        let rad = glow.radius * scale;
        if !cx.is_finite() || !cy.is_finite() || !rad.is_finite() || rad < 0.5 {
            return None;
        }
        let pw_f = f64::from(phys_w);
        let ph_f = f64::from(phys_h);
        if cx + rad <= 0.0 || cy + rad <= 0.0 || cx - rad >= pw_f || cy - rad >= ph_f {
            return None;
        }
        Some(GlowInstance {
            center_rad: [cx as f32, cy as f32, rad as f32, 0.0],
            inner_color: glow.inner_color.to_f32_array(),
            mid_color: glow.mid_color.to_f32_array(),
            outer_color: glow.outer_color.to_f32_array(),
        })
    }

    fn build_quad_instance(
        quad: &SceneQuad,
        scale: f64,
        phys_w: u32,
        phys_h: u32,
    ) -> Option<QuadInstance> {
        if !quad.x.is_finite()
            || !quad.y.is_finite()
            || !quad.width.is_finite()
            || !quad.height.is_finite()
            || quad.width <= 0.0
            || quad.height <= 0.0
        {
            return None;
        }
        let qx0 = (quad.x * scale).round();
        let qy0 = (quad.y * scale).round();
        let qx1 = ((quad.x + quad.width) * scale).round();
        let qy1 = ((quad.y + quad.height) * scale).round();
        if qx1 <= qx0 || qy1 <= qy0 {
            return None;
        }

        let r_px = if quad.corner_radius > 0.0 && quad.corner_radius.is_finite() {
            (quad.corner_radius * scale).round().max(0.0)
        } else {
            0.0
        };

        let max_bw = (qx1 - qx0).max(qy1 - qy0).max(1.0);
        let (bw_px, border_color) = if quad.border_width > 0.0 && quad.border_width.is_finite() {
            if let Some(bc) = quad.border_color.filter(|c| c.a > 0) {
                (
                    (quad.border_width * scale).round().clamp(1.0, max_bw),
                    bc.to_f32_array(),
                )
            } else {
                (0.0, [0.0; 4])
            }
        } else {
            (0.0, [0.0; 4])
        };

        let (ow_px, outer_outline_color) =
            if quad.outer_outline_width > 0.0 && quad.outer_outline_width.is_finite() {
                if let Some(oc) = quad.outer_outline_color.filter(|c| c.a > 0) {
                    (
                        (quad.outer_outline_width * scale).round().max(1.0),
                        oc.to_f32_array(),
                    )
                } else {
                    (0.0, [0.0; 4])
                }
            } else {
                (0.0, [0.0; 4])
            };

        let sdx_px = if quad.shadow_dx.is_finite() {
            (quad.shadow_dx * scale).round()
        } else {
            0.0
        };
        let sdy_px = if quad.shadow_dy.is_finite() {
            (quad.shadow_dy * scale).round()
        } else {
            0.0
        };
        let hard_alpha = if quad.shadow_alpha > 0 && (sdx_px != 0.0 || sdy_px != 0.0) {
            f32::from(quad.shadow_alpha) / 255.0
        } else {
            0.0
        };

        let (soft_blur_px, soft_y_off_px, soft_shadow_color) =
            if quad.soft_shadow_blur > 0.0 && quad.soft_shadow_blur.is_finite() {
                if let Some(sc) = quad.soft_shadow_color.filter(|c| c.a > 0) {
                    let blur_pt = quad.soft_shadow_blur.min(32.0);
                    let y_off_pt = (blur_pt * 0.3).min(6.0);
                    (blur_pt * scale, y_off_pt * scale, sc.to_f32_array())
                } else {
                    (0.0, 0.0, [0.0; 4])
                }
            } else {
                (0.0, 0.0, [0.0; 4])
            };

        let bevel_tl_color = quad
            .bevel_top_left
            .filter(|c| c.a > 0)
            .map_or([0.0; 4], ColorRgba::to_f32_array);
        let bevel_br_color = quad
            .bevel_bottom_right
            .filter(|c| c.a > 0)
            .map_or([0.0; 4], ColorRgba::to_f32_array);
        let bevel_px = if bevel_tl_color[3] > 0.0 || bevel_br_color[3] > 0.0 {
            (2.0 * scale).round().max(1.0)
        } else {
            0.0
        };

        let mut bx0 = qx0;
        let mut by0 = qy0;
        let mut bx1 = qx1;
        let mut by1 = qy1;

        if ow_px > 0.0 {
            bx0 = bx0.min(qx0 - ow_px);
            by0 = by0.min(qy0 - ow_px);
            bx1 = bx1.max(qx1 + ow_px);
            by1 = by1.max(qy1 + ow_px);
        }
        if hard_alpha > 0.0 {
            bx0 = bx0.min(qx0 + sdx_px);
            by0 = by0.min(qy0 + sdy_px);
            bx1 = bx1.max(qx1 + sdx_px);
            by1 = by1.max(qy1 + sdy_px);
        }
        if soft_blur_px > 0.0 {
            let pad = (soft_blur_px * 0.55).ceil() + 1.0;
            bx0 = bx0.min(qx0 - pad);
            by0 = by0.min(qy0 + soft_y_off_px - pad);
            bx1 = bx1.max(qx1 + pad);
            by1 = by1.max(qy1 + soft_y_off_px + pad);
        }

        let pw_f = f64::from(phys_w);
        let ph_f = f64::from(phys_h);
        bx0 = bx0.clamp(0.0, pw_f);
        by0 = by0.clamp(0.0, ph_f);
        bx1 = bx1.clamp(0.0, pw_f);
        by1 = by1.clamp(0.0, ph_f);
        if bx1 <= bx0 || by1 <= by0 {
            return None;
        }

        Some(QuadInstance {
            bounds: [bx0 as f32, by0 as f32, bx1 as f32, by1 as f32],
            rect: [qx0 as f32, qy0 as f32, qx1 as f32, qy1 as f32],
            geom: [r_px as f32, bw_px as f32, ow_px as f32, bevel_px as f32],
            shadow: [
                sdx_px as f32,
                sdy_px as f32,
                hard_alpha,
                soft_blur_px as f32,
            ],
            shadow_extra: [soft_y_off_px as f32, 0.0, 0.0, 0.0],
            fill_color: quad.color.to_f32_array(),
            border_color,
            outer_outline_color,
            bevel_tl_color,
            bevel_br_color,
            soft_shadow_color,
        })
    }

    fn compute_sprite_dst_rect(
        sprite: &SceneSprite,
        scale: f64,
        phys_w: u32,
        phys_h: u32,
    ) -> Option<[f32; 4]> {
        if sprite.tex_w == 0 || sprite.tex_h == 0 {
            return None;
        }
        let expected_len = (sprite.tex_w as usize)
            .checked_mul(sprite.tex_h as usize)
            .and_then(|n| n.checked_mul(4))?;
        if sprite.rgba_pixels.len() < expected_len {
            return None;
        }
        if !sprite.x.is_finite()
            || !sprite.y.is_finite()
            || !sprite.width.is_finite()
            || !sprite.height.is_finite()
            || sprite.width <= 0.0
            || sprite.height <= 0.0
        {
            return None;
        }
        let x0 = (sprite.x * scale).round();
        let y0 = (sprite.y * scale).round();
        let x1 = ((sprite.x + sprite.width) * scale).round();
        let y1 = ((sprite.y + sprite.height) * scale).round();
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let pw_f = f64::from(phys_w);
        let ph_f = f64::from(phys_h);
        if x1 <= 0.0 || y1 <= 0.0 || x0 >= pw_f || y0 >= ph_f {
            return None;
        }
        Some([x0 as f32, y0 as f32, x1 as f32, y1 as f32])
    }

    fn resolve_sprite_src_bounds(sprite: &SceneSprite) -> Option<[f32; 4]> {
        let tw = sprite.tex_w as f32;
        let th = sprite.tex_h as f32;
        match sprite.src_rect {
            Some([sx, sy, sw, sh]) => {
                if !sx.is_finite() || !sy.is_finite() || !sw.is_finite() || !sh.is_finite() {
                    return None;
                }
                let x0 = sx.clamp(0.0, tw);
                let y0 = sy.clamp(0.0, th);
                let x1 = (sx + sw).clamp(x0, tw);
                let y1 = (sy + sh).clamp(y0, th);
                if x1 <= x0 || y1 <= y0 {
                    return None;
                }
                Some([x0, y0, x1, y1])
            }
            None => Some([0.0, 0.0, tw, th]),
        }
    }

    fn build_atlas_sprite_instance(
        dst_rect: [f32; 4],
        tile: CachedSpriteTile,
        src_bounds: [f32; 4],
        flip_x: bool,
    ) -> SpriteInstance {
        let inv = 1.0 / (SPRITE_ATLAS_DIM as f32);
        let ax = tile.atlas_x as f32;
        let ay = tile.atlas_y as f32;
        let u_min = (ax + src_bounds[0]) * inv;
        let v_min = (ay + src_bounds[1]) * inv;
        let u_max = (ax + src_bounds[2]) * inv;
        let v_max = (ay + src_bounds[3]) * inv;
        let clamp_u_max = (ax + src_bounds[2] - 0.01).max(ax + src_bounds[0]) * inv;
        let clamp_v_max = (ay + src_bounds[3] - 0.01).max(ay + src_bounds[1]) * inv;
        let (u0, u1) = if flip_x {
            (u_max, u_min)
        } else {
            (u_min, u_max)
        };
        SpriteInstance {
            dst_rect,
            uv_rect: [u0, v_min, u1, v_max],
            uv_clamp: [u_min, v_min, clamp_u_max, clamp_v_max],
            tint: [1.0, 1.0, 1.0, 1.0],
        }
    }

    fn build_dedicated_sprite_instance(
        dst_rect: [f32; 4],
        tex_w: u32,
        tex_h: u32,
        src_bounds: [f32; 4],
        flip_x: bool,
    ) -> SpriteInstance {
        let inv_w = 1.0 / (tex_w as f32);
        let inv_h = 1.0 / (tex_h as f32);
        let u_min = (src_bounds[0] * inv_w).clamp(0.0, 1.0);
        let v_min = (src_bounds[1] * inv_h).clamp(0.0, 1.0);
        let u_max = (src_bounds[2] * inv_w).clamp(0.0, 1.0);
        let v_max = (src_bounds[3] * inv_h).clamp(0.0, 1.0);
        let clamp_u_max = ((src_bounds[2] - 0.01).max(src_bounds[0]) * inv_w).clamp(0.0, 1.0);
        let clamp_v_max = ((src_bounds[3] - 0.01).max(src_bounds[1]) * inv_h).clamp(0.0, 1.0);
        let (u0, u1) = if flip_x {
            (u_max, u_min)
        } else {
            (u_min, u_max)
        };
        SpriteInstance {
            dst_rect,
            uv_rect: [u0, v_min, u1, v_max],
            uv_clamp: [u_min, v_min, clamp_u_max, clamp_v_max],
            tint: [1.0, 1.0, 1.0, 1.0],
        }
    }

    #[derive(Clone, Copy)]
    struct TextBoxPx {
        rx: f64,
        ry: f64,
        rw: f64,
        rh: f64,
        phys_font_size: f64,
        phys_w: u32,
        phys_h: u32,
    }

    fn validate_text_item(
        item: &SceneText,
        scale: f64,
        phys_w: u32,
        phys_h: u32,
    ) -> Option<(TextMaskStyleKey, TextBoxPx)> {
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
            return None;
        }
        let rx = item.x * scale;
        let ry = item.y * scale;
        let rw = item.width * scale;
        let rh = item.height * scale;
        let phys_font_size = (item.font_size * scale).max(1.0);
        let pw_f = f64::from(phys_w);
        let ph_f = f64::from(phys_h);
        if !rx.is_finite()
            || !ry.is_finite()
            || !rw.is_finite()
            || !rh.is_finite()
            || !phys_font_size.is_finite()
            || phys_font_size > MAX_PHYS_FONT_SIZE
            || rx >= pw_f
            || ry >= ph_f
            || rx + rw <= 0.0
            || ry + rh <= 0.0
        {
            return None;
        }
        let italic = item.cell_grid_style().is_some_and(|s| s.italic);
        let style = TextMaskStyleKey {
            family_hash: 0,
            phys_size_tenths: (phys_font_size * 10.0).round().max(10.0) as u32,
            bold: item.bold,
            italic,
        };
        Some((
            style,
            TextBoxPx {
                rx,
                ry,
                rw,
                rh,
                phys_font_size,
                phys_w,
                phys_h,
            },
        ))
    }

    fn build_cell_glyph_instance(
        tile: &CachedGlyphTile,
        cell_x: f64,
        y_top_baseline: f64,
        box_px: TextBoxPx,
        color: [f32; 4],
    ) -> Option<TextInstance> {
        let clip_x0 = (box_px.rx.floor() as i64).clamp(0, i64::from(box_px.phys_w));
        let clip_x1 = ((box_px.rx + box_px.rw).ceil() as i64).clamp(0, i64::from(box_px.phys_w));
        build_cell_glyph_instance_clipped(
            tile,
            cell_x,
            y_top_baseline,
            box_px,
            (clip_x0, clip_x1),
            color,
        )
    }

    fn build_cell_glyph_instance_clipped(
        tile: &CachedGlyphTile,
        cell_x: f64,
        y_top_baseline: f64,
        box_px: TextBoxPx,
        clip_x: (i64, i64),
        color: [f32; 4],
    ) -> Option<TextInstance> {
        if tile.width == 0 || tile.height == 0 {
            return None;
        }
        let dst_origin_x = (cell_x.round() as i64) - i64::from(tile.pad_x);
        let dst_origin_y = (y_top_baseline.round() as i64) - i64::from(tile.baseline_from_top);

        let (clip_x0, clip_x1) = clip_x;
        let clip_y0 = (box_px.ry.floor() as i64).clamp(0, i64::from(box_px.phys_h));
        let clip_y1 = ((box_px.ry + box_px.rh).ceil() as i64).clamp(0, i64::from(box_px.phys_h));

        let x_start = dst_origin_x.max(clip_x0);
        let x_end = (dst_origin_x + i64::from(tile.width)).min(clip_x1);
        let y_start = dst_origin_y.max(clip_y0);
        let y_end = (dst_origin_y + i64::from(tile.height)).min(clip_y1);
        if x_end <= x_start || y_end <= y_start {
            return None;
        }

        let inv = 1.0 / (tile.atlas_dim.max(1) as f32);
        let sx0 = (x_start - dst_origin_x) as f32;
        let sy0 = (y_start - dst_origin_y) as f32;
        let sx1 = (x_end - dst_origin_x) as f32;
        let sy1 = (y_end - dst_origin_y) as f32;

        Some(TextInstance {
            dst_rect: [x_start as f32, y_start as f32, x_end as f32, y_end as f32],
            uv_rect: [
                (tile.atlas_x as f32 + sx0) * inv,
                (tile.atlas_y as f32 + sy0) * inv,
                (tile.atlas_x as f32 + sx1) * inv,
                (tile.atlas_y as f32 + sy1) * inv,
            ],
            color,
        })
    }

    fn build_solid_text_stroke_instance(stroke: CellStrokeRect, color: [f32; 4]) -> TextInstance {
        let center_uv = 0.5 / (ATLAS_DIM as f32);
        TextInstance {
            dst_rect: [
                stroke.x0 as f32,
                stroke.y0 as f32,
                stroke.x1 as f32,
                stroke.y1 as f32,
            ],
            uv_rect: [center_uv, center_uv, center_uv, center_uv],
            color,
        }
    }

    fn build_undercurl_instance(wave: UndercurlGeometry, color: [f32; 4]) -> UndercurlInstance {
        let k = std::f32::consts::TAU / wave.wavelength.max(1.0);
        UndercurlInstance {
            dst_rect: [
                wave.x0 as f32,
                wave.y0 as f32,
                wave.x1 as f32,
                wave.y1 as f32,
            ],
            wave: [wave.origin_x, wave.center_y, k, wave.amplitude],
            params: [wave.half_thickness, 0.0, 0.0, 0.0],
            color,
        }
    }

    fn fnv1a_64_fast(bytes: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for chunk in chunks {
            h ^= u64::from_le_bytes(*chunk);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        for &b in rem {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    fn align_vec(buf: &mut Vec<u8>, align: usize) -> usize {
        let rem = buf.len() % align;
        if rem != 0 {
            buf.resize(buf.len() + (align - rem), 0);
        }
        buf.len()
    }

    fn push_struct_bytes<T: Copy>(buf: &mut Vec<u8>, val: &T) {
        let len = std::mem::size_of::<T>();
        // SAFETY: `T` is a plain `#[repr(C)]` `Copy` POD struct of `f32` arrays with no uninit padding.
        let bytes = unsafe { std::slice::from_raw_parts((val as *const T).cast::<u8>(), len) };
        buf.extend_from_slice(bytes);
    }

    fn push_slice_bytes<T: Copy>(buf: &mut Vec<u8>, vals: &[T]) {
        if vals.is_empty() {
            return;
        }
        let byte_len = vals.len().saturating_mul(std::mem::size_of::<T>());
        // SAFETY: `T` is a plain `#[repr(C)]` `Copy` POD struct of `f32` arrays with no uninit padding.
        let bytes = unsafe { std::slice::from_raw_parts(vals.as_ptr().cast::<u8>(), byte_len) };
        buf.extend_from_slice(bytes);
    }
}

#[cfg(not(target_os = "macos"))]
mod macos_gpu {
    use crate::render_target::{MuxRenderTarget, RenderError, RenderScene, RenderedFrame};

    use super::{MetalRendererStats, OffscreenGpuTimings};

    pub const MTL_PIXEL_FORMAT_BGRA8_UNORM: usize = 80;

    #[derive(Debug)]
    pub struct MetalSceneRenderer;

    impl MetalSceneRenderer {
        pub fn new() -> Result<Self, RenderError> {
            Err(RenderError::MetalUnavailable(
                "Metal GPU renderer requires macOS Apple Silicon".into(),
            ))
        }

        #[must_use]
        pub fn device_name(&self) -> &str {
            "unavailable"
        }

        #[must_use]
        pub const fn last_gpu_ms(&self) -> Option<f32> {
            None
        }

        #[must_use]
        pub const fn is_resources_volatile(&self) -> bool {
            false
        }

        pub fn mark_resources_volatile(&mut self) {}

        #[must_use]
        pub fn stats(&self) -> MetalRendererStats {
            MetalRendererStats {
                text_atlas_entries: 0,
                text_atlas_resets: 0,
                color_text_atlas_entries: 0,
                text_atlas_evictions: 0,
                color_text_atlas_evictions: 0,
                atlas_wait_stalls: 0,
                frame_buffer_allocations: 0,
                sprite_atlas_entries: 0,
                sprite_atlas_resets: 0,
                dedicated_sprite_entries: 0,
                dedicated_sprite_bytes: 0,
                dedicated_sprite_evictions: 0,
                total_gpu_atlas_bytes: 0,
                purge_rebuilds: 0,
                last_draw_calls: 0,
                last_gpu_ms: None,
            }
        }

        pub fn render_to_offscreen_texture(
            &mut self,
            _scene: &RenderScene,
        ) -> Result<(RenderedFrame, OffscreenGpuTimings), RenderError> {
            Err(RenderError::MetalUnavailable(
                "Metal GPU renderer requires macOS Apple Silicon".into(),
            ))
        }

        pub fn render_to_offscreen_texture_no_readback(
            &mut self,
            _scene: &RenderScene,
        ) -> Result<OffscreenGpuTimings, RenderError> {
            Err(RenderError::MetalUnavailable(
                "Metal GPU renderer requires macOS Apple Silicon".into(),
            ))
        }
    }

    impl MuxRenderTarget for MetalSceneRenderer {
        fn render_frame(&mut self, _scene: &RenderScene) -> Result<RenderedFrame, RenderError> {
            Err(RenderError::MetalUnavailable(
                "Metal GPU renderer requires macOS Apple Silicon".into(),
            ))
        }

        fn backend_name(&self) -> &str {
            self.device_name()
        }
    }
}

pub use macos_gpu::{MetalSceneRenderer, MTL_PIXEL_FORMAT_BGRA8_UNORM};

/// [`crate::render_target::MuxRenderTarget`] wrapper sharing a single
/// `Arc<Mutex<MetalSceneRenderer>>` across live window presentation and on-demand `mux.capture`
/// readbacks so `--window` mode never spawns a duplicate Metal renderer.
#[derive(Clone, Debug)]
pub struct SharedMetalRenderTarget {
    renderer: std::sync::Arc<std::sync::Mutex<MetalSceneRenderer>>,
    device_name: String,
}

impl SharedMetalRenderTarget {
    /// Wraps an already-initialized shared [`MetalSceneRenderer`].
    #[must_use]
    pub fn new(renderer: std::sync::Arc<std::sync::Mutex<MetalSceneRenderer>>) -> Self {
        let device_name = renderer
            .lock()
            .map_or_else(|_| "Metal(shared)".to_owned(), |g| g.device_name().to_owned());
        Self {
            renderer,
            device_name,
        }
    }

    /// Returns the shared `Arc<Mutex<MetalSceneRenderer>>` handle.
    #[must_use]
    pub const fn shared_renderer(&self) -> &std::sync::Arc<std::sync::Mutex<MetalSceneRenderer>> {
        &self.renderer
    }
}

impl crate::render_target::MuxRenderTarget for SharedMetalRenderTarget {
    fn render_frame(
        &mut self,
        scene: &crate::render_target::RenderScene,
    ) -> Result<crate::render_target::RenderedFrame, crate::render_target::RenderError> {
        let mut guard = self.renderer.lock().map_err(|_| {
            crate::render_target::RenderError::CommandExecution(
                "shared MetalSceneRenderer lock poisoned".into(),
            )
        })?;
        let was_volatile = guard.is_resources_volatile();
        let res = guard.render_to_offscreen_texture(scene).map(|(frame, _)| frame);
        if was_volatile {
            guard.mark_resources_volatile();
        }
        res
    }

    fn backend_name(&self) -> &str {
        &self.device_name
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::macos_gpu::{
        FrameAtlasContext, FrameUniforms, GlowInstance, MetalSceneRenderer, QuadInstance,
        ShelfAtlasConfig, ShelfLruBacking, SpriteInstance, TextInstance, UndercurlInstance,
    };

    #[test]
    fn gpu_instance_structs_match_msl_16_byte_alignment() {
        assert_eq!(std::mem::size_of::<FrameUniforms>(), 16);
        assert_eq!(std::mem::align_of::<FrameUniforms>(), 16);
        assert_eq!(std::mem::size_of::<GlowInstance>(), 64);
        assert_eq!(std::mem::align_of::<GlowInstance>(), 16);
        assert_eq!(std::mem::size_of::<QuadInstance>(), 176);
        assert_eq!(std::mem::align_of::<QuadInstance>(), 16);
        assert_eq!(std::mem::size_of::<SpriteInstance>(), 64);
        assert_eq!(std::mem::align_of::<SpriteInstance>(), 16);
        assert_eq!(std::mem::size_of::<TextInstance>(), 48);
        assert_eq!(std::mem::align_of::<TextInstance>(), 16);
        assert_eq!(std::mem::size_of::<UndercurlInstance>(), 64);
        assert_eq!(std::mem::align_of::<UndercurlInstance>(), 16);
    }

    #[test]
    fn shelf_lru_rotates_non_blockingly_under_in_flight_frames_and_avoids_tall_shelf_stranding()
    -> Result<(), Box<dyn std::error::Error>> {
        let gpu = MetalSceneRenderer::new()?;
        let device = gpu.device_ptr();
        let sel_replace = gpu.test_sel_replace_region();
        let cfg = ShelfAtlasConfig {
            pixel_format: 10, // MTLPixelFormatR8Unorm
            bytes_per_pixel: 1,
            dim: 128,
            max_entries: 4,
            pin_solid_patch: true,
            is_color: false,
        };
        let mut backing = ShelfLruBacking::new(device, sel_replace, cfg)?;

        // Frame 1: allocate one tall 60px shelf and evict it on Frame 2 once Frame 1 completes.
        let ctx1 = FrameAtlasContext {
            current_frame: 1,
            completed_frame: 0,
            device,
            sel_replace_region: sel_replace,
        };
        let (tall_idx, _, _, rot) = backing.allocate_slot(20, 60, ctx1)?;
        assert!(!rot);
        backing.record_test_entry(tall_idx, (600, "T"), 1);

        // Fill up to max_entries on Frame 1 so Frame 2 triggers shelf eviction.
        for k in 0..3u32 {
            let (s_idx, _, _, _) = backing.allocate_slot(20, 16, ctx1)?;
            backing.record_test_entry(s_idx, (160, &format!("s{k}")), 1);
        }

        // Frame 2 (completed_frame = 1): evicts completed shelves; small 16px glyph must NOT claim
        // the evicted 60px tall shelf when a height-compatible shelf exists or can be opened.
        let ctx2 = FrameAtlasContext {
            current_frame: 2,
            completed_frame: 1,
            device,
            sel_replace_region: sel_replace,
        };
        let (small_idx_a, _, _, rot2) = backing.allocate_slot(20, 16, ctx2)?;
        assert!(!rot2);
        backing.record_test_entry(small_idx_a, (160, "a"), 2);
        let (small_idx_b, _, _, _) = backing.allocate_slot(20, 16, ctx2)?;
        backing.record_test_entry(small_idx_b, (160, "b"), 2);
        assert_ne!(
            small_idx_a, tall_idx,
            "small 16px glyph must not strand evicted 60px tall shelf"
        );
        assert_eq!(
            small_idx_a, small_idx_b,
            "consecutive 16px glyphs must pack onto the same height-compatible shelf"
        );

        // Frame 3 with Frame 2 STILL in flight (`completed_frame = 1 < 2`): hitting max_entries
        // must rotate texture generation non-blockingly, retaining old texture in `retired`.
        for k in 0..3u32 {
            let (s_idx, _, _, _) = backing.allocate_slot(20, 16, ctx2)?;
            backing.record_test_entry(s_idx, (160, &format!("f2_{k}")), 2);
        }
        let ctx3_in_flight = FrameAtlasContext {
            current_frame: 3,
            completed_frame: 1,
            device,
            sel_replace_region: sel_replace,
        };
        let (_, _, _, rotated) = backing.allocate_slot(20, 16, ctx3_in_flight)?;
        assert!(
            rotated,
            "full in-flight shelves must trigger non-blocking generation rotation"
        );
        let (_, _, resets, retired_before, _) = backing.debug_counts();
        assert_eq!(resets, 1);
        assert_eq!(retired_before, 1, "old texture must stay alive while in flight");

        // Once GPU catches up (`completed_frame = 3`), retired texture is immediately reclaimed.
        backing.reclaim_retired(3);
        let (_, _, _, retired_after, _) = backing.debug_counts();
        assert_eq!(retired_after, 0, "retired texture must be reclaimed after completion");
        Ok(())
    }

    #[test]
    fn pending_uploads_cleared_on_purge_caches_and_empty_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;
        use crate::render_target::{ColorRgba, Rect, RenderScene, SceneSprite, SceneText, TextAlign};
        use crate::ChromeStyle;

        let mut gpu = MetalSceneRenderer::new()?;
        let mut scene = RenderScene::new(
            256,
            128,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "clean-studio",
            ChromeStyle::Minimal,
        );
        scene.push_text(SceneText::new(
            "t",
            Rect::new(8.0, 8.0, 120.0, 20.0),
            "Pending",
            14.0,
            false,
            ColorRgba::rgb(255, 255, 255),
            TextAlign::Left,
        ));
        scene.push_sprite(SceneSprite::new(
            "big",
            Rect::new(8.0, 32.0, 64.0, 64.0),
            640,
            640,
            Arc::new(vec![200u8; 640 * 640 * 4]),
        ));

        // Simulate `prepare_scene` followed by `nextDrawable == nil` (pending uploads not flushed).
        let queued = gpu.test_prepare_scene_and_pending_upload_count(&scene)?;
        assert!(queued >= 2, "expected queued uploads for text + dedicated sprite");

        // 1. `purge_caches()` must drop all staged uploads so no emptied/dropped texture is blitted.
        gpu.purge_caches();
        assert_eq!(
            gpu.test_pending_upload_count(),
            0,
            "purge_caches() must clear pending_uploads"
        );

        // 2. OS `Empty` purge during occlusion must also drop stale ops for emptied textures.
        let queued2 = gpu.test_prepare_scene_and_pending_upload_count(&scene)?;
        assert!(queued2 >= 2);
        gpu.simulate_os_purge_empty();
        assert!(gpu.restore_resources_non_volatile());
        assert_eq!(
            gpu.test_pending_upload_count(),
            0,
            "restore_resources_non_volatile() must drop pending ops for textures that returned Empty"
        );
        Ok(())
    }
}
