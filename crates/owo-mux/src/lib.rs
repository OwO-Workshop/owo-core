//! Pure 120Hz Apple Silicon display viewer core and headless seams for The OwO Line v2.

pub mod anim;
pub mod atlas_cache;
pub mod audio_queue;
pub mod biome_art;
pub mod caffeine;
pub mod calc_view;
pub mod clock;
pub mod display_pack_store;
pub mod drop_stage;
pub mod external_view;
pub mod fps_overlay;
pub mod frame_pacing;
pub mod headless;
pub mod host_probe;
pub mod left_rail;
pub mod live_data;
pub mod metal_renderer;
pub mod monitor_wire;
pub(crate) mod mux_control_session;
pub mod mux_controller;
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
pub use owo_packs::ChromeStyle;
pub mod settings_view;
pub mod shell;
pub mod slot_canvas;
pub mod surface_registry;
pub mod terminal_input;
mod terminal_link;
pub mod terminal_surface;
pub mod terminal_vt;
pub mod terminal_workspace;
pub mod text_editor;
pub mod top_bar;
pub mod wire_constellation;
pub mod workspace_data_engine;

/// Canonical ProMotion display target refresh rate in Hz.
pub const TARGET_REFRESH_HZ: u32 = 120;

/// Returns the canonical wire string for [`ChromeStyle`] (`"minimal"` or `"pixel"`).
#[must_use]
pub const fn chrome_style_as_str(style: ChromeStyle) -> &'static str {
    match style {
        ChromeStyle::Minimal => "minimal",
        ChromeStyle::Pixel => "pixel",
    }
}

/// Derives the `CHARTER.md` §9 `CaptureResult.display_mode` wire string from [`ChromeStyle`].
#[must_use]
pub const fn chrome_style_wire_display_mode(style: ChromeStyle) -> &'static str {
    match style {
        ChromeStyle::Minimal => "boring",
        ChromeStyle::Pixel => "fun",
    }
}

/// `⌘M` opens Monitor; `⌘M ×2` promotes to the live Wire Inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MonitorOverlay {
    /// Monitor overlay is hidden; normal workspace rendering is active.
    #[default]
    Closed,
    /// Compact health, permissions, and daemon status overlay is visible.
    Monitor,
    /// Expanded live control-plane wire traffic and log inspector is visible.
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
    fn chrome_style_wire_mapping_matches_charter_section_9() {
        assert_eq!(chrome_style_as_str(ChromeStyle::Minimal), "minimal");
        assert_eq!(chrome_style_as_str(ChromeStyle::Pixel), "pixel");
        assert_eq!(
            chrome_style_wire_display_mode(ChromeStyle::Minimal),
            "boring"
        );
        assert_eq!(chrome_style_wire_display_mode(ChromeStyle::Pixel), "fun");
    }
}
