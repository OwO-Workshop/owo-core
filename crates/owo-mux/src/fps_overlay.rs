//! Temporary floating bottom-right FPS counter and 60-sample frame-time graph for live debug
//! builds (`OwO-Workshop/owo-core-v2#99`).
//!
//! Strictly wired into live `--window` presentation when `owo_ctl::metrics::DEBUG_METRICS_ENABLED`
//! is `true`; never emitted during `--headless-capture` or non-debug release builds.

use crate::render_target::{ColorRgba, Rect, RenderScene, SceneQuad, SceneText, TextAlign};

/// Fixed ring-buffer capacity (60 most recent rendered frames).
pub const FPS_HISTORY_CAPACITY: usize = 60;

/// Topmost compositor z-layer so the debug HUD floats cleanly above modals and popovers.
pub const Z_DEBUG_OVERLAY: u8 = u8::MAX;

/// Card width in logical points.
pub const CARD_WIDTH_PT: f64 = 168.0;
/// Card height in logical points.
pub const CARD_HEIGHT_PT: f64 = 66.0;
/// Right viewport margin in logical points.
pub const RIGHT_MARGIN_PT: f64 = 12.0;
/// Bottom viewport margin in logical points (clears the 28pt telemetry bar by 8pt).
pub const BOTTOM_MARGIN_PT: f64 = 36.0;

const GRAPH_PLOT_WIDTH_PT: f64 = 144.0;
const GRAPH_PLOT_HEIGHT_PT: f64 = 32.0;
const GRAPH_PLOT_OFFSET_X_PT: f64 = 12.0;
const GRAPH_PLOT_OFFSET_Y_PT: f64 = 26.0;
const WELL_BORDER_PT: f64 = 1.0;
const BAR_WIDTH_PT: f64 = 2.0;
const BAR_PITCH_PT: f64 = GRAPH_PLOT_WIDTH_PT / (FPS_HISTORY_CAPACITY as f64);

/// Top of the graph Y-axis in milliseconds (`0..=25ms`).
const GRAPH_MAX_MS: f64 = 25.0;
/// 120Hz frame budget threshold in milliseconds.
pub const THRESHOLD_120HZ_MS: f32 = 8.3;
/// 60Hz frame budget threshold in milliseconds.
pub const THRESHOLD_60HZ_MS: f32 = 16.6;
/// Rolling cadence window in milliseconds for delivered FPS calculation.
const FPS_WINDOW_MS: f64 = 1000.0;
/// Upper display clamp for rolling FPS so sub-millisecond bursts stay readable.
const MAX_DISPLAY_FPS: f64 = 999.0;

/// Translucent dark slate card background (`rgba(15, 19, 26, 224)`).
pub const COLOR_CARD_BG: ColorRgba = ColorRgba::rgba(15, 19, 26, 224);
/// Crisp 1px card border (`#4A586E`).
pub const COLOR_CARD_BORDER: ColorRgba = ColorRgba::rgb(0x4A, 0x58, 0x6E);
/// Inset dark graph well fill.
const COLOR_WELL_BG: ColorRgba = ColorRgba::rgba(9, 12, 17, 235);
/// Inset dark graph well border.
const COLOR_WELL_BORDER: ColorRgba = ColorRgba::rgba(46, 56, 72, 200);

/// Healthy threshold color (FPS >= 55 or render_ms <= 8.3ms).
pub const COLOR_GREEN: ColorRgba = ColorRgba::rgb(0x4A, 0xDE, 0x80);
/// Warning threshold color (30 <= FPS < 55 or 8.3ms < render_ms <= 16.6ms).
pub const COLOR_AMBER: ColorRgba = ColorRgba::rgb(0xFB, 0xBF, 0x24);
/// Critical threshold color (FPS < 30 or render_ms > 16.6ms).
pub const COLOR_RED: ColorRgba = ColorRgba::rgb(0xF8, 0x71, 0x71);
/// Neutral readout color when no samples have been recorded yet.
pub const COLOR_MUTED: ColorRgba = ColorRgba::rgb(0x94, 0xA3, 0xB8);

