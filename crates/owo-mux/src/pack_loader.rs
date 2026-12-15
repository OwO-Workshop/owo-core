//! Fail-closed runtime pack & custom Boring palette discovery for `owo-mux`
//! (`OwO-Workshop/owo-core-v2#135`, `CHARTER.md` §§4–5).
//!
//! Scans:
//! - `$OWO_HOME/global/palettes/*.json` (always allowed in Boring mode; `fun_assets_loaded == 0`)
//! - `$OWO_HOME/packs/`, `$OWO_HOME/buddy/global/buddies/`, and `$OWO_HOME/buddy/products/mux/`
//!   when optional `owo-buddy` / Fun packs are enabled.
//!
//! Every pack directory is validated fail-closed via [`owo_packs::load_pack`] (`O_NOFOLLOW`,
//! zero remote URLs, PNG/SVG/WCAG/FSM bounds). Invalid packs, symlinks, or traversal paths
//! emit a non-fatal notice and preserve Last-Known-Good (LKG) entries without panicking.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::FromRawFd;
use std::path::{Component, Path, PathBuf};

use owo_packs::{BiomeMode, BiomePack, PackManifest};

use crate::atlas_cache::{decode_png_rgba, AtlasSpriteSheet, BuddyCatalog};
use crate::palette::{
    default_slate_tokens, parse_hex_rgba, PaletteDescriptor, PaletteError, PaletteKind,
    PaletteRegistry, PaletteTokens,
};
use crate::render_target::ColorRgba;

/// Maximum custom Boring palette JSON file size (256 KiB).
const MAX_BORING_PALETTE_BYTES: usize = 256 * 1024;
/// Maximum raw buddy PNG sprite sheet size read from disk (16 MiB).
const MAX_BUDDY_PNG_BYTES: usize = owo_packs::MAX_DECODED_RGBA_BYTES as usize;

const MANIFEST_FILENAMES: &[&str] = &[
    "biome.json",
    "buddy.json",
    "gear.json",
    "prop.json",
    "pack.json",
    "audio.json",
    "sprite.json",
];

/// Summary of one runtime pack & palette discovery pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimePackLoadReport {
    pub boring_palettes_loaded: usize,
    pub fun_biomes_loaded: usize,
    pub buddies_loaded: usize,
    pub sprite_packs_loaded: usize,
    pub notices: Vec<String>,
}

impl RuntimePackLoadReport {
    /// Total Fun packs loaded from disk (`fun_biomes_loaded + buddies_loaded + sprite_packs_loaded`).
    #[must_use]
    pub const fn fun_packs_loaded(&self) -> usize {
        self.fun_biomes_loaded + self.buddies_loaded + self.sprite_packs_loaded
    }
}

/// Discovers and validates custom Boring palettes and (when `load_fun_packs` is true)
/// runtime Fun packs under `owo_home`, registering valid descriptors and sheets into
/// `palette_registry` and `buddy_catalog`.
///
/// Malformed JSON, symlinks, invalid PNGs, or path-traversal manifests are rejected
/// fail-closed into [`RuntimePackLoadReport::notices`] without corrupting existing LKG entries.
pub fn load_runtime_packs(
    owo_home: &Path,
    load_fun_packs: bool,
    pack_rev: u64,
    palette_registry: &mut PaletteRegistry,
    buddy_catalog: &mut BuddyCatalog,
) -> RuntimePackLoadReport {
    let mut report = RuntimePackLoadReport::default();

    // 1. Custom Boring palettes (`$OWO_HOME/global/palettes/*.json`) — always allowed in Boring mode.
    load_custom_boring_palettes(
        &owo_home.join("global").join("palettes"),
        palette_registry,
        &mut report,
    );

    if !load_fun_packs {
        return report;
    }

    // 2. Runtime Fun packs:
    //    - `$OWO_HOME/buddy/global/buddies/` (single-file buddy packs or legacy raw sheets)
    //    - `$OWO_HOME/buddy/products/mux/` (mux biome packs, up to depth 2)
    //    - `$OWO_HOME/packs/` (unified runtime packs, up to depth 2)
    let buddy_root = owo_home.join("buddy").join("global").join("buddies");
    for dir in collect_pack_dirs(&buddy_root, 1, &mut report.notices) {
        if has_any_manifest(&dir) {
            load_validated_pack_dir(&dir, pack_rev, palette_registry, buddy_catalog, &mut report);
        } else {
            load_legacy_buddy_sheet_dir(&dir, pack_rev, buddy_catalog, &mut report);
        }
    }

    let mux_products_root = owo_home.join("buddy").join("products").join("mux");
    for dir in collect_pack_dirs(&mux_products_root, 2, &mut report.notices) {
        load_validated_pack_dir(&dir, pack_rev, palette_registry, buddy_catalog, &mut report);
    }

    let packs_root = owo_home.join("packs");
    for dir in collect_pack_dirs(&packs_root, 2, &mut report.notices) {
        load_validated_pack_dir(&dir, pack_rev, palette_registry, buddy_catalog, &mut report);
    }

    report
}

