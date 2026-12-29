//! Tier 0 (`fallback`) `600x450` RGB565 System Metrics card renderer (`CHARTER.md` §§1, 5, 6).
//!
//! Produces a compact `Vec<DrawCmd>` displaying `CPU%`, `RAM%`, `CTX%`, `5H`, `7D`, and active
//! sessions themed from the active Biome #1 color scheme (`owo-packs`) while staying well inside
//! `owo-hw-broker`'s strict `< 2 KB` COBS single-packet budget.

use owo_ctl::DrawCmd;
use serde::{Deserialize, Serialize};

use crate::metrics::StatsSnapshot;

/// Hardware display dimensions (`OwO Terminal` 600x450 RGB565).
pub const CARD_WIDTH: u16 = 600;
pub const CARD_HEIGHT: u16 = 450;

/// Tier 0 (`fallback`) lease constants matching `owo-hw-broker`.
pub const FALLBACK_TIER: u8 = 0;
pub const FALLBACK_TIER_NAME: &str = "fallback";

/// Encodes 8-bit RGB channels into little-endian RGB565 (`5-6-5`).
pub use owo_ctl::rgb8_to_rgb565;

/// Resolved RGB565 color palette for the `600x450` AMOLED System Metrics card,
/// derived from `owo-packs` (`display.biome` + `display.color_scheme` + `display.custom_palette`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatsCardPalette {
    pub bg: u16,
    pub surface: u16,
    pub border: u16,
    pub accent: u16,
    pub warn: u16,
    pub alert: u16,
    pub text_hi: u16,
    pub text_dim: u16,
    pub bar_bg: u16,
}

impl Default for StatsCardPalette {
    fn default() -> Self {
        Self::from_resolved_palette(&owo_packs::default_biome_descriptor().palette)
    }
}

impl StatsCardPalette {
    /// Projects any resolved [`owo_packs::ResolvedBiomePalette`] into RGB565 card colors.
    #[must_use]
    pub fn from_resolved_palette(p: &owo_packs::ResolvedBiomePalette) -> Self {
        Self {
            bg: rgb8_to_rgb565(p.bg.r, p.bg.g, p.bg.b),
            surface: rgb8_to_rgb565(p.panel.r, p.panel.g, p.panel.b),
            border: rgb8_to_rgb565(p.border.r, p.border.g, p.border.b),
            accent: rgb8_to_rgb565(p.accent.r, p.accent.g, p.accent.b),
            warn: rgb8_to_rgb565(p.warn.r, p.warn.g, p.warn.b),
            alert: rgb8_to_rgb565(p.err.r, p.err.g, p.err.b),
            text_hi: rgb8_to_rgb565(p.text.r, p.text.g, p.text.b),
            text_dim: rgb8_to_rgb565(p.muted.r, p.muted.g, p.muted.b),
            bar_bg: rgb8_to_rgb565(p.panel2.r, p.panel2.g, p.panel2.b),
        }
    }

    /// Resolves RGB565 card colors from `(display.biome, display.color_scheme, display.custom_palette)`
    /// plus any saved `$OWO_HOME/global/palettes/*.json` user presets.
    #[must_use]
    pub fn resolve(
        biome_id: &str,
        color_scheme: Option<&str>,
        custom_palette: Option<&serde_json::Value>,
    ) -> Self {
        let named_schemes = std::env::var("OWO_HOME")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".owo")))
            .map(|h| owo_packs::load_custom_color_schemes_for_owo_home(&h))
            .unwrap_or_default();
        let desc = owo_packs::resolve_biome_with_scheme(
            biome_id,
            color_scheme,
            custom_palette,
            None,
            &named_schemes,
        );
        Self::from_resolved_palette(&desc.palette)
    }
}

/// Complete rendered Tier 0 `fallback` stats card frame ready for `hw.show_card` / `hw.draw`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsCardFrame {
    pub tier: u8,
    pub tier_name: String,
    pub frame_seq: u64,
    pub metrics: StatsSnapshot,
    pub draw_commands: Vec<DrawCmd>,
}

impl StatsCardFrame {
    /// Builds a Tier 0 `fallback` [`StatsCardFrame`] from `snapshot` using the default Biome #1 palette.
    #[must_use]
    pub fn from_snapshot(frame_seq: u64, snapshot: StatsSnapshot) -> Self {
        Self::from_snapshot_with_palette(frame_seq, snapshot, StatsCardPalette::default())
    }

