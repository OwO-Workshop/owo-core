//! Zone B1 zero-network unified pack loader, fail-closed validator, and atomic installer.
//!
//! Supports all OwO v2 pack contracts:
//! - `owo.sprite.v1`
//! - `owo.biome-pack.v1`
//! - `owo.buddy-personality.v1`
//! - `owo.gear-pack.v1`
//! - `owo.prop-pack.v1`
//! - `owo.audio-pack.v1`
//! - `owo.skin-pack.v1`

mod audio;
mod catalog;
mod color;
mod error;
mod fs_safe;
mod model;
mod png;
mod svg;
mod validate;

use std::path::PathBuf;

pub use catalog::{
    builtin_all_biomes, builtin_biome_by_id, builtin_color_scheme_by_id, builtin_color_schemes,
    builtin_minimal_biome, builtin_minimal_biomes, builtin_pixel_biomes, default_biome_descriptor,
    is_builtin_minimal_biome, is_canonical_color_scheme_id, is_valid_color_scheme_slug,
    load_custom_color_schemes_for_owo_home, load_custom_color_schemes_from_dir,
    parse_named_custom_palette_json, resolve_biome_descriptor, resolve_biome_palette,
    resolve_biome_with_scheme, resolve_legacy_minimal_alias,
    resolve_legacy_minimal_scheme_override, resolve_minimal_biome_with_scheme,
    validate_custom_palette_value, BiomeDescriptor, ColorSchemePreset, ResolvedBiomePalette,
    Rgba8, CUSTOM_COLOR_SCHEME_ID, DEFAULT_BIOME_ID, DEFAULT_COLOR_SCHEME_ID,
    MAX_CUSTOM_PALETTE_JSON_BYTES,
};
pub use color::{
    check_palette_wcag_aa, check_rgba_wcag_aa, parse_color, wcag_contrast_ratio,
    wcag_contrast_rgba8, Rgba,
};
pub use error::PackError;
pub use fs_safe::install_pack;
pub use model::*;
pub use png::{DecodedPng, decode_png_rgba, decode_png_rgba_bounded, encode_rgba_png};
pub use validate::{load_pack, parse_manifest_str, validate_pack};

/// Maximum decoded RGBA buffer size per PNG asset (16 MiB).
pub const MAX_DECODED_RGBA_BYTES: u64 = 16 * 1024 * 1024;
/// Minimum WCAG AA normal-text contrast ratio for biome palettes.
pub const MIN_WCAG_AA_CONTRAST: f64 = 4.5;
/// Governance destructive hold floor in milliseconds.
pub const MIN_DELETE_HOLD_MS: u64 = 800;
/// Governance destructive hold ceiling in milliseconds.
pub const MAX_DELETE_HOLD_MS: u64 = 10_000;
/// Maximum WAV SFX asset size (128 KiB).
pub const MAX_WAV_BYTES: u64 = 128 * 1024;
/// Maximum Opus OGG ambient asset size (512 KiB).
pub const MAX_OPUS_BYTES: u64 = 512 * 1024;
/// Maximum `tones.json` byte length (2 KiB).
pub const MAX_TONES_BYTES: u64 = 2 * 1024;

/// Parsed PNG header metadata returned by PNG validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PngInfo {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub color_type: u8,
    pub decoded_rgba_bytes: u64,
}

/// Output of validating or loading a pack directory.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedPack {
    pub kind: PackKind,
    pub manifest_file: String,
    pub manifest: PackManifest,
    pub validated_assets: usize,
}

/// Output of atomically installing a pack into a destination root.
#[derive(Debug, Clone, PartialEq)]
pub struct InstalledPack {
    pub dest_dir: PathBuf,
    pub validated: ValidatedPack,
}

/// Validates SVG text fail-closed (no XXE/DOCTYPE, active elements, `on*` handlers, or remote
/// URLs; requires `shape-rendering="crispEdges"` on root `<svg>`).
pub fn validate_svg_str(svg_text: &str) -> Result<(), PackError> {
    svg::validate_svg_named("<memory.svg>", svg_text)
}

/// Validates PNG bytes fail-closed (signature, CRC32, `IHDR`, `IDAT`, `IEND`, `<= 16 MiB` RGBA).
pub fn validate_png_bytes(bytes: &[u8]) -> Result<PngInfo, PackError> {
    png::validate_png_bytes_named("<memory.png>", bytes)
}

/// Validates PNG bytes against a `SpriteDescriptor` grid (`frame_w`, `frame_h`, rows, frames).
pub fn validate_sprite_png(bytes: &[u8], sprite: &SpriteDescriptor) -> Result<PngInfo, PackError> {
    png::validate_sprite_png_named(&sprite.sheet_path, bytes, sprite)
}

#[doc(hidden)]
pub fn png_crc32(bytes: &[u8]) -> u32 {
    png::crc32(bytes)
}