/// Loads and registers all valid biome packs found directly under `biomes_root` (e.g.
/// `spec/packs/biomes/` or `$OWO_HOME/packs/biomes/`), skipping `starter-temple` only if
/// caller filters or loading all valid biome directories present. Returns count loaded.
pub fn load_biome_packs_from_dir(
    biomes_root: &Path,
    palette_registry: &mut PaletteRegistry,
) -> usize {
    let mut notices = Vec::new();
    let mut loaded = 0usize;
    for dir in collect_pack_dirs(biomes_root, 1, &mut notices) {
        if load_biome_pack_dir(&dir, palette_registry).is_ok() {
            loaded = loaded.saturating_add(1);
        }
    }
    loaded
}

/// Validates and registers a single biome pack directory (`biome.json` + PNG assets) into
/// `palette_registry` and [`crate::biome_art`]. Fails closed without mutating LKG on error.
pub fn load_biome_pack_dir(
    dir: &Path,
    palette_registry: &mut PaletteRegistry,
) -> Result<String, String> {
    let validated = owo_packs::load_pack(dir).map_err(|e| {
        let msg = format!("{}: {e}", dir.display());
        eprintln!("owo-mux: failed to load biome pack ({msg})");
        msg
    })?;
    let PackManifest::Biome(biome) = validated.manifest else {
        let msg = format!("{}: expected biome pack manifest", dir.display());
        eprintln!("owo-mux: failed to load biome pack ({msg})");
        return Err(msg);
    };
    let desc = biome_pack_to_descriptor(&biome).map_err(|e| {
        let msg = format!("{}: palette conversion failed ({e})", dir.display());
        eprintln!("owo-mux: failed to load biome pack ({msg})");
        msg
    })?;
    crate::biome_art::register_runtime_biome(dir, &biome, desc.clone()).map_err(|e| {
        let msg = format!("{}: artwork load failed ({e})", dir.display());
        eprintln!("owo-mux: failed to load biome pack ({msg})");
        msg
    })?;
    let id = desc.id.clone();
    palette_registry.register_descriptor(desc);
    Ok(id)
}

/// Loads all valid buddy packs found directly under `buddies_root` (e.g. `spec/buddies/` or
/// `$OWO_HOME/buddy/global/buddies/`) into `buddy_catalog`. Returns count loaded.
pub fn load_buddy_packs_from_dir(
    buddies_root: &Path,
    pack_rev: u64,
    buddy_catalog: &mut BuddyCatalog,
) -> usize {
    let mut dummy_reg = PaletteRegistry::new();
    let mut report = RuntimePackLoadReport::default();
    for dir in collect_pack_dirs(buddies_root, 1, &mut report.notices) {
        if has_any_manifest(&dir) {
            load_validated_pack_dir(&dir, pack_rev, &mut dummy_reg, buddy_catalog, &mut report);
        } else {
            load_legacy_buddy_sheet_dir(&dir, pack_rev, buddy_catalog, &mut report);
        }
    }
    report.buddies_loaded
}