    /// Builds a Tier 0 `fallback` [`StatsCardFrame`] from `snapshot` using an explicit resolved palette.
    #[must_use]
    pub fn from_snapshot_with_palette(
        frame_seq: u64,
        snapshot: StatsSnapshot,
        palette: StatsCardPalette,
    ) -> Self {
        let draw_commands = build_stats_card_draw_cmds(&snapshot, &palette);
        Self {
            tier: FALLBACK_TIER,
            tier_name: FALLBACK_TIER_NAME.to_owned(),
            frame_seq,
            metrics: snapshot,
            draw_commands,
        }
    }
}

/// Formats an integer percentage (`0..=100%`) or `--%` when unavailable.
#[must_use]
pub fn format_pct_opt(pct: Option<f32>) -> String {
    match pct {
        Some(v) if v.is_finite() => format!("{:3.0}%", v.clamp(0.0, 100.0)),
        _ => " --%".to_owned(),
    }
}

/// Formats cluster-aware Apple Silicon CPU text (`P:X% E:Y%`) when both cluster percentages are
/// available, or falls back to single percentage (`format_pct_opt`).
#[must_use]
pub fn format_cpu_cluster_text(
    cpu_pct: f32,
    p_cpu_pct: Option<f32>,
    e_cpu_pct: Option<f32>,
) -> String {
    match (p_cpu_pct, e_cpu_pct) {
        (Some(p), Some(e)) if p.is_finite() && e.is_finite() => {
            format!(
                "P:{:.0}% E:{:.0}%",
                p.clamp(0.0, 100.0),
                e.clamp(0.0, 100.0)
            )
        }
        _ => format_pct_opt(Some(cpu_pct)),
    }
}

fn bar_color(pct: Option<f32>, pal: &StatsCardPalette) -> u16 {
    match pct {
        Some(v) if v >= 95.0 => pal.alert,
        Some(v) if v >= 75.0 => pal.warn,
        Some(_) => pal.accent,
        None => pal.border,
    }
}

fn bar_fill_width(pct: Option<f32>, max_width: u16) -> u16 {
    let Some(v) = pct else {
        return 0;
    };
    if !v.is_finite() {
        return 0;
    }
    let clamped = v.clamp(0.0, 100.0);
    ((f32::from(max_width) * clamped / 100.0).round() as u16).min(max_width)
}

fn push_metric_tile(
    cmds: &mut Vec<DrawCmd>,
    pos: (i16, i16),
    size: (u16, u16),
    label: &str,
    value_text: String,
    pct: Option<f32>,
    pal: &StatsCardPalette,
) {
    let (x, y) = pos;
    let (width, height) = size;
    let accent = bar_color(pct, pal);
    cmds.push(DrawCmd::FillRect {
        x,
        y,
        width,
        height,
        color_rgb565: pal.surface,
    });
    cmds.push(DrawCmd::DrawRect {
        x,
        y,
        width,
        height,
        color_rgb565: pal.border,
        stroke_px: 1,
    });
    cmds.push(DrawCmd::DrawText {
        x: x + 14,
        y: y + 14,
        text: label.to_owned(),
        color_rgb565: pal.text_dim,
        scale: Some(1),
    });
    let value_scale = if value_text.len() > 6 { 1 } else { 2 };
    let value_y = if value_scale == 1 { y + 48 } else { y + 40 };
    cmds.push(DrawCmd::DrawText {
        x: x + 14,
        y: value_y,
        text: value_text,
        color_rgb565: pal.text_hi,
        scale: Some(value_scale),
    });

    let bar_w = width.saturating_sub(28);
    let bar_x = x + 14;
    let bar_y = y + (height as i16) - 24;
    cmds.push(DrawCmd::FillRect {
        x: bar_x,
        y: bar_y,
        width: bar_w,
        height: 10,
        color_rgb565: pal.bar_bg,
    });
    let fill_w = bar_fill_width(pct, bar_w);
    if fill_w > 0 {
        cmds.push(DrawCmd::FillRect {
            x: bar_x,
            y: bar_y,
            width: fill_w,
            height: 10,
            color_rgb565: accent,
        });
    }
}

/// Compatibility wrapper rendering `snapshot` with the default Biome #1 palette.
#[must_use]
pub fn build_boring_card_draw_cmds(snapshot: &StatsSnapshot) -> Vec<DrawCmd> {
    build_stats_card_draw_cmds(snapshot, &StatsCardPalette::default())
}