const COLOR_GUIDE_120HZ: ColorRgba = ColorRgba::rgba(0x4A, 0xDE, 0x80, 76);
const COLOR_GUIDE_60HZ: ColorRgba = ColorRgba::rgba(0xFB, 0xBF, 0x24, 76);

/// Single rendered frame sample stored inline in [`FpsHistory`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameSample {
    /// Rasterization + present wall time in milliseconds.
    pub render_ms: f32,
    /// Wall-clock delta since the previous rendered frame in milliseconds.
    pub frame_dt_ms: f32,
}

/// Fixed-capacity zero-allocation 60-sample ring buffer for live frame timing and cadence.
#[derive(Debug, Clone)]
pub struct FpsHistory {
    samples: [FrameSample; FPS_HISTORY_CAPACITY],
    head: usize,
    len: usize,
}

impl Default for FpsHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl FpsHistory {
    /// Creates an empty 60-sample ring buffer with zero heap allocation.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            samples: [FrameSample {
                render_ms: 0.0,
                frame_dt_ms: 0.0,
            }; FPS_HISTORY_CAPACITY],
            head: 0,
            len: 0,
        }
    }

    /// Number of recorded samples currently retained (`0..=60`).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no frames have been recorded yet.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Records one live frame's `render_ms` (raster + present) and `frame_dt_ms` (cadence delta)
    /// without allocating. Non-finite or negative inputs are sanitized to `0.0`.
    pub fn record(&mut self, render_ms: f32, frame_dt_ms: f32) {
        self.samples[self.head] = FrameSample {
            render_ms: sanitize_ms(render_ms),
            frame_dt_ms: sanitize_ms(frame_dt_ms),
        };
        self.head = (self.head + 1) % FPS_HISTORY_CAPACITY;
        if self.len < FPS_HISTORY_CAPACITY {
            self.len += 1;
        }
    }

    /// Iterates retained samples in chronological order (oldest -> newest) without allocating.
    pub fn iter(&self) -> impl Iterator<Item = FrameSample> + '_ {
        let start = if self.len == FPS_HISTORY_CAPACITY {
            self.head
        } else {
            0
        };
        (0..self.len).map(move |offset| self.samples[(start + offset) % FPS_HISTORY_CAPACITY])
    }

    /// Returns the most recently recorded `render_ms`, or `0.0` when empty.
    #[must_use]
    pub fn last_render_ms(&self) -> f32 {
        if self.len == 0 {
            return 0.0;
        }
        let newest = (self.head + FPS_HISTORY_CAPACITY - 1) % FPS_HISTORY_CAPACITY;
        self.samples[newest].render_ms
    }

    /// Computes the rolling median `render_ms` over retained samples using stack storage only.
    #[must_use]
    pub fn median_render_ms(&self) -> f32 {
        if self.len == 0 {
            return 0.0;
        }
        let mut sorted = [0.0f32; FPS_HISTORY_CAPACITY];
        for (i, sample) in self.iter().enumerate() {
            sorted[i] = sample.render_ms;
        }
        let slice = &mut sorted[..self.len];
        slice.sort_by(f32::total_cmp);
        let mid = self.len / 2;
        if self.len % 2 == 1 {
            slice[mid]
        } else {
            let lo = slice[mid - 1];
            lo + (slice[mid] - lo) * 0.5
        }
    }

    /// Computes delivered display cadence FPS over the newest samples spanning up to `1.0s`,
    /// clamped to `0.0..=999.0`. Returns `0.0` when no positive `frame_dt_ms` sample exists.
    #[must_use]
    pub fn rolling_fps(&self) -> f32 {
        if self.len == 0 {
            return 0.0;
        }
        let mut sum_dt_ms = 0.0f64;
        let mut count = 0u32;
        for back in 0..self.len {
            let idx = (self.head + FPS_HISTORY_CAPACITY - 1 - back) % FPS_HISTORY_CAPACITY;
            let dt = f64::from(self.samples[idx].frame_dt_ms);
            if dt <= 0.0 {
                continue;
            }
            if count > 0 && sum_dt_ms + dt > FPS_WINDOW_MS {
                break;
            }
            sum_dt_ms += dt;
            count += 1;
            if sum_dt_ms >= FPS_WINDOW_MS {
                break;
            }
        }
        if count == 0 || sum_dt_ms <= 0.0 {
            return 0.0;
        }
        ((f64::from(count) * 1000.0) / sum_dt_ms).clamp(0.0, MAX_DISPLAY_FPS) as f32
    }
}