/// Loads a single validated buddy sprite sheet for `buddy_id` from `$OWO_HOME/packs/` or
/// `$OWO_HOME/buddy/global/buddies/<buddy_id>/` using fail-closed `O_NOFOLLOW` I/O.
#[must_use]
pub fn load_buddy_sheet_from_dir(
    owo_home: &Path,
    buddy_id: &str,
    pack_rev: u64,
) -> Option<AtlasSpriteSheet> {
    if !is_safe_slug(buddy_id) {
        return None;
    }

    // 1. Check `$OWO_HOME/buddy/global/buddies/<buddy_id>/` (manifest first, then legacy `sheet.png`).
    let buddy_dir = owo_home
        .join("buddy")
        .join("global")
        .join("buddies")
        .join(buddy_id);
    if is_real_dir_nofollow(&buddy_dir) {
        if let Some(sheet) = load_buddy_sheet_from_pack_dir(&buddy_dir, buddy_id, pack_rev) {
            return Some(sheet);
        }
        let legacy_png = buddy_dir.join("sheet.png");
        if let Ok(bytes) = read_regular_file_nofollow(&legacy_png, MAX_BUDDY_PNG_BYTES) {
            if let Ok((w, h, rgba)) = decode_png_rgba(&bytes) {
                if w == 512 && h == 256 {
                    if let Ok(sheet) =
                        AtlasSpriteSheet::new_grid(buddy_id, pack_rev, w, h, 8, 4, rgba)
                    {
                        return Some(sheet);
                    }
                }
            }
        }
    }

    // 2. Check `$OWO_HOME/packs/` (direct `<buddy_id>/` or nested `<category>/<dir>/`).
    let mut ignored_notices = Vec::new();
    for dir in collect_pack_dirs(&owo_home.join("packs"), 2, &mut ignored_notices) {
        if let Some(sheet) = load_buddy_sheet_from_pack_dir(&dir, buddy_id, pack_rev) {
            return Some(sheet);
        }
    }

    None
}

