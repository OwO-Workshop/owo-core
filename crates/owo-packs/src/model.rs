use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Schema identifiers for OwO v2 pack manifests.
pub const SCHEMA_SPRITE: &str = "owo.sprite.v1";
pub const SCHEMA_BIOME: &str = "owo.biome-pack.v1";
pub const SCHEMA_BIOME_V2: &str = "owo.biome-pack.v2";
pub const SCHEMA_BUDDY: &str = "owo.buddy-personality.v1";
pub const SCHEMA_GEAR: &str = "owo.gear-pack.v1";
pub const SCHEMA_PROP: &str = "owo.prop-pack.v1";
pub const SCHEMA_AUDIO: &str = "owo.audio-pack.v1";
pub const SCHEMA_SKIN: &str = "owo.skin-pack.v1";

/// High-level pack family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackKind {
    Sprite,
    Biome,
    Buddy,
    Gear,
    Prop,
    Audio,
    Skin,
}

/// Unified manifest enum across all OwO v2 pack contracts.
///
/// Construct via [`crate::parse_manifest_str`], [`crate::load_pack`], or [`crate::validate_pack`]
/// so schema dispatch is always fail-closed.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum PackManifest {
    Biome(Box<BiomePack>),
    Buddy(Box<BuddyPersonality>),
    Gear(Box<GearPack>),
    Prop(Box<PropPack>),
    Audio(Box<AudioPack>),
    Skin(Box<SkinPack>),
    Sprite(Box<SpriteDescriptor>),
}

impl PackManifest {
    pub fn kind(&self) -> PackKind {
        match self {
            Self::Sprite(_) => PackKind::Sprite,
            Self::Biome(_) => PackKind::Biome,
            Self::Buddy(_) => PackKind::Buddy,
            Self::Gear(_) => PackKind::Gear,
            Self::Prop(_) => PackKind::Prop,
            Self::Audio(_) => PackKind::Audio,
            Self::Skin(_) => PackKind::Skin,
        }
    }

    pub fn pack_id(&self) -> Option<&str> {
        match self {
            Self::Sprite(_) => None,
            Self::Biome(b) => Some(&b.id),
            Self::Buddy(b) => Some(&b.id),
            Self::Gear(g) => Some(&g.id),
            Self::Prop(p) => Some(&p.id),
            Self::Audio(a) => Some(&a.id),
            Self::Skin(s) => Some(&s.id),
        }
    }
}

