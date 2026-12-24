//! Pure 120Hz Apple Silicon display viewer core and headless seams for The OwO Line v2.

pub mod anim;
pub mod atlas_cache;
pub mod audio_queue;
pub mod biome_art;
pub mod caffeine;
pub mod clock;
pub mod drop_stage;
pub mod fps_overlay;
pub mod frame_pacing;
pub mod headless;
pub mod left_rail;
pub mod live_data;
pub mod metal_renderer;
pub mod monitor_wire;
pub(crate) mod mux_control_protocol;
pub mod mux_skin;
pub mod pack_loader;
pub mod palette;
pub mod print_view;
pub mod pty_pool;
pub mod pty_transport;
pub mod px_icon;
pub mod raster;
pub mod render_target;
pub mod right_panel;
pub mod runtime_bridge;
pub mod screensaver;
pub mod screensaver_roam;
pub mod session_ledger;
pub use owo_ctl::session_presets;
pub mod settings_view;
pub mod shell;
pub mod slot_canvas;
pub mod terminal_input;
mod terminal_link;
pub mod terminal_pane;
pub mod terminal_surface;
pub mod terminal_vt;
pub mod text_editor;
pub mod top_bar;
pub mod wire_constellation;

use serde::{Deserialize, Serialize};

/// Canonical ProMotion display target refresh rate in Hz.
pub const TARGET_REFRESH_HZ: u32 = 120;

/// Pure display-layer presentation mode (`CHARTER.md` §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    Boring,
    Fun,
}

impl DisplayMode {
    /// Returns the canonical wire string (`"boring"` or `"fun"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Boring => "boring",
            Self::Fun => "fun",
        }
    }
}

/// `⌘M` opens Monitor; `⌘M ×2` promotes to the live Wire Inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MonitorOverlay {
    #[default]
    Closed,
    Monitor,
    WireInspector,
}

impl MonitorOverlay {
    /// Cycles `Closed -> Monitor -> WireInspector -> Closed` on `⌘M`.
    #[must_use]
    pub const fn on_cmd_m(self) -> Self {
        match self {
            Self::Closed => Self::Monitor,
            Self::Monitor => Self::WireInspector,
            Self::WireInspector => Self::Closed,
        }
    }
}

/// Pure display-only Fun gate: `Fun` is available only when `owo-buddy` is installed.
#[must_use]
pub const fn resolve_display_mode(requested: DisplayMode, buddy_installed: bool) -> DisplayMode {
    match (requested, buddy_installed) {
        (DisplayMode::Fun, true) => DisplayMode::Fun,
        _ => DisplayMode::Boring,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmd_m_cycles_monitor_and_wire_inspector() {
        let s = MonitorOverlay::Closed.on_cmd_m();
        assert_eq!(s, MonitorOverlay::Monitor);
        let s = s.on_cmd_m();
        assert_eq!(s, MonitorOverlay::WireInspector);
        let s = s.on_cmd_m();
        assert_eq!(s, MonitorOverlay::Closed);
    }

    #[test]
    fn fun_mode_requires_owo_buddy_component() {
        assert_eq!(
            resolve_display_mode(DisplayMode::Fun, false),
            DisplayMode::Boring
        );
        assert_eq!(
            resolve_display_mode(DisplayMode::Fun, true),
            DisplayMode::Fun
        );
        assert_eq!(
            resolve_display_mode(DisplayMode::Boring, true),
            DisplayMode::Boring
        );
    }
}