fn load_buddy_sheet_from_pack_dir(
    dir: &Path,
    expected_id: &str,
    pack_rev: u64,
) -> Option<AtlasSpriteSheet> {
    let validated = owo_packs::load_pack(dir).ok()?;
    match validated.manifest {
        PackManifest::Buddy(buddy) if buddy.id == expected_id => {
            decode_sprite_sheet(dir, &buddy.id, &buddy.sprite, pack_rev).ok()
        }
        PackManifest::Sprite(sprite) => {
            let dir_id = dir.file_name().and_then(|s| s.to_str())?;
            if dir_id == expected_id {
                decode_sprite_sheet(dir, dir_id, &sprite, pack_rev).ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn load_custom_boring_palettes(
    palettes_dir: &Path,
    palette_registry: &mut PaletteRegistry,
    report: &mut RuntimePackLoadReport,
) {
    let meta = match fs::symlink_metadata(palettes_dir) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            report
                .notices
                .push(format!("{}: {err}", palettes_dir.display()));
            return;
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        report.notices.push(format!(
            "{}: rejected non-directory or symlink palettes root",
            palettes_dir.display()
        ));
        return;
    }

    let entries = match sorted_dir_entries(palettes_dir) {
        Ok(e) => e,
        Err(err) => {
            report
                .notices
                .push(format!("{}: {err}", palettes_dir.display()));
            return;
        }
    };

    for path in entries {
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let bytes = match read_regular_file_nofollow(&path, MAX_BORING_PALETTE_BYTES) {
            Ok(b) => b,
            Err(err) => {
                report.notices.push(format!("{}: {err}", path.display()));
                continue;
            }
        };
        let raw = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(err) => {
                report
                    .notices
                    .push(format!("{}: invalid UTF-8 ({err})", path.display()));
                continue;
            }
        };
        match palette_registry.register_custom_boring_json(&raw) {
            Ok(_) => {
                report.boring_palettes_loaded = report.boring_palettes_loaded.saturating_add(1);
            }
            Err(err) => {
                report.notices.push(format!("{}: {err}", path.display()));
            }
        }
    }
}

fn load_validated_pack_dir(
    dir: &Path,
    pack_rev: u64,
    palette_registry: &mut PaletteRegistry,
    buddy_catalog: &mut BuddyCatalog,
    report: &mut RuntimePackLoadReport,
) {
    let validated = match owo_packs::load_pack(dir) {
        Ok(v) => v,
        Err(err) => {
            let notice = format!("{}: {err}", dir.display());
            eprintln!("owo-mux: rejecting invalid runtime pack ({notice})");
            report.notices.push(notice);
            return;
        }
    };

    match validated.manifest {
        PackManifest::Biome(biome) => match biome_pack_to_descriptor(&biome) {
            Ok(desc) => {
                if let Err(err) = crate::biome_art::register_runtime_biome(dir, &biome, desc.clone()) {
                    let notice = format!("{}: artwork load failed ({err})", dir.display());
                    eprintln!("owo-mux: rejecting biome pack ({notice})");
                    report.notices.push(notice);
                    return;
                }
                let kind = desc.kind;
                palette_registry.register_descriptor(desc);
                match kind {
                    PaletteKind::Fun => {
                        report.fun_biomes_loaded = report.fun_biomes_loaded.saturating_add(1);
                    }
                    PaletteKind::Boring => {
                        report.boring_palettes_loaded =
                            report.boring_palettes_loaded.saturating_add(1);
                    }
                }
            }
            Err(err) => {
                let notice = format!("{}: palette conversion failed ({err})", dir.display());
                eprintln!("owo-mux: rejecting biome pack ({notice})");
                report.notices.push(notice);
            }
        },
        PackManifest::Buddy(buddy) => {
            match decode_sprite_sheet(dir, &buddy.id, &buddy.sprite, pack_rev) {
                Ok(sheet) => {
                    buddy_catalog.register_runtime_buddy(buddy.id, buddy.label, buddy.bio, sheet);
                    report.buddies_loaded = report.buddies_loaded.saturating_add(1);
                }
                Err(err) => {
                    report.notices.push(format!("{}: {err}", dir.display()));
                }
            }
        }
        PackManifest::Sprite(sprite) => {
            let Some(dir_name) = dir.file_name().and_then(|s| s.to_str()) else {
                report.notices.push(format!(
                    "{}: invalid sprite pack directory name",
                    dir.display()
                ));
                return;
            };
            if !is_safe_slug(dir_name) {
                report.notices.push(format!(
                    "{}: sprite pack directory name '{dir_name}' is not a safe slug",
                    dir.display()
                ));
                return;
            }
            match decode_sprite_sheet(dir, dir_name, &sprite, pack_rev) {
                Ok(sheet) => {
                    buddy_catalog.register_runtime_buddy(
                        dir_name.to_owned(),
                        dir_name.to_owned(),
                        "Custom runtime sprite pack.".to_owned(),
                        sheet,
                    );
                    report.sprite_packs_loaded = report.sprite_packs_loaded.saturating_add(1);
                }
                Err(err) => {
                    report.notices.push(format!("{}: {err}", dir.display()));
                }
            }
        }
        PackManifest::Gear(_)
        | PackManifest::Prop(_)
        | PackManifest::Audio(_)
        | PackManifest::Skin(_) => {}
    }
}

fn load_legacy_buddy_sheet_dir(
    dir: &Path,
    pack_rev: u64,
    buddy_catalog: &mut BuddyCatalog,
    report: &mut RuntimePackLoadReport,
) {
    let Some(id) = dir.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    if !is_safe_slug(id) {
        return;
    }
    let sheet_path = dir.join("sheet.png");
    let meta = match fs::symlink_metadata(&sheet_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            report
                .notices
                .push(format!("{}: {err}", sheet_path.display()));
            return;
        }
    };
    if meta.file_type().is_symlink() {
        report.notices.push(format!(
            "{}: rejected symlinked buddy sheet",
            sheet_path.display()
        ));
        return;
    }
    let bytes = match read_regular_file_nofollow(&sheet_path, MAX_BUDDY_PNG_BYTES) {
        Ok(b) => b,
        Err(err) => {
            report
                .notices
                .push(format!("{}: {err}", sheet_path.display()));
            return;
        }
    };
    let (w, h, rgba) = match decode_png_rgba(&bytes) {
        Ok(decoded) => decoded,
        Err(err) => {
            report
                .notices
                .push(format!("{}: invalid PNG ({err})", sheet_path.display()));
            return;
        }
    };
    if w != 512 || h != 256 {
        report.notices.push(format!(
            "{}: expected 512x256 sheet, got {w}x{h}",
            sheet_path.display()
        ));
        return;
    }
    match AtlasSpriteSheet::new_grid(id, pack_rev, w, h, 8, 4, rgba) {
        Ok(sheet) => {
            let (title, tagline) = BuddyCatalog::spec(id).map_or_else(
                || (id.to_owned(), "Custom runtime buddy.".to_owned()),
                |spec| (spec.title.to_owned(), spec.tagline.to_owned()),
            );
            buddy_catalog.register_runtime_buddy(id.to_owned(), title, tagline, sheet);
            report.buddies_loaded = report.buddies_loaded.saturating_add(1);
        }
        Err(err) => {
            report
                .notices
                .push(format!("{}: {err}", sheet_path.display()));
        }
    }
}

fn decode_sprite_sheet(
    pack_dir: &Path,
    buddy_id: &str,
    sprite: &owo_packs::SpriteDescriptor,
    pack_rev: u64,
) -> Result<AtlasSpriteSheet, String> {
    let bytes = read_rel_regular_file_nofollow(pack_dir, &sprite.sheet_path, MAX_BUDDY_PNG_BYTES)?;
    let (w, h, rgba) = decode_png_rgba(&bytes).map_err(|e| format!("PNG decode failed: {e}"))?;
    if sprite.frame_w == 0 || sprite.frame_h == 0 {
        return Err("sprite frame dimensions must be > 0".to_owned());
    }
    if w % sprite.frame_w != 0 || h % sprite.frame_h != 0 {
        return Err(format!(
            "sheet {w}x{h} is not evenly divisible by frame {}x{}",
            sprite.frame_w, sprite.frame_h
        ));
    }
    let cols = w / sprite.frame_w;
    let rows = h / sprite.frame_h;
    if cols == 0 || rows == 0 {
        return Err("sprite grid must have at least 1 column and 1 row".to_owned());
    }
    AtlasSpriteSheet::new_grid(buddy_id, pack_rev, w, h, cols, rows, rgba)
        .map_err(|e| format!("atlas grid error: {e}"))
}

fn biome_pack_to_descriptor(biome: &BiomePack) -> Result<PaletteDescriptor, PaletteError> {
    let p = &biome.palette;
    let base = default_slate_tokens();

    let bg = parse_pack_color(&p.bg)?;
    let surface = parse_pack_color(&p.surface)?;
    let chrome = parse_pack_color(&p.chrome)?;
    let border = parse_pack_color(&p.border)?;
    let accent = parse_pack_color(&p.accent)?;
    let glow = parse_pack_color(&p.glow)?;
    let text = parse_pack_color(&p.text)?;
    let muted = parse_pack_color(&p.muted)?;

    let opt_color =
        |val: &Option<String>, fallback: ColorRgba| -> Result<ColorRgba, PaletteError> {
            match val {
                Some(raw) => parse_pack_color(raw),
                None => Ok(fallback),
            }
        };

    let kind = match biome.mode {
        BiomeMode::Boring => PaletteKind::Boring,
        BiomeMode::Pixel => PaletteKind::Fun,
    };
    let border_px = biome
        .frame_style
        .as_ref()
        .and_then(|f| f.border_width)
        .map(f64::from)
        .unwrap_or(if kind == PaletteKind::Fun { 2.0 } else { 1.0 })
        .clamp(1.0, 4.0);
    let (shadow_dx, shadow_dy, shadow_alpha) = if kind == PaletteKind::Fun {
        (4.0, 4.0, 140)
    } else {
        (base.shadow_dx, base.shadow_dy, base.shadow_alpha)
    };

    let tokens = PaletteTokens {
        bg,
        panel: surface,
        panel_2: opt_color(&p.panel2, chrome)?,
        term_bg: opt_color(&p.term_bg, bg)?,
        border,
        border_hi: opt_color(&p.border_hi, accent)?,
        text,
        muted,
        accent,
        accent_2: opt_color(&p.accent2, accent)?,
        ok: opt_color(&p.ok, base.ok)?,
        warn: opt_color(&p.warn, base.warn)?,
        err: opt_color(&p.err, base.err)?,
        idle: opt_color(&p.idle, muted)?,
        surface: if kind == PaletteKind::Fun { bg } else { surface },
        chrome,
        swatch: accent,
        glow,
        border_px,
        shadow_dx,
        shadow_dy,
        shadow_alpha,
    };

    let tag = biome.tag.clone().unwrap_or_else(|| {
        biome
            .backdrop_fx
            .as_ref()
            .map(|fx| format!("{:?}", fx.preset).to_ascii_uppercase())
            .unwrap_or_else(|| {
                if kind == PaletteKind::Fun {
                    "CUSTOM BIOME".to_owned()
                } else {
                    "CUSTOM BORING".to_owned()
                }
            })
    });

    let short_label = biome
        .short_label
        .clone()
        .unwrap_or_else(|| biome.name.clone());

    Ok(PaletteDescriptor {
        id: biome.id.clone(),
        short_label,
        label: biome.name.clone(),
        tag,
        kind,
        tokens,
    })
}

/// Parses `#RRGGBB`, `#RRGGBBAA`, or CSS `rgba(r, g, b, a)` (supported by `owo-packs`).
pub(crate) fn parse_pack_color(raw: &str) -> Result<ColorRgba, PaletteError> {
    let trimmed = raw.trim();
    if trimmed.starts_with('#') {
        return parse_hex_rgba(trimmed);
    }
    if let Some(inner) = trimmed
        .strip_prefix("rgba(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() == 4 {
            let r = parts[0]
                .parse::<u8>()
                .map_err(|_| PaletteError::InvalidHex(trimmed.to_owned()))?;
            let g = parts[1]
                .parse::<u8>()
                .map_err(|_| PaletteError::InvalidHex(trimmed.to_owned()))?;
            let b = parts[2]
                .parse::<u8>()
                .map_err(|_| PaletteError::InvalidHex(trimmed.to_owned()))?;
            let alpha_f = parts[3]
                .parse::<f64>()
                .map_err(|_| PaletteError::InvalidHex(trimmed.to_owned()))?;
            if !alpha_f.is_finite() || !(0.0..=1.0).contains(&alpha_f) {
                return Err(PaletteError::InvalidHex(trimmed.to_owned()));
            }
            let a = (alpha_f * 255.0).round().clamp(0.0, 255.0) as u8;
            return Ok(ColorRgba::rgba(r, g, b, a));
        }
    }
    Err(PaletteError::InvalidHex(trimmed.to_owned()))
}