/// Color-codes displayed FPS: green (`>= 55`), amber (`30..55`), red (`< 30`).
#[must_use]
pub fn fps_color(fps: f32) -> ColorRgba {
    if !fps.is_finite() || fps < 30.0 {
        COLOR_RED
    } else if fps < 55.0 {
        COLOR_AMBER
    } else {
        COLOR_GREEN
    }
}

/// Color-codes a frame render duration: green (`<= 8.3ms`), amber (`<= 16.6ms`), red (`> 16.6ms`).
#[must_use]
pub fn frame_ms_color(render_ms: f32) -> ColorRgba {
    if !render_ms.is_finite() || render_ms > THRESHOLD_60HZ_MS {
        COLOR_RED
    } else if render_ms > THRESHOLD_120HZ_MS {
        COLOR_AMBER
    } else {
        COLOR_GREEN
    }
}

/// Computes the clamped bottom-right logical card rectangle for a viewport of `(width_pt, height_pt)`.
#[must_use]
pub fn card_rect(width_pt: f64, height_pt: f64) -> Rect {
    let w = if width_pt.is_finite() { width_pt } else { 0.0 };
    let h = if height_pt.is_finite() {
        height_pt
    } else {
        0.0
    };
    let x = (w - CARD_WIDTH_PT - RIGHT_MARGIN_PT).max(0.0);
    let y = (h - CARD_HEIGHT_PT - BOTTOM_MARGIN_PT).max(0.0);
    Rect::new(x, y, CARD_WIDTH_PT, CARD_HEIGHT_PT)
}

