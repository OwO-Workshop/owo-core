use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Schema identifiers for OwO v2 pack manifests.
pub const SCHEMA_SPRITE: &str = "owo.sprite.v1";
pub const SCHEMA_BIOME: &str = "owo.biome-pack.v1";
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

/// `owo.biome-pack.v1` manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BiomePack {
    pub schema: String,
    pub id: String,
    pub name: String,
    pub mode: BiomeMode,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BiomeMode {
    Boring,
    Pixel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Palette {
    pub bg: String,
    pub surface: String,
    pub chrome: String,
    pub border: String,
    pub accent: String,
    pub glow: String,
    pub text: String,
    pub muted: String,
    #[serde(default)]
    pub accent2: Option<String>,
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
    None,
    Custom,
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
    pub mode: Option<SkinMode>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkinMode {
    Boring,
    Fun,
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