fn collect_pack_dirs(root: &Path, max_depth: usize, notices: &mut Vec<String>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_pack_dirs_rec(root, max_depth, &mut out, notices);
    out
}

fn collect_pack_dirs_rec(
    dir: &Path,
    remaining_depth: usize,
    out: &mut Vec<PathBuf>,
    notices: &mut Vec<String>,
) {
    if remaining_depth == 0 {
        return;
    }
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            notices.push(format!("{}: {err}", dir.display()));
            return;
        }
    };
    if meta.file_type().is_symlink() {
        notices.push(format!("{}: rejected symlink directory", dir.display()));
        return;
    }
    if !meta.is_dir() {
        return;
    }

    let entries = match sorted_dir_entries(dir) {
        Ok(e) => e,
        Err(err) => {
            notices.push(format!("{}: {err}", dir.display()));
            return;
        }
    };

    for entry in entries {
        let entry_meta = match fs::symlink_metadata(&entry) {
            Ok(m) => m,
            Err(err) => {
                notices.push(format!("{}: {err}", entry.display()));
                continue;
            }
        };
        if entry_meta.file_type().is_symlink() {
            notices.push(format!("{}: rejected symlink pack entry", entry.display()));
            continue;
        }
        if !entry_meta.is_dir() {
            continue;
        }
        if has_any_manifest(&entry) || remaining_depth == 1 {
            out.push(entry);
        } else if has_child_dirs(&entry) {
            collect_pack_dirs_rec(&entry, remaining_depth - 1, out, notices);
        } else {
            // Leaf directory under root (e.g. malformed or missing-manifest pack): audit it.
            out.push(entry);
        }
    }
}