/// Renders `snapshot` into a crisp `600x450` RGB565 `Vec<DrawCmd>` displaying `CPU%`, `RAM%`,
/// `CTX%`, `5H`, `7D`, and active sessions using `pal`.
#[must_use]
pub fn build_stats_card_draw_cmds(snapshot: &StatsSnapshot, pal: &StatsCardPalette) -> Vec<DrawCmd> {
    let mut cmds = Vec::with_capacity(42);

    // 1. Background + Header strip
    cmds.push(DrawCmd::Clear {
        color_rgb565: pal.bg,
    });
    cmds.push(DrawCmd::FillRect {
        x: 16,
        y: 16,
        width: CARD_WIDTH - 32,
        height: 52,
        color_rgb565: pal.surface,
    });
    cmds.push(DrawCmd::DrawRect {
        x: 16,
        y: 16,
        width: CARD_WIDTH - 32,
        height: 52,
        color_rgb565: pal.accent,
        stroke_px: 1,
    });
    cmds.push(DrawCmd::DrawText {
        x: 30,
        y: 34,
        text: "OWO STATS | SYSTEM METRICS".to_owned(),
        color_rgb565: pal.text_hi,
        scale: Some(2),
    });

    // 2. Six metric tiles (2 rows x 3 columns): CPU%, RAM%, CTX% / 5H, 7D, SESSIONS
    let tile_w: u16 = 178;
    let tile_h: u16 = 128;
    let col_x = [16i16, 211i16, 406i16];
    let row_y = [84i16, 228i16];

    let cpu_value_text =
        format_cpu_cluster_text(snapshot.cpu_pct, snapshot.p_cpu_pct, snapshot.e_cpu_pct);
    let cpu_bar_pct = match (snapshot.p_cpu_pct, snapshot.e_cpu_pct) {
        (Some(p), Some(e)) if p.is_finite() && e.is_finite() => p.max(e),
        _ => snapshot.cpu_pct,
    };
    push_metric_tile(
        &mut cmds,
        (col_x[0], row_y[0]),
        (tile_w, tile_h),
        "CPU%",
        cpu_value_text,
        Some(cpu_bar_pct),
        pal,
    );
    push_metric_tile(
        &mut cmds,
        (col_x[1], row_y[0]),
        (tile_w, tile_h),
        "RAM%",
        format_pct_opt(Some(snapshot.ram_pct)),
        Some(snapshot.ram_pct),
        pal,
    );
    push_metric_tile(
        &mut cmds,
        (col_x[2], row_y[0]),
        (tile_w, tile_h),
        "CTX%",
        format_pct_opt(snapshot.ctx_pct),
        snapshot.ctx_pct,
        pal,
    );

    push_metric_tile(
        &mut cmds,
        (col_x[0], row_y[1]),
        (tile_w, tile_h),
        "5H",
        format_pct_opt(snapshot.window_5h_pct),
        snapshot.window_5h_pct,
        pal,
    );
    push_metric_tile(
        &mut cmds,
        (col_x[1], row_y[1]),
        (tile_w, tile_h),
        "7D",
        format_pct_opt(snapshot.window_7d_pct),
        snapshot.window_7d_pct,
        pal,
    );

    // Tile 6: Active sessions count
    let sess_x = col_x[2];
    let sess_y = row_y[1];
    cmds.push(DrawCmd::FillRect {
        x: sess_x,
        y: sess_y,
        width: tile_w,
        height: tile_h,
        color_rgb565: pal.surface,
    });
    cmds.push(DrawCmd::DrawRect {
        x: sess_x,
        y: sess_y,
        width: tile_w,
        height: tile_h,
        color_rgb565: pal.border,
        stroke_px: 1,
    });
    cmds.push(DrawCmd::DrawText {
        x: sess_x + 14,
        y: sess_y + 14,
        text: "SESSIONS".to_owned(),
        color_rgb565: pal.text_dim,
        scale: Some(1),
    });
    cmds.push(DrawCmd::DrawText {
        x: sess_x + 14,
        y: sess_y + 40,
        text: format!("{} LIVE", snapshot.active_sessions),
        color_rgb565: if snapshot.active_sessions > 0 {
            pal.accent
        } else {
            pal.text_hi
        },
        scale: Some(2),
    });
    cmds.push(DrawCmd::DrawText {
        x: sess_x + 14,
        y: sess_y + 92,
        text: format!("{} TOTAL", snapshot.total_sessions),
        color_rgb565: pal.text_dim,
        scale: Some(1),
    });

    // 3. Footer bar with active sessions summary
    cmds.push(DrawCmd::FillRect {
        x: 16,
        y: 372,
        width: CARD_WIDTH - 32,
        height: 62,
        color_rgb565: pal.surface,
    });
    cmds.push(DrawCmd::DrawRect {
        x: 16,
        y: 372,
        width: CARD_WIDTH - 32,
        height: 62,
        color_rgb565: pal.border,
        stroke_px: 1,
    });
    cmds.push(DrawCmd::DrawText {
        x: 30,
        y: 396,
        text: snapshot.session_summary.clone(),
        color_rgb565: pal.text_hi,
        scale: Some(1),
    });

    cmds.push(DrawCmd::Present);
    cmds
}