/// Appends the temporary floating bottom-right FPS counter and 60-sample frame-time bar graph
/// onto `scene` at [`Z_DEBUG_OVERLAY`].
pub fn append_fps_overlay(
    scene: &mut RenderScene,
    width_pt: f64,
    height_pt: f64,
    history: &FpsHistory,
) {
    if !width_pt.is_finite() || !height_pt.is_finite() || width_pt <= 0.0 || height_pt <= 0.0 {
        return;
    }

    let card = card_rect(width_pt, height_pt);

    // 1. Floating translucent slate card with 1px border and subtle drop shadow.
    scene.push_quad(
        SceneQuad::new(
            "fps-overlay-card",
            String::new(),
            card.x,
            card.y,
            card.width,
            card.height,
            COLOR_CARD_BG,
        )
        .with_border(COLOR_CARD_BORDER, 1.0)
        .with_radius(4.0)
        .with_shadow(0.0, 2.0, 72)
        .with_z_layer(Z_DEBUG_OVERLAY),
    );

    // 2. Inset dark graph well wrapping the exact 144x32pt bar plot area cleanly inside a 1pt border.
    let plot_x = card.x + GRAPH_PLOT_OFFSET_X_PT;
    let plot_y = card.y + GRAPH_PLOT_OFFSET_Y_PT;
    scene.push_quad(
        SceneQuad::new(
            "fps-overlay-well",
            String::new(),
            plot_x - WELL_BORDER_PT,
            plot_y - WELL_BORDER_PT,
            GRAPH_PLOT_WIDTH_PT + WELL_BORDER_PT * 2.0,
            GRAPH_PLOT_HEIGHT_PT + WELL_BORDER_PT * 2.0,
            COLOR_WELL_BG,
        )
        .with_border(COLOR_WELL_BORDER, WELL_BORDER_PT)
        .with_z_layer(Z_DEBUG_OVERLAY),
    );

    // 3. Scrolling 60-sample 2pt vertical bars (newest aligned right; empty String avoids 120 heap allocs/frame).
    let start_slot = FPS_HISTORY_CAPACITY.saturating_sub(history.len());
    for (idx, sample) in history.iter().enumerate() {
        let frac = (f64::from(sample.render_ms) / GRAPH_MAX_MS).clamp(0.0, 1.0);
        let bar_h = (frac * GRAPH_PLOT_HEIGHT_PT).clamp(1.0, GRAPH_PLOT_HEIGHT_PT);
        let bar_x = plot_x + ((start_slot + idx) as f64) * BAR_PITCH_PT;
        let bar_y = plot_y + GRAPH_PLOT_HEIGHT_PT - bar_h;
        scene.push_quad(
            SceneQuad::new(
                String::new(),
                String::new(),
                bar_x,
                bar_y,
                BAR_WIDTH_PT,
                bar_h,
                frame_ms_color(sample.render_ms),
            )
            .with_z_layer(Z_DEBUG_OVERLAY),
        );
    }

    // 4. Subtle 1pt horizontal guide lines at 8.3ms (120Hz) and 16.6ms (60Hz).
    let y_120hz = guide_line_y(plot_y, f64::from(THRESHOLD_120HZ_MS));
    scene.push_quad(
        SceneQuad::new(
            "fps-overlay-guide-120hz",
            String::new(),
            plot_x,
            y_120hz,
            GRAPH_PLOT_WIDTH_PT,
            1.0,
            COLOR_GUIDE_120HZ,
        )
        .with_z_layer(Z_DEBUG_OVERLAY),
    );
    let y_60hz = guide_line_y(plot_y, f64::from(THRESHOLD_60HZ_MS));
    scene.push_quad(
        SceneQuad::new(
            "fps-overlay-guide-60hz",
            String::new(),
            plot_x,
            y_60hz,
            GRAPH_PLOT_WIDTH_PT,
            1.0,
            COLOR_GUIDE_60HZ,
        )
        .with_z_layer(Z_DEBUG_OVERLAY),
    );

    // 5. Header row: bold FPS left, compact render_ms right (colored against displayed rounded values).
    let fps = history.rolling_fps();
    let (fps_label, fps_tint) = if fps <= 0.0 {
        ("-- FPS".to_owned(), COLOR_MUTED)
    } else {
        let displayed_fps = fps.round();
        (format!("{displayed_fps:.0} FPS"), fps_color(displayed_fps))
    };
    let (ms_label, ms_tint) = if history.is_empty() {
        ("--ms".to_owned(), COLOR_MUTED)
    } else {
        let displayed_ms = (history.median_render_ms() * 10.0).round() / 10.0;
        (format!("{displayed_ms:.1}ms"), frame_ms_color(displayed_ms))
    };

    let header_y = card.y + 6.0;
    let header_h = 16.0;
    scene.push_text(
        SceneText::new(
            "fps-overlay-fps",
            Rect::new(card.x + 12.0, header_y, 82.0, header_h),
            fps_label,
            11.0,
            true,
            fps_tint,
            TextAlign::Left,
        )
        .with_z_layer(Z_DEBUG_OVERLAY),
    );
    scene.push_text(
        SceneText::new(
            "fps-overlay-ms",
            Rect::new(card.x + 94.0, header_y, 62.0, header_h),
            ms_label,
            10.0,
            false,
            ms_tint,
            TextAlign::Right,
        )
        .with_z_layer(Z_DEBUG_OVERLAY),
    );
}