/// Unified `owo.sprite.v1` descriptor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpriteDescriptor {
    #[serde(default)]
    pub schema: Option<String>,
    pub sheet_path: String,
    pub frame_w: u32,
    pub frame_h: u32,
    #[serde(default)]
    pub silhouette_tint: bool,
    #[serde(default)]
    pub sockets: BTreeMap<String, SocketPoint>,
    pub animations: BTreeMap<String, AnimationSpec>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocketPoint {
    pub x: i32,
    pub y: i32,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnimationSpec {
    pub row: u32,
    pub frames: u32,
    pub fps: f64,
    #[serde(rename = "loop", default = "default_true")]
    pub loop_anim: bool,
    #[serde(default)]
    pub fallback: Option<String>,
    #[serde(default)]
    pub luma_scale: Option<f64>,
    #[serde(default)]
    pub bob: Option<Vec<BobOffset>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BobOffset {
    pub dx: i32,
    pub dy: i32,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// `owo.biome-pack.v1` / `owo.biome-pack.v2` manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BiomePack {
    pub schema: String,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub short_label: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub mode: Option<BiomeMode>,
    #[serde(default)]
    pub chrome_style: Option<ChromeStyle>,
    #[serde(default)]
    pub slot_mode: Option<SlotMode>,
    #[serde(default)]
    pub show_habitat: Option<bool>,
    #[serde(default)]
    pub default_color_scheme: Option<String>,
    #[serde(default)]
    pub color_schemes: Option<Vec<ColorSchemeSpec>>,
    pub palette: Palette,
    #[serde(default)]
    pub frame_style: Option<FrameStyle>,
    #[serde(default)]
    pub icons: Option<IconSlots>,
    #[serde(default)]
    pub corner_ornaments: Option<CornerOrnaments>,
    #[serde(default)]
    pub edge_decor: Option<EdgeDecor>,
    #[serde(default)]
    pub ornaments: Option<BiomeOrnaments>,
    #[serde(default)]
    pub rooms: Option<Rooms>,
    #[serde(default)]
    pub backdrop_fx: Option<BackdropFx>,
    #[serde(default)]
    pub delete_fx: Option<DeleteFx>,
    #[serde(default)]
    pub audio: Option<AudioRef>,
    #[serde(default)]
    pub biome_auto_hat: Option<String>,
    #[serde(default)]
    pub speak_pill_skin: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl BiomePack {
    /// Returns the effective chrome style (`chrome_style` if specified, otherwise derived from
    /// legacy `mode`, defaulting to `ChromeStyle::Minimal`).
    #[must_use]
    pub const fn effective_chrome_style(&self) -> ChromeStyle {
        match self.chrome_style {
            Some(style) => style,
            None => match self.mode {
                Some(BiomeMode::Pixel) => ChromeStyle::Pixel,
                Some(BiomeMode::Boring) | None => ChromeStyle::Minimal,
            },
        }
    }

    /// Returns the effective `268×92` left-rail slot mode (`slot_mode` if specified, otherwise
    /// derived from `show_habitat` / `effective_chrome_style()`).
    #[must_use]
    pub const fn effective_slot_mode(&self) -> SlotMode {
        match self.slot_mode {
            Some(mode) => mode,
            None => match self.show_habitat {
                Some(true) => SlotMode::Habitat,
                Some(false) => SlotMode::Metrics,
                None => match self.effective_chrome_style() {
                    ChromeStyle::Pixel => SlotMode::Habitat,
                    ChromeStyle::Minimal => SlotMode::Metrics,
                },
            },
        }
    }

    /// Returns whether the habitat diorama should be shown (`true` iff `effective_slot_mode() == SlotMode::Habitat`).
    #[must_use]
    pub const fn effective_show_habitat(&self) -> bool {
        matches!(self.effective_slot_mode(), SlotMode::Habitat)
    }

    /// Collects all relative PNG asset paths referenced by `owo.biome-pack.v2` visual trees
    /// (`backdrop_fx.layers`, `rooms.habitat_diorama`, `ornaments`).
    #[must_use]
    pub fn referenced_v2_png_assets(&self) -> Vec<&str> {
        let mut out = Vec::new();
        if let Some(layers) = self.backdrop_fx.as_ref().and_then(|fx| fx.layers.as_ref()) {
            if let Some(tile) = &layers.tile_sprite {
                out.push(tile.asset.as_str());
            }
            for particles in layers
                .particles
                .iter()
                .chain(layers.extra_particles.as_deref())
            {
                if let BackdropParticlesSpec::Bats { asset, .. } = particles {
                    out.push(asset.as_str());
                }
            }
            for creature in &layers.creatures {
                for f in &creature.frames {
                    out.push(f.as_str());
                }
            }
        }
        if let Some(diorama) = self.rooms.as_ref().and_then(|r| r.habitat_diorama.as_ref()) {
            out.push(diorama.ground_asset.as_str());
            for f in &diorama.prop_left_frames {
                out.push(f.as_str());
            }
            for f in &diorama.prop_right_frames {
                out.push(f.as_str());
            }
            if let Some(hearts) = &diorama.hearts {
                out.push(hearts.filled_asset.as_str());
                out.push(hearts.empty_asset.as_str());
            }
            if let Some(poof) = &diorama.poof {
                if let Some(asset) = &poof.asset {
                    out.push(asset.as_str());
                }
                if let Some(frames) = &poof.frames {
                    for f in frames {
                        out.push(f.as_str());
                    }
                }
            }
            for extra in &diorama.extras {
                match extra {
                    HabitatExtraSpec::SwayingKelp { frames, .. } => {
                        for f in frames {
                            out.push(f.as_str());
                        }
                    }
                    HabitatExtraSpec::SwimmingFish { frames, .. } => {
                        for f in frames {
                            out.push(f.as_str());
                        }
                    }
                    HabitatExtraSpec::CornerSpider {
                        web_asset,
                        spider_frames,
                        ..
                    } => {
                        out.push(web_asset.as_str());
                        for f in spider_frames {
                            out.push(f.as_str());
                        }
                    }
                }
            }
        }
        if let Some(ornaments) = &self.ornaments {
            for p in ornaments
                .top_bar_underlay
                .iter()
                .chain(ornaments.primary.iter())
                .chain(ornaments.modal.iter())
            {
                match &p.spec {
                    OrnamentSpec::Sprite { frames, .. } => {
                        for f in frames {
                            out.push(f.as_str());
                        }
                    }
                    OrnamentSpec::FourCornersSprite { asset, .. }
                    | OrnamentSpec::TiledBanner { asset, .. } => {
                        out.push(asset.as_str());
                    }
                    OrnamentSpec::ArcadeHud {
                        heart_asset,
                        coin_asset,
                        ..
                    } => {
                        out.push(heart_asset.as_str());
                        out.push(coin_asset.as_str());
                    }
                    OrnamentSpec::RoamingSpider { frames, .. } => {
                        for f in frames {
                            out.push(f.as_str());
                        }
                    }
                    OrnamentSpec::LedBank { .. }
                    | OrnamentSpec::KeycapCharms { .. }
                    | OrnamentSpec::SonarBeacon { .. }
                    | OrnamentSpec::GutterPetals { .. }
                    | OrnamentSpec::ModalPetals { .. } => {}
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BiomeMode {
    Boring,
    Pixel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChromeStyle {
    Minimal,
    Pixel,
}

/// Behavior of the fixed `268×92` left-rail top strip (`STATUS_STRIP_HEIGHT = 92.0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotMode {
    Metrics,
    Habitat,
}

impl SlotMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Metrics => "metrics",
            Self::Habitat => "habitat",
        }
    }
}

/// Built-in color scheme preset declared inside Biome #1 (`spec/packs/biomes/minimal/biome.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColorSchemeSpec {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub short_label: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub border_width: Option<u32>,
    pub palette: Palette,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Palette {
    pub bg: String,
    pub surface: String,
    pub chrome: String,
    pub border: String,
    #[serde(default)]
    pub border_hi: Option<String>,
    #[serde(default)]
    pub term_bg: Option<String>,
    pub accent: String,
    pub glow: String,
    pub text: String,
    pub muted: String,
    #[serde(default)]
    pub accent2: Option<String>,
    #[serde(default)]
    pub panel: Option<String>,
    #[serde(default)]
    pub panel2: Option<String>,
    #[serde(default)]
    pub ok: Option<String>,
    #[serde(default)]
    pub warn: Option<String>,
    #[serde(default)]
    pub err: Option<String>,
    #[serde(default)]
    pub idle: Option<String>,
    #[serde(default)]
    pub drag: Option<String>,
    #[serde(default)]
    pub shadow: Option<String>,
    #[serde(default)]
    pub scrollbar_track: Option<String>,
    #[serde(default)]
    pub scrollbar_thumb: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameStyle {
    #[serde(default)]
    pub border_width: Option<u32>,
    #[serde(default)]
    pub border_radius: Option<u32>,
    #[serde(default)]
    pub pattern: Option<String>,
    #[serde(default)]
    pub texture: Option<FrameTextureSpec>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameTextureKind {
    Dots,
    HLines,
    VLines,
    Grid,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameTextureSpec {
    pub kind: FrameTextureKind,
    pub id_prefix: String,
    pub step_x: f64,
    pub step_y: f64,
    #[serde(default)]
    pub offset_x: f64,
    #[serde(default)]
    pub offset_y: f64,
    pub width: f64,
    pub height: f64,
    pub color: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VisualSlot {
    Path(String),
    Sprite(Box<SpriteDescriptor>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IconSlots {
    #[serde(default)]
    pub status_lamp: Option<VisualSlot>,
    #[serde(default)]
    pub status_lamp_ok: Option<VisualSlot>,
    #[serde(default)]
    pub status_lamp_warn: Option<VisualSlot>,
    #[serde(default)]
    pub status_lamp_err: Option<VisualSlot>,
    #[serde(default)]
    pub status_lamp_idle: Option<VisualSlot>,
    #[serde(default)]
    pub folder_closed: Option<VisualSlot>,
    #[serde(default)]
    pub folder_open: Option<VisualSlot>,
    #[serde(default)]
    pub terminal: Option<VisualSlot>,
    #[serde(default)]
    pub tickets: Option<VisualSlot>,
    #[serde(default)]
    pub speak: Option<VisualSlot>,
    #[serde(default)]
    pub files: Option<VisualSlot>,
    #[serde(default)]
    pub settings: Option<VisualSlot>,
    #[serde(default)]
    pub close: Option<VisualSlot>,
    #[serde(default)]
    pub dpad: Option<VisualSlot>,
    #[serde(default)]
    pub product_mux: Option<VisualSlot>,
    #[serde(default)]
    pub product_speak: Option<VisualSlot>,
    #[serde(default)]
    pub product_hardware: Option<VisualSlot>,
    #[serde(default)]
    pub product_macros: Option<VisualSlot>,
    #[serde(default)]
    pub product_control: Option<VisualSlot>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl IconSlots {
    pub(crate) fn named_slots(&self) -> [(&'static str, &Option<VisualSlot>); 19] {
        [
            ("icons.status_lamp", &self.status_lamp),
            ("icons.status_lamp_ok", &self.status_lamp_ok),
            ("icons.status_lamp_warn", &self.status_lamp_warn),
            ("icons.status_lamp_err", &self.status_lamp_err),
            ("icons.status_lamp_idle", &self.status_lamp_idle),
            ("icons.folder_closed", &self.folder_closed),
            ("icons.folder_open", &self.folder_open),
            ("icons.terminal", &self.terminal),
            ("icons.tickets", &self.tickets),
            ("icons.speak", &self.speak),
            ("icons.files", &self.files),
            ("icons.settings", &self.settings),
            ("icons.close", &self.close),
            ("icons.dpad", &self.dpad),
            ("icons.product_mux", &self.product_mux),
            ("icons.product_speak", &self.product_speak),
            ("icons.product_hardware", &self.product_hardware),
            ("icons.product_macros", &self.product_macros),
            ("icons.product_control", &self.product_control),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CornerOrnaments {
    #[serde(default)]
    pub tl: Option<VisualSlot>,
    #[serde(default)]
    pub tr: Option<VisualSlot>,
    #[serde(default)]
    pub bl: Option<VisualSlot>,
    #[serde(default)]
    pub br: Option<VisualSlot>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CornerOrnaments {
    pub(crate) fn named_slots(&self) -> [(&'static str, &Option<VisualSlot>); 4] {
        [
            ("corner_ornaments.tl", &self.tl),
            ("corner_ornaments.tr", &self.tr),
            ("corner_ornaments.bl", &self.bl),
            ("corner_ornaments.br", &self.br),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgeDecor {
    #[serde(default)]
    pub top: Option<VisualSlot>,
    #[serde(default)]
    pub bottom: Option<VisualSlot>,
    #[serde(default)]
    pub left: Option<VisualSlot>,
    #[serde(default)]
    pub right: Option<VisualSlot>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl EdgeDecor {
    pub(crate) fn named_slots(&self) -> [(&'static str, &Option<VisualSlot>); 4] {
        [
            ("edge_decor.top", &self.top),
            ("edge_decor.bottom", &self.bottom),
            ("edge_decor.left", &self.left),
            ("edge_decor.right", &self.right),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rooms {
    #[serde(default)]
    pub habitat: Option<VisualSlot>,
    #[serde(default)]
    pub alcove: Option<VisualSlot>,
    #[serde(default)]
    pub hallway: Option<VisualSlot>,
    #[serde(default)]
    pub dressing_room: Option<VisualSlot>,
    #[serde(default)]
    pub habitat_diorama: Option<HabitatDioramaSpec>,
    #[serde(default)]
    pub hallway_sconces: Option<HallwaySconcesSpec>,
    #[serde(default)]
    pub props: Option<Vec<PropRef>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Rooms {
    pub(crate) fn named_slots(&self) -> [(&'static str, &Option<VisualSlot>); 4] {
        [
            ("rooms.habitat", &self.habitat),
            ("rooms.alcove", &self.alcove),
            ("rooms.hallway", &self.hallway),
            ("rooms.dressing_room", &self.dressing_room),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PropRef {
    Path(String),
    Inline(Box<PropPack>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackdropFx {
    pub preset: BackdropPreset,
    #[serde(default)]
    pub density: Option<u32>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub speed: Option<f64>,
    #[serde(default)]
    pub layers: Option<BackdropLayersSpec>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackdropPreset {
    Embers,
    Stars,
    Snow,
    Bubbles,
    Petals,
    Fireflies,
    Bats,
    Spores,
    Arcade,
    Fireworks,
    Pegboard,
    None,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackdropLayersSpec {
    #[serde(default)]
    pub glows: Vec<BackdropGlowSpec>,
    #[serde(default)]
    pub bands: Option<BackdropBandsSpec>,
    #[serde(default)]
    pub grid: Option<BackdropGridSpec>,
    #[serde(default)]
    pub tile_sprite: Option<BackdropTileSpriteSpec>,
    #[serde(default)]
    pub scanlines: Option<BackdropScanlinesSpec>,
    #[serde(default)]
    pub particles: Option<BackdropParticlesSpec>,
    #[serde(default)]
    pub extra_particles: Option<Box<BackdropParticlesSpec>>,
    #[serde(default)]
    pub creatures: Vec<BackdropCreatureSpec>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackdropGlowSpec {
    pub id: String,
    pub x_pct: f64,
    pub y_pct: f64,
    #[serde(default)]
    pub y_px: Option<f64>,
    #[serde(default)]
    pub radius_pct: Option<f64>,
    #[serde(default)]
    pub radius_px: Option<f64>,
    pub stops: [String; 3],
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BandAxis {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackdropBandsSpec {
    pub id_prefix: String,
    pub axis: BandAxis,
    pub step: f64,
    pub thickness: f64,
    #[serde(default)]
    pub offset: f64,
    pub color: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackdropGridSpec {
    pub id_prefix: String,
    pub step: f64,
    pub h_color: String,
    pub v_color: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackdropTileSpriteSpec {
    pub id_prefix: String,
    pub asset: String,
    pub tile_w: u32,
    pub tile_h: u32,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackdropScanlinesSpec {
    pub id_prefix: String,
    pub step: f64,
    pub thickness: f64,
    pub period_ms: u64,
    pub min_shimmer: f64,
    pub amp_shimmer: f64,
    pub base_alpha: f64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FireworkBurstSpec {
    pub x_pct: f64,
    pub y_pct: f64,
    pub c1: String,
    pub c2: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatLaneSpec {
    pub y_pct: f64,
    pub period_ms: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackdropParticlesSpec {
    Embers {
        id_prefix: String,
        seed_prefix: String,
        period_ms: u64,
        steps: u64,
        size: f64,
        color: String,
        glow_color: String,
        glow_radius: f64,
        #[serde(default)]
        alternate_color: Option<String>,
        #[serde(default)]
        alternate_glow_color: Option<String>,
        #[serde(default)]
        fade_edges: bool,
        points: Vec<[f64; 2]>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Stars {
        id_prefix: String,
        seed_prefix: String,
        period_ms: u64,
        color: String,
        points: Vec<[f64; 3]>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Snow {
        id_prefix: String,
        seed_prefix: String,
        color: String,
        cols: Vec<u32>,
        base_period_ms: u64,
        step_period_ms: u64,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Bubbles {
        id_prefix: String,
        seed_prefix: String,
        fill_color: String,
        border_color: String,
        cols: Vec<u32>,
        base_period_ms: u64,
        step_period_ms: u64,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Petals {
        id_prefix: String,
        seed_prefix: String,
        color: String,
        shadow_color: String,
        cols: Vec<u32>,
        base_period_ms: u64,
        step_period_ms: u64,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Fireworks {
        id_prefix: String,
        seed_prefix: String,
        period_ms: u64,
        bursts: Vec<FireworkBurstSpec>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Bats {
        id_prefix: String,
        seed_prefix: String,
        asset: String,
        draw_w: f64,
        draw_h: f64,
        lanes: Vec<BatLaneSpec>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackdropCreatureKind {
    Jellyfish,
    BackdropFish,
    Manta,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackdropCreatureSpec {
    pub id: String,
    pub kind: BackdropCreatureKind,
    pub frames: [String; 2],
    pub draw_w: f64,
    pub draw_h: f64,
    #[serde(default)]
    pub glow_stops: Option<[String; 3]>,
    #[serde(default)]
    pub glow_dx: f64,
    #[serde(default)]
    pub glow_dy: f64,
    #[serde(default)]
    pub glow_radius: Option<f64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HorizontalAnchor {
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HabitatExtraSpec {
    SwayingKelp {
        id: String,
        anchor: HorizontalAnchor,
        dx: f64,
        dy_from_bottom: f64,
        flip_x: bool,
        draw_w: f64,
        draw_h: f64,
        frames: Vec<String>,
        period_ms: u64,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    SwimmingFish {
        id: String,
        frames: [String; 2],
        draw_w: f64,
        draw_h: f64,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    CornerSpider {
        web_id: String,
        web_asset: String,
        spider_id: String,
        spider_frames: [String; 2],
        silk_color: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HabitatHeartsSpec {
    pub filled_asset: String,
    pub empty_asset: String,
    #[serde(default)]
    pub glow_color: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Visual particle style for biome-dictated Screensaver entry/exit poof transitions (`#404`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HabitatPoofStyle {
    Embers,
    Petals,
    Glitch,
    Bubbles,
    Starlight,
    Snowflakes,
    Ectoplasm,
    Sparks,
    Spores,
    Fireworks,
    Puff,
}

/// Optional biome-dictated poof transition spec under `rooms.habitat_diorama.poof` (`#404`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HabitatPoofSpec {
    pub style: HabitatPoofStyle,
    pub colors: Vec<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub frames: Option<Vec<String>>,
    #[serde(default)]
    pub asset: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HabitatDioramaSpec {
    pub sky_stops: [String; 3],
    pub ground_asset: String,
    pub prop_left_frames: [String; 2],
    pub prop_right_frames: [String; 2],
    #[serde(default)]
    pub prop_left_period_ms: Option<u64>,
    #[serde(default)]
    pub prop_right_period_ms: Option<u64>,
    pub accent_color: String,
    pub sub_color: String,
    #[serde(default)]
    pub hearts: Option<HabitatHeartsSpec>,
    #[serde(default)]
    pub poof: Option<HabitatPoofSpec>,
    #[serde(default)]
    pub extras: Vec<HabitatExtraSpec>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HallwaySconcesSpec {
    pub color: String,
    pub x_positions: Vec<f64>,
    pub y_norm: f64,
    pub radius: f64,
    pub period_ms: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BiomeOrnaments {
    #[serde(default)]
    pub top_bar_underlay: Vec<OrnamentPlacement>,
    #[serde(default)]
    pub primary: Vec<OrnamentPlacement>,
    #[serde(default)]
    pub modal: Vec<OrnamentPlacement>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrnamentTarget {
    TopBar,
    LeftRail,
    MainTerm,
    RightPanel,
    Modal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrnamentAnchor {
    Tl,
    Tr,
    Bl,
    Br,
    TopSpan,
    BottomSpan,
    Rect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrnamentPlacement {
    pub id: String,
    pub target: OrnamentTarget,
    pub anchor: OrnamentAnchor,
    #[serde(default)]
    pub dx: f64,
    #[serde(default)]
    pub dy: f64,
    #[serde(default)]
    pub flip_x: bool,
    pub spec: OrnamentSpec,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlowPulseMode {
    Static,
    Step3,
    Sine,
    Wave6,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrnamentGlowSpec {
    pub dx: f64,
    pub dy: f64,
    pub radius: f64,
    pub stops: [String; 3],
    #[serde(default)]
    pub pulse_period_ms: Option<u64>,
    #[serde(default)]
    pub pulse_mode: Option<GlowPulseMode>,
    #[serde(default)]
    pub min_scale: Option<f64>,
    #[serde(default)]
    pub amp_scale: Option<f64>,
    #[serde(default)]
    pub min_alpha: Option<f64>,
    #[serde(default)]
    pub amp_alpha: Option<f64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedEntrySpec {
    pub color: String,
    pub period_ms: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeycapCharmSpec {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    pub bg: String,
    pub fg: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanXMode {
    WidthMinus,
    WidthFrac,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OrnamentSpec {
    Sprite {
        frames: Vec<String>,
        draw_w: f64,
        draw_h: f64,
        #[serde(default)]
        stretch_to_width: bool,
        #[serde(default)]
        width_pad: f64,
        #[serde(default)]
        period_ms: Option<u64>,
        #[serde(default)]
        jitter_pct: Option<u8>,
        #[serde(default)]
        sway_px: Option<f64>,
        #[serde(default)]
        sway_period_ms: Option<u64>,
        #[serde(default)]
        glow: Option<OrnamentGlowSpec>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    FourCornersSprite {
        asset: String,
        draw_w: f64,
        draw_h: f64,
        inset: f64,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    TiledBanner {
        asset: String,
        swag_w: f64,
        swag_h: f64,
        #[serde(default)]
        bulb_colors: Vec<String>,
        #[serde(default)]
        bulb_period_ms: Option<u64>,
        #[serde(default)]
        star_color: Option<String>,
        #[serde(default)]
        star_period_ms: Option<u64>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    LedBank {
        bg: String,
        border: String,
        leds: Vec<LedEntrySpec>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    KeycapCharms {
        pin_color: String,
        border_color: String,
        charms: Vec<KeycapCharmSpec>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    SonarBeacon {
        color: String,
        period_ms: u64,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ArcadeHud {
        bg: String,
        border: String,
        heart_asset: String,
        coin_asset: String,
        led_color: String,
        led_period_ms: u64,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    RoamingSpider {
        frames: [String; 2],
        corner_flip_x: bool,
        span_x_mode: SpanXMode,
        span_x_param: f64,
        span_x_max: f64,
        drop_y: f64,
        sprite_w: f64,
        sprite_h: f64,
        silk_color: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    GutterPetals {
        color: String,
        shadow_color: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ModalPetals {
        color: String,
        period_ms: u64,
        x_fracs: Vec<f64>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeleteFx {
    Path(String),
    Inline(DeleteFxSpec),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeleteFxSpec {
    #[serde(default)]
    pub preset: Option<String>,
    pub hold_ms: u64,
    #[serde(default)]
    pub easing: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AudioRef {
    Path(String),
    Inline(Box<AudioPack>),
}

/// `owo.buddy-personality.v1` manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuddyPersonality {
    pub schema: String,
    pub id: String,
    pub label: String,
    #[serde(rename = "trait")]
    pub trait_label: String,
    pub bio: String,
    #[serde(default)]
    pub voice_prompt: Option<String>,
    #[serde(default)]
    pub face_expression: Option<String>,
    pub sprite: SpriteDescriptor,
    pub pace: BuddyPace,
    pub quips: BuddyQuips,
    #[serde(default)]
    pub pairing: Option<BuddyPairing>,
    #[serde(default)]
    pub oled: Option<BuddyOled>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuddyPace {
    pub speed: f64,
    pub nap_chance: f64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuddyQuips {
    pub idle: Vec<String>,
    pub work: Vec<String>,
    pub react: Vec<String>,
    #[serde(default)]
    pub alert: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuddyPairing {
    #[serde(default)]
    pub hat: Option<String>,
    #[serde(default)]
    pub accessory: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuddyOled {
    #[serde(default)]
    pub color_token: Option<String>,
    #[serde(default)]
    pub accent_hex: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// `owo.gear-pack.v1` manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GearPack {
    pub schema: String,
    pub id: String,
    pub label: String,
    pub slot: String,
    #[serde(default)]
    pub socket: Option<String>,
    #[serde(default)]
    pub z_order: Option<i32>,
    #[serde(default)]
    pub silhouette_tint: bool,
    #[serde(default)]
    pub offset: Option<GearOffset>,
    #[serde(default)]
    pub static_path: Option<String>,
    #[serde(default)]
    pub sprite: Option<SpriteDescriptor>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GearOffset {
    pub dx: i32,
    pub dy: i32,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// `owo.prop-pack.v1` bounded declarative FSM manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropPack {
    pub schema: String,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub slot: Option<PropSlot>,
    pub sprite: SpriteDescriptor,
    pub initial_state: String,
    #[serde(default)]
    pub max_transitions_per_sec: Option<u32>,
    pub states: BTreeMap<String, PropState>,
    pub triggers: Vec<PropTrigger>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropSlot {
    Left,
    Right,
    Either,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropState {
    pub animation: String,
    #[serde(default)]
    pub quip: Option<String>,
    #[serde(default)]
    pub audio_cue: Option<String>,
    #[serde(default)]
    pub auto_next: Option<PropAutoNext>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropAutoNext {
    pub to: String,
    pub after_ms: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropTrigger {
    pub from: String,
    pub event: PropTriggerEvent,
    pub to: String,
    #[serde(default)]
    pub audio_cue: Option<String>,
    #[serde(default)]
    pub cooldown_ms: Option<u64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropTriggerEvent {
    Tap,
    DoubleTap,
    Hover,
    BuddyArrive,
    BuddyDepart,
    Timer,
    MacroFire,
    BuildGreen,
    BuildFail,
}

/// `owo.audio-pack.v1` manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioPack {
    pub schema: String,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub default_enabled: Option<bool>,
    #[serde(default)]
    pub respect_speak_mute: Option<bool>,
    #[serde(default)]
    pub sfx: Option<BTreeMap<String, SfxCue>>,
    #[serde(default)]
    pub ambient: Option<BTreeMap<String, AmbientTrack>>,
    #[serde(default)]
    pub tones: Option<TonesSpec>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SfxCue {
    pub path: String,
    pub byte_len: u64,
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub bit_depth: u16,
    #[serde(default)]
    pub gain: Option<f64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AmbientTrack {
    pub path: String,
    pub codec: String,
    pub byte_len: u64,
    #[serde(rename = "loop", default = "default_true")]
    pub loop_track: bool,
    #[serde(default)]
    pub gain: Option<f64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TonesSpec {
    pub path: String,
    pub byte_len: u64,
    #[serde(default)]
    pub presets: Option<BTreeMap<String, Vec<ToneStep>>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToneStep {
    pub freq_hz: u32,
    pub duration_ms: u32,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// `owo.skin-pack.v1` presentation-only skin manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkinPack {
    pub schema: String,
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub chrome_style: Option<ChromeStyle>,
    /// Deprecated v1 alias (`"boring"` / `"fun"`) accepted for existing skin fixtures.
    #[serde(default, rename = "mode", skip_serializing_if = "Option::is_none")]
    pub legacy_mode: Option<String>,
    #[serde(default)]
    pub palette_id: Option<String>,
    #[serde(default)]
    pub tokens: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub chrome: Option<SkinChrome>,
    #[serde(default)]
    pub ornaments: Option<Vec<SkinOrnament>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl SkinPack {
    /// Returns the effective chrome style (`chrome_style` if specified, otherwise mapped from
    /// legacy `mode`, defaulting to [`ChromeStyle::Minimal`]).
    #[must_use]
    pub fn effective_chrome_style(&self) -> ChromeStyle {
        if let Some(style) = self.chrome_style {
            return style;
        }
        match self.legacy_mode.as_deref() {
            Some("fun") => ChromeStyle::Pixel,
            _ => ChromeStyle::Minimal,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkinChrome {
    #[serde(default)]
    pub border_px: Option<u8>,
    #[serde(default)]
    pub corner_radius_px: Option<u8>,
    #[serde(default)]
    pub shadow_alpha: Option<u8>,
    #[serde(default)]
    pub pixel_snapped: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkinOrnament {
    pub id: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub color: String,
    #[serde(default = "default_ornament_z_index")]
    pub z_index: u16,
    #[serde(default)]
    pub pointer_events: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn default_ornament_z_index() -> u16 {
    25
}

fn default_true() -> bool {
    true
}
