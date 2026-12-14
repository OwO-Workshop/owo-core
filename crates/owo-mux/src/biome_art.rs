//! Biome artwork facade enforcing Option A separation (`OwO-Workshop/owo-core-v2#135`,
//! `CHARTER.md` §5).
//!
//! - When `feature = "embedded-fun-assets"` is enabled (showcase tests / local Fun dev),
//!   re-exports the full 10-biome procedural pixel renderer (`biome_art_embedded.rs`).
//! - In default Boring builds (`default = []` / `--no-default-features`), ZERO hardcoded Fun
//!   biome artwork is compiled in; all biome render hooks are Boring no-ops and
//!   [`build_delete_fx_overlay`] renders only the deterministic linear red progress bar.

/// Projected prop FSM state passed into [`append_habitat_room_scene_with_props`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HabitatPropRenderState {
    /// Whether the left alcove prop is in an active/flaring FSM state.
    pub left_active: bool,
    /// Whether the right alcove prop is in an active/flaring FSM state.
    pub right_active: bool,
}

#[cfg(feature = "embedded-fun-assets")]
#[path = "biome_art_embedded.rs"]
mod embedded;

#[cfg(feature = "embedded-fun-assets")]
pub use embedded::*;

#[cfg(not(feature = "embedded-fun-assets"))]
mod boring_stub {
    use crate::px_icon::PixelCanvas;
    use crate::render_target::{ColorRgba, Rect, RenderScene, SceneSprite, Z_PANEL};
    use crate::DisplayMode;

    /// Base Boring `owo-mux` ships zero hardcoded Fun biome IDs (`CHARTER.md` §5).
    /// Runtime Fun biome packs are discovered from `$OWO_HOME/packs/` into [`crate::palette::PaletteRegistry`].
    pub const ALL_BIOME_IDS: [&str; 0] = [];

    /// Canonical nearest-neighbor `delete_fx` pixel canvas dimensions.
    pub const DELETE_FX_WIDTH: u32 = 140;
    pub const DELETE_FX_HEIGHT: u32 = 31;

    /// Canonical hold-to-delete duration (`1600ms`, matching `HOLD_DELETE_THRESHOLD_MS`).
    pub const DELETE_FX_DURATION_MS: u64 = 1_600;

    /// Primary chrome panel rectangles passed to [`append_primary_frame_ornaments`].
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct PrimaryFrameRects {
        pub top_bar: Rect,
        pub left_rail: Rect,
        pub main_term: Rect,
        pub right_panel: Option<Rect>,
    }

    impl PrimaryFrameRects {
        #[must_use]
        pub const fn new(
            top_bar: Rect,
            left_rail: Rect,
            main_term: Rect,
            right_panel: Option<Rect>,
        ) -> Self {
            Self {
                top_bar,
                left_rail,
                main_term,
                right_panel,
            }
        }
    }

    /// Rendered hold-to-delete overlay sprite plus optional border tint and shake offsets.
    #[derive(Debug, Clone)]
    pub struct DeleteFxRender {
        pub sprite: SceneSprite,
        pub border_override: Option<ColorRgba>,
        pub shake_dx: f64,
        pub shake_dy: f64,
    }

    pub fn append_biome_backdrop(
        _scene: &mut RenderScene,
        _biome_id: &str,
        _viewport_w: f64,
        _viewport_h: f64,
        _now_ms: u64,
        _reduce_motion: bool,
    ) {
    }

    pub fn append_biome_frame_texture(
        _scene: &mut RenderScene,
        _biome_id: &str,
        _frame_rect: Rect,
        _z: u8,
    ) {
    }

    pub fn append_primary_frame_ornaments(
        _scene: &mut RenderScene,
        _biome_id: &str,
        _rects: PrimaryFrameRects,
        _now_ms: u64,
        _reduce_motion: bool,
    ) {
    }

    pub fn append_modal_ornaments(
        _scene: &mut RenderScene,
        _biome_id: &str,
        _modal_rect: Rect,
        _now_ms: u64,
        _reduce_motion: bool,
    ) {
    }

    pub fn append_space_top_bar_pcb_corners(_scene: &mut RenderScene, _top: Rect, _z: u8) {}

    pub fn append_space_led_bank(_scene: &mut RenderScene, _rect: Rect, _z: u8, _now_ms: u64) {}

    pub fn append_habitat_room_scene(
        _scene: &mut RenderScene,
        _biome_id: &str,
        _room_rect: Rect,
        _now_ms: u64,
        _reduce_motion: bool,
    ) {
    }

    pub fn append_habitat_room_scene_with_props(
        _scene: &mut RenderScene,
        _biome_id: &str,
        _room_rect: Rect,
        _now_ms: u64,
        _reduce_motion: bool,
        _props: super::HabitatPropRenderState,
    ) {
    }

    pub fn append_helper_hallway_scene(
        _scene: &mut RenderScene,
        _biome_id: &str,
        _room_rect: Rect,
        _now_ms: u64,
        _reduce_motion: bool,
    ) {
    }

    pub fn append_dressing_room_scene(
        _scene: &mut RenderScene,
        _biome_id: &str,
        _room_rect: Rect,
        _z: u8,
    ) {
    }

    /// Renders a deterministic Boring linear hold-to-delete progress overlay (zero Fun biome shaders).
    #[must_use]
    pub fn build_delete_fx_overlay(
        session_id: &str,
        _biome_id: &str,
        _display_mode: DisplayMode,
        _reduce_motion: bool,
        elapsed_ms: u64,
        card_rect: Rect,
        _seed: u64,
    ) -> DeleteFxRender {
        let w = DELETE_FX_WIDTH as i32;
        let h = DELETE_FX_HEIGHT as i32;
        let raw_t = ((elapsed_ms as f64) / (DELETE_FX_DURATION_MS as f64)).clamp(0.0, 1.0);
        let mut c = PixelCanvas::new(DELETE_FX_WIDTH, DELETE_FX_HEIGHT);
        let fill_w = ((f64::from(w) * raw_t).round() as i32).clamp(0, w);
        if fill_w > 0 {
            c.rect(0, 0, fill_w, h, ColorRgba::rgba(248, 113, 113, 96));
            c.rect(0, h - 2, fill_w, 2, ColorRgba::rgb(248, 113, 113));
        }
        let sprite = SceneSprite::new(
            format!("delete_fx_{session_id}"),
            card_rect,
            DELETE_FX_WIDTH,
            DELETE_FX_HEIGHT,
            c.into_arc(),
        )
        .with_z_layer(Z_PANEL + 2);
        DeleteFxRender {
            sprite,
            border_override: Some(ColorRgba::rgb(248, 113, 113)),
            shake_dx: 0.0,
            shake_dy: 0.0,
        }
    }
}

#[cfg(not(feature = "embedded-fun-assets"))]
pub use boring_stub::*;