#[inline]
fn sanitize_ms(val: f32) -> f32 {
    if val.is_finite() {
        val.max(0.0)
    } else {
        0.0
    }
}

#[inline]
fn guide_line_y(plot_y: f64, threshold_ms: f64) -> f64 {
    let frac = (threshold_ms / GRAPH_MAX_MS).clamp(0.0, 1.0);
    (plot_y + GRAPH_PLOT_HEIGHT_PT - frac * GRAPH_PLOT_HEIGHT_PT)
        .clamp(plot_y, plot_y + GRAPH_PLOT_HEIGHT_PT - 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_target::{DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, Z_MODAL_ORNAMENT};
    use crate::DisplayMode;

    #[test]
    fn ring_buffer_handles_empty_single_zero_dt_spike_and_non_finite() {
        let mut h = FpsHistory::new();
        assert!(h.is_empty());
        assert_eq!(h.len(), 0);
        assert_eq!(h.rolling_fps(), 0.0);
        assert_eq!(h.last_render_ms(), 0.0);
        assert_eq!(h.median_render_ms(), 0.0);

        // Single sample with 0ms dt must stay finite (0.0 FPS, never Inf/NaN).
        h.record(3.5, 0.0);
        assert_eq!(h.len(), 1);
        assert_eq!(h.rolling_fps(), 0.0);
        assert!((h.last_render_ms() - 3.5).abs() < 1e-4);
        assert!((h.median_render_ms() - 3.5).abs() < 1e-4);

        // Non-finite and negative inputs are sanitized cleanly.
        h.record(f32::NAN, f32::INFINITY);
        h.record(-4.0, -10.0);
        assert!(h.rolling_fps().is_finite());
        assert_eq!(h.last_render_ms(), 0.0);

        // Fresh single sample at 60Hz cadence.
        let mut single = FpsHistory::new();
        single.record(4.2, 16.666_666);
        assert!((single.rolling_fps() - 60.0).abs() < 0.1);
        assert!((single.last_render_ms() - 4.2).abs() < 1e-4);
        assert!((single.median_render_ms() - 4.2).abs() < 1e-4);

        // >100ms spike produces accurate low FPS and finite stats.
        let mut spike = FpsHistory::new();
        spike.record(120.0, 250.0);
        assert!((spike.rolling_fps() - 4.0).abs() < 0.05);
        assert!((spike.last_render_ms() - 120.0).abs() < 1e-4);

        // Sub-microsecond dt clamps cleanly to MAX_DISPLAY_FPS.
        let mut burst = FpsHistory::new();
        burst.record(0.2, 0.0001);
        assert!((f64::from(burst.rolling_fps()) - MAX_DISPLAY_FPS).abs() < 0.1);

        // Extreme f32::MAX pair median stays finite without overflow.
        let mut huge = FpsHistory::new();
        huge.record(f32::MAX, 16.0);
        huge.record(f32::MAX, 16.0);
        assert!(huge.median_render_ms().is_finite());
    }

    #[test]
    fn ring_buffer_wraps_cleanly_after_more_than_60_samples() {
        let mut h = FpsHistory::new();
        // Push 30 slow frames, then 60 fast 120Hz frames -> slow frames must be completely evicted.
        for _ in 0..30 {
            h.record(22.0, 50.0);
        }
        for i in 0..60 {
            let render_ms = 2.0 + (i as f32) * 0.05; // 2.00 ..= 4.95ms
            h.record(render_ms, 8.333_333);
        }
        assert_eq!(h.len(), FPS_HISTORY_CAPACITY);

        let samples: Vec<FrameSample> = h.iter().collect();
        assert_eq!(samples.len(), FPS_HISTORY_CAPACITY);
        assert!((samples[0].render_ms - 2.0).abs() < 1e-4);
        assert!((samples[59].render_ms - 4.95).abs() < 1e-3);
        assert!((h.last_render_ms() - 4.95).abs() < 1e-3);
        assert!((h.median_render_ms() - 3.475).abs() < 1e-2);
        assert!((h.rolling_fps() - 120.0).abs() < 0.2);
    }

    #[test]
    fn overlay_emits_topmost_bottom_right_quads_and_color_codes_thresholds() {
        let mut h = FpsHistory::new();
        h.record(4.0, 8.333_333); // green bar
        h.record(12.0, 16.666_666); // amber bar
        h.record(30.0, 40.0); // red bar (clamped to well top)

        let mut scene = RenderScene::new(
            DEFAULT_CAPTURE_WIDTH,
            DEFAULT_CAPTURE_HEIGHT,
            2.0,
            ColorRgba::rgb(16, 18, 22),
            "slate-dark",
            DisplayMode::Boring,
        );
        append_fps_overlay(
            &mut scene,
            f64::from(DEFAULT_CAPTURE_WIDTH),
            f64::from(DEFAULT_CAPTURE_HEIGHT),
            &h,
        );

        // Card + well + 3 bars + 2 guide lines = 7 quads; 2 header texts.
        assert_eq!(scene.quads.len(), 7);
        assert_eq!(scene.texts.len(), 2);

        const { assert!(Z_DEBUG_OVERLAY > Z_MODAL_ORNAMENT) };
        for q in &scene.quads {
            assert_eq!(q.z_layer, Z_DEBUG_OVERLAY);
            assert!(q.x >= 0.0 && q.y >= 0.0);
            assert!(q.x + q.width <= f64::from(DEFAULT_CAPTURE_WIDTH));
            assert!(q.y + q.height <= f64::from(DEFAULT_CAPTURE_HEIGHT));
        }
        for t in &scene.texts {
            assert_eq!(t.z_layer, Z_DEBUG_OVERLAY);
            assert!(t.x >= 0.0 && t.y >= 0.0);
        }

        let card = &scene.quads[0];
        assert_eq!(card.id, "fps-overlay-card");
        assert!((card.x - (1440.0 - CARD_WIDTH_PT - RIGHT_MARGIN_PT)).abs() < 1e-6);
        assert!((card.y - (900.0 - CARD_HEIGHT_PT - BOTTOM_MARGIN_PT)).abs() < 1e-6);
        assert_eq!(card.color, COLOR_CARD_BG);
        assert_eq!(card.border_color, Some(COLOR_CARD_BORDER));

        // Bars: green, amber, red (with 30ms clamped to plot height 32pt).
        assert_eq!(scene.quads[2].color, COLOR_GREEN);
        assert_eq!(scene.quads[3].color, COLOR_AMBER);
        assert_eq!(scene.quads[4].color, COLOR_RED);
        assert!((scene.quads[4].height - GRAPH_PLOT_HEIGHT_PT).abs() < 1e-6);

        // Threshold helpers verify exact boundary colors.
        assert_eq!(fps_color(60.0), COLOR_GREEN);
        assert_eq!(fps_color(55.0), COLOR_GREEN);
        assert_eq!(fps_color(54.9), COLOR_AMBER);
        assert_eq!(fps_color(30.0), COLOR_AMBER);
        assert_eq!(fps_color(29.9), COLOR_RED);
        assert_eq!(frame_ms_color(8.3), COLOR_GREEN);
        assert_eq!(frame_ms_color(8.4), COLOR_AMBER);
        assert_eq!(frame_ms_color(16.6), COLOR_AMBER);
        assert_eq!(frame_ms_color(16.7), COLOR_RED);

        // Tiny / non-finite viewports clamp card safely to (0, 0).
        let clamped = card_rect(100.0, 50.0);
        assert_eq!(clamped.x, 0.0);
        assert_eq!(clamped.y, 0.0);
        let inf_clamped = card_rect(f64::INFINITY, f64::NAN);
        assert_eq!(inf_clamped.x, 0.0);
        assert_eq!(inf_clamped.y, 0.0);

        // Non-positive / non-finite viewport emits nothing.
        let mut empty_scene = RenderScene::new(
            100,
            100,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "slate-dark",
            DisplayMode::Boring,
        );
        append_fps_overlay(&mut empty_scene, 0.0, 100.0, &h);
        append_fps_overlay(&mut empty_scene, f64::NAN, 100.0, &h);
        assert!(empty_scene.quads.is_empty());
        assert!(empty_scene.texts.is_empty());
    }

    #[test]
    fn overlay_header_formats_empty_green_amber_and_red_states() {
        let make_scene = |history: &FpsHistory| {
            let mut s = RenderScene::new(
                DEFAULT_CAPTURE_WIDTH,
                DEFAULT_CAPTURE_HEIGHT,
                2.0,
                ColorRgba::rgb(16, 18, 22),
                "slate-dark",
                DisplayMode::Boring,
            );
            append_fps_overlay(
                &mut s,
                f64::from(DEFAULT_CAPTURE_WIDTH),
                f64::from(DEFAULT_CAPTURE_HEIGHT),
                history,
            );
            s
        };

        // Empty history: muted placeholders, zero bars (card + well + 2 guides = 4 quads).
        let empty = FpsHistory::new();
        let s_empty = make_scene(&empty);
        assert_eq!(s_empty.quads.len(), 4);
        assert_eq!(s_empty.texts[0].text, "-- FPS");
        assert_eq!(s_empty.texts[0].color, COLOR_MUTED);
        assert_eq!(s_empty.texts[1].text, "--ms");
        assert_eq!(s_empty.texts[1].color, COLOR_MUTED);

        // 120Hz green state.
        let mut green = FpsHistory::new();
        for _ in 0..FPS_HISTORY_CAPACITY {
            green.record(3.6, 8.333_333);
        }
        let s_green = make_scene(&green);
        assert_eq!(s_green.quads.len(), 4 + FPS_HISTORY_CAPACITY);
        assert_eq!(s_green.texts[0].text, "120 FPS");
        assert_eq!(s_green.texts[0].color, COLOR_GREEN);
        assert_eq!(s_green.texts[1].text, "3.6ms");
        assert_eq!(s_green.texts[1].color, COLOR_GREEN);

        // 45Hz amber state.
        let mut amber = FpsHistory::new();
        for _ in 0..10 {
            amber.record(12.0, 1000.0 / 45.0);
        }
        let s_amber = make_scene(&amber);
        assert_eq!(s_amber.texts[0].text, "45 FPS");
        assert_eq!(s_amber.texts[0].color, COLOR_AMBER);
        assert_eq!(s_amber.texts[1].text, "12.0ms");
        assert_eq!(s_amber.texts[1].color, COLOR_AMBER);

        // 20Hz red state.
        let mut red = FpsHistory::new();
        for _ in 0..10 {
            red.record(20.0, 50.0);
        }
        let s_red = make_scene(&red);
        assert_eq!(s_red.texts[0].text, "20 FPS");
        assert_eq!(s_red.texts[0].color, COLOR_RED);
        assert_eq!(s_red.texts[1].text, "20.0ms");
        assert_eq!(s_red.texts[1].color, COLOR_RED);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn overlay_renders_cleanly_at_2x_retina_with_low_overhead() -> Result<(), String> {
        use std::time::Instant;

        use crate::raster::SceneRasterTarget;

        let mut history = FpsHistory::new();
        for i in 0..FPS_HISTORY_CAPACITY {
            let ms = 3.0 + ((i % 20) as f32);
            history.record(ms, 16.666_666);
        }

        let base_scene = RenderScene::new(
            DEFAULT_CAPTURE_WIDTH,
            DEFAULT_CAPTURE_HEIGHT,
            2.0,
            ColorRgba::rgb(16, 18, 22),
            "slate-dark",
            DisplayMode::Boring,
        );
        let mut overlay_scene = base_scene.clone();
        append_fps_overlay(
            &mut overlay_scene,
            f64::from(DEFAULT_CAPTURE_WIDTH),
            f64::from(DEFAULT_CAPTURE_HEIGHT),
            &history,
        );

        let mut target = SceneRasterTarget::new().map_err(|e| e.to_string())?;
        let mut base_buf = Vec::new();
        let mut overlay_buf = Vec::new();

        // Warm up framebuffer allocation and CoreText glyph cache.
        let _ = target
            .render_frame_into(&base_scene, &mut base_buf)
            .map_err(|e| e.to_string())?;
        let _ = target
            .render_frame_into(&overlay_scene, &mut overlay_buf)
            .map_err(|e| e.to_string())?;

        // Verify visible pixels changed inside card bounds and nowhere outside card + shadow.
        assert_eq!(base_buf.len(), overlay_buf.len());
        let phys_w = (DEFAULT_CAPTURE_WIDTH * 2) as usize;
        let card = card_rect(
            f64::from(DEFAULT_CAPTURE_WIDTH),
            f64::from(DEFAULT_CAPTURE_HEIGHT),
        );
        let min_x = ((card.x - 4.0).max(0.0) * 2.0) as usize;
        let max_x = ((card.right() + 4.0) * 2.0) as usize;
        let min_y = ((card.y - 4.0).max(0.0) * 2.0) as usize;
        let max_y = ((card.bottom() + 8.0) * 2.0) as usize;

        let mut diff_inside = 0usize;
        let mut diff_outside = 0usize;
        for (px_idx, (a, b)) in base_buf
            .as_chunks::<4>()
            .0
            .iter()
            .zip(overlay_buf.as_chunks::<4>().0.iter())
            .enumerate()
        {
            if a != b {
                let x = px_idx % phys_w;
                let y = px_idx / phys_w;
                if x >= min_x && x <= max_x && y >= min_y && y <= max_y {
                    diff_inside += 1;
                } else {
                    diff_outside += 1;
                }
            }
        }
        assert!(
            diff_inside > 10_000,
            "expected visible overlay pixels inside bottom-right card, got {diff_inside}"
        );
        assert_eq!(
            diff_outside, 0,
            "overlay must not modify pixels outside its bottom-right bounding box"
        );

        // Measure median per-frame delta (overlay append + 2x raster) across 9 interleaved samples.
        let mut deltas_ms = [0.0f64; 9];
        for delta in &mut deltas_ms {
            let t0 = Instant::now();
            let _ = target
                .render_frame_into(&base_scene, &mut base_buf)
                .map_err(|e| e.to_string())?;
            let base_us = t0.elapsed().as_micros() as f64;

            let t1 = Instant::now();
            let mut s = base_scene.clone();
            append_fps_overlay(
                &mut s,
                f64::from(DEFAULT_CAPTURE_WIDTH),
                f64::from(DEFAULT_CAPTURE_HEIGHT),
                &history,
            );
            let _ = target
                .render_frame_into(&s, &mut overlay_buf)
                .map_err(|e| e.to_string())?;
            let ov_us = t1.elapsed().as_micros() as f64;
            *delta = (ov_us - base_us).max(0.0) / 1000.0;
        }
        deltas_ms.sort_by(f64::total_cmp);
        let median_delta_ms = deltas_ms[deltas_ms.len() / 2];

        // Release builds stay well under 0.5ms; debug builds skip optimization so allow generous ceiling.
        let budget_ms = if cfg!(debug_assertions) { 10.0 } else { 0.5 };
        assert!(
            median_delta_ms < budget_ms,
            "fps overlay median overhead {median_delta_ms:.3}ms exceeded budget {budget_ms:.1}ms"
        );
        Ok(())
    }
}