fn has_any_manifest(dir: &Path) -> bool {
    MANIFEST_FILENAMES.iter().any(|name| {
        fs::symlink_metadata(dir.join(name))
            .is_ok_and(|m| m.is_file() || m.file_type().is_symlink())
    })
}

fn has_child_dirs(dir: &Path) -> bool {
    fs::read_dir(dir).ok().is_some_and(|rd| {
        rd.flatten().any(|e| {
            fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
        })
    })
}

fn sorted_dir_entries(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let rd = fs::read_dir(dir).map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    for item in rd {
        let entry = item.map_err(|e| e.to_string())?;
        entries.push(entry.path());
    }
    entries.sort();
    Ok(entries)
}

fn is_real_dir_nofollow(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

fn is_safe_slug(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 48
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn parse_safe_rel_components(rel: &str) -> Result<Vec<CString>, String> {
    if rel.is_empty() || rel.contains('\0') {
        return Err("empty or NUL asset path".to_owned());
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(format!("absolute asset path rejected: '{rel}'"));
    }
    let mut segs = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(seg) => {
                let c_seg = CString::new(seg.as_bytes())
                    .map_err(|_| "path segment contains interior NUL byte".to_owned())?;
                segs.push(c_seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path traversal rejected: '{rel}'"));
            }
        }
    }
    if segs.is_empty() {
        return Err(format!("asset path resolves to directory: '{rel}'"));
    }
    Ok(segs)
}

/// Walks `rel` under `root` component-by-component with `openat(..., O_NOFOLLOW)` so neither
/// the root, intermediate directories, nor leaf file can traverse a symlink (TOCTOU-safe).
pub(crate) fn read_rel_regular_file_nofollow(
    root: &Path,
    rel: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let segs = parse_safe_rel_components(rel)?;
    let c_root = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| "root path contains interior NUL byte".to_owned())?;
    // SAFETY: `c_root` is a valid NUL-terminated path passed to POSIX `open(2)`.
    let root_fd = unsafe {
        libc::open(
            c_root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(format!(
            "open dir(O_NOFOLLOW) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `root_fd` is an owned valid directory descriptor.
    let mut cur_dir = unsafe { File::from_raw_fd(root_fd) };
    let last_idx = segs.len() - 1;
    for (idx, seg) in segs.iter().enumerate() {
        let is_last = idx == last_idx;
        let flags = if is_last {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        };
        // SAFETY: `cur_dir` is an open directory fd and `seg` is a NUL-terminated path segment.
        let next_fd = unsafe {
            libc::openat(
                std::os::unix::io::AsRawFd::as_raw_fd(&cur_dir),
                seg.as_ptr(),
                flags,
            )
        };
        if next_fd < 0 {
            return Err(format!(
                "openat(O_NOFOLLOW) failed for '{rel}': {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `next_fd` is an owned valid descriptor returned by `openat`.
        let next_file = unsafe { File::from_raw_fd(next_fd) };
        if is_last {
            return read_bounded_regular_file(next_file, max_bytes);
        }
        cur_dir = next_file;
    }
    Err(format!("asset path '{rel}' did not resolve to a file"))
}

/// Opens a regular file fail-closed with `O_RDONLY | O_NOFOLLOW` and enforces `max_bytes`.
pub(crate) fn read_regular_file_nofollow(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| "path contains interior NUL byte".to_owned())?;
    // SAFETY: `c_path` is a valid NUL-terminated path passed to POSIX `open(2)` with `O_NOFOLLOW`.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("open(O_NOFOLLOW) failed: {err}"));
    }
    // SAFETY: `fd` is an owned valid file descriptor returned by `libc::open`.
    let file = unsafe { File::from_raw_fd(fd) };
    read_bounded_regular_file(file, max_bytes)
}

fn read_bounded_regular_file(mut file: File, max_bytes: usize) -> Result<Vec<u8>, String> {
    let meta = file.metadata().map_err(|e| format!("fstat failed: {e}"))?;
    if !meta.is_file() {
        return Err("not a regular file".to_owned());
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "file size {} exceeds limit {max_bytes}",
            meta.len()
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut buf)
        .map_err(|e| format!("read failed: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("file size {} exceeds limit {max_bytes}", buf.len()));
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_css_rgba_pack_colors() {
        assert_eq!(
            parse_pack_color("#14100d"),
            Ok(ColorRgba::rgb(0x14, 0x10, 0x0d))
        );
        assert_eq!(
            parse_pack_color("rgba(255, 159, 28, 0.5)"),
            Ok(ColorRgba::rgba(255, 159, 28, 128))
        );
        assert!(parse_pack_color("rgba(255, 0, 0, 1.5)").is_err());
        assert!(parse_pack_color("https://evil.invalid/color").is_err());
    }

    #[test]
    fn rejects_traversal_paths_in_rel_resolver() {
        assert!(parse_safe_rel_components("../etc/passwd").is_err());
        assert!(parse_safe_rel_components("/etc/passwd").is_err());
        assert!(parse_safe_rel_components("").is_err());
        assert!(parse_safe_rel_components(".").is_err());
    }
}
