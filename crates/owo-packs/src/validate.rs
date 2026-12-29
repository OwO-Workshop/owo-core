use crate::audio::{
    validate_audio_manifest, validate_opus_bytes, validate_tone_presets, validate_wav_bytes,
};
use crate::color::{check_palette_wcag_aa, parse_color, validate_shadow};
use crate::error::PackError;
use crate::fs_safe::{
    audit_pack_tree_nofollow, fstatat_nofollow, open_dir_nofollow, read_dir_entries_fd,
    read_rel_file_nofollow, root_entry_is_regular, validate_safe_rel_path,
};
use crate::model::{
    AudioPack, AudioRef, BackdropCreatureSpec, BackdropLayersSpec, BackdropParticlesSpec,
    BiomeMode, BiomeOrnaments, BiomePack, BuddyPersonality, ChromeStyle, ColorSchemeSpec,
    DeleteFx, DeleteFxSpec, FrameTextureSpec, GearPack, HabitatDioramaSpec, HabitatExtraSpec,
    HallwaySconcesSpec, OrnamentPlacement, OrnamentSpec, PackManifest, Palette, PropPack, PropRef,
    SkinPack, SlotMode, SpriteDescriptor, ToneStep, VisualSlot, SCHEMA_AUDIO, SCHEMA_BIOME,
    SCHEMA_BIOME_V2, SCHEMA_BUDDY, SCHEMA_GEAR, SCHEMA_PROP, SCHEMA_SKIN, SCHEMA_SPRITE,
};
use crate::png::{validate_png_bytes_named, validate_sprite_png_named};
use crate::svg::{validate_svg_named, MAX_SVG_BYTES};
use crate::{
    ValidatedPack, MAX_DECODED_RGBA_BYTES, MAX_DELETE_HOLD_MS, MAX_OPUS_BYTES, MAX_TONES_BYTES,
    MAX_WAV_BYTES, MIN_DELETE_HOLD_MS,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::Path;

/// Maximum JSON manifest file size (1 MiB).
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
/// Maximum PNG file size read from disk (16 MiB).
pub const MAX_PNG_FILE_BYTES: usize = MAX_DECODED_RGBA_BYTES as usize;
/// Maximum animations per `owo.sprite.v1` descriptor.
pub const MAX_ANIMATIONS: usize = 64;
/// Maximum socket anchors per `owo.sprite.v1` descriptor.
pub const MAX_SOCKETS: usize = 32;
/// Maximum props inside a biome `rooms.props` array.
pub const MAX_BIOME_PROPS: usize = 8;
/// Maximum states in a `owo.prop-pack.v1` bounded FSM.
pub const MAX_PROP_STATES: usize = 16;
/// Maximum triggers in a `owo.prop-pack.v1` bounded FSM.
pub const MAX_PROP_TRIGGERS: usize = 32;
/// Maximum transition rate in a `owo.prop-pack.v1` bounded FSM.
pub const MAX_PROP_TRANSITIONS_PER_SEC: u32 = 20;

/// Maximum ornaments in a `owo.skin-pack.v1` presentation skin.
pub const MAX_SKIN_ORNAMENTS: usize = 32;
/// Canonical z-index for non-interactive presentation ornaments.
pub const SKIN_ORNAMENT_Z_INDEX: u16 = 25;

const PRIMARY_MANIFEST_FILES: &[&str] = &[
    "biome.json",
    "buddy.json",
    "gear.json",
    "prop.json",
    "skin.json",
    "pack.json",
];
const STANDALONE_MANIFEST_FILES: &[&str] = &["audio.json", "sprite.json"];

const FORBIDDEN_SKIN_KEYS: &[&str] = &["script", "js", "lua", "rhai", "command", "shell", "exec"];

const SKIN_TOKEN_KEYS: &[&str] = &[
    "bg",
    "panel",
    "panel_2",
    "term_bg",
    "border",
    "border_hi",
    "text",
    "muted",
    "accent",
    "accent_2",
    "ok",
    "warn",
    "err",
    "idle",
    "surface",
    "chrome",
    "swatch",
    "glow",
];

const OLED_COLOR_TOKENS: &[&str] = &[
    "states.alert",
    "states.happy",
    "states.idle",
    "states.thinking",
    "states.working",
    "brand.brass",
    "brand.keycapGray",
    "brand.starlight",
];

/// Single source of truth for forbidden URL schemes across manifests, paths, and SVGs.
pub(crate) const FORBIDDEN_URL_SCHEMES: &[&str] = &[
    "http://",
    "https://",
    "ftp://",
    "ws://",
    "wss://",
    "file://",
    "javascript:",
    "vbscript:",
    "data:",
];

/// Parses and validates a single JSON manifest string in memory.
pub fn parse_manifest_str(json: &str, strict: bool) -> Result<PackManifest, PackError> {
    parse_manifest_named("<memory>", json, strict)
}

/// Loads a pack directory in runtime forward-tolerant mode (`strict = false`).
///
/// Additive unknown JSON keys are preserved in `extra`, while all security, symlink,
/// remote-URL, SVG, PNG, WCAG AA, `hold_ms`, audio, and FSM bounds remain fail-closed.
pub fn load_pack(dir: &Path) -> Result<ValidatedPack, PackError> {
    validate_pack(dir, false)
}

/// Validates a pack directory fail-closed (`strict = true` additionally rejects unknown keys).
pub fn validate_pack(dir: &Path, strict: bool) -> Result<ValidatedPack, PackError> {
    validate_pack_internal(dir, strict, true)
}

pub(crate) fn validate_pack_internal(
    dir: &Path,
    strict: bool,
    check_buddy_dir_name: bool,
) -> Result<ValidatedPack, PackError> {
    let root_fd = open_dir_nofollow(dir)?;
    audit_pack_tree_nofollow(root_fd.as_raw_fd(), dir)?;

    let manifest_file = detect_manifest_file(root_fd.as_raw_fd(), dir)?;
    let raw_str = read_utf8_rel_file(root_fd.as_raw_fd(), &manifest_file, MAX_MANIFEST_BYTES)?;

    let manifest = parse_manifest_named(&manifest_file, &raw_str, strict)?;
    if let PackManifest::Buddy(buddy) = &manifest {
        validate_single_file_buddy_dir_fd(
            root_fd.as_raw_fd(),
            dir,
            &manifest_file,
            buddy,
            check_buddy_dir_name,
        )?;
    }
    let validated_assets = validate_pack_assets(root_fd.as_raw_fd(), &manifest, strict)?;

    Ok(ValidatedPack {
        kind: manifest.kind(),
        manifest_file,
        manifest,
        validated_assets,
    })
}

/// Enforces `CHARTER.md` §5 single-file buddy directory isolation on the pinned `O_NOFOLLOW` fd:
/// 1. Flat directory (zero overlay subdirectories)
/// 2. Strictly one `.json` file (case-insensitive on APFS), named `buddy.json`
/// 3. `buddy.id == dir_name` (when validating an installed/named pack directory)
/// 4. Local single-directory `buddy.sprite.sheet_path` (no `/` or `..`)
fn validate_single_file_buddy_dir_fd(
    root_fd: RawFd,
    dir: &Path,
    manifest_file: &str,
    buddy: &BuddyPersonality,
    check_dir_name: bool,
) -> Result<(), PackError> {
    if manifest_file != "buddy.json" {
        return Err(PackError::SchemaViolation {
            field: "buddy.manifest".to_owned(),
            reason: format!(
                "buddy directory '{}' must use manifest filename 'buddy.json' (found '{manifest_file}')",
                dir.display()
            ),
        });
    }

    let entries = read_dir_entries_fd(root_fd, "")?;
    let mut json_files = Vec::new();
    for name in entries {
        let stat = fstatat_nofollow(root_fd, &name, &name)?;
        let ftype = stat.st_mode & libc::S_IFMT;
        if ftype == libc::S_IFDIR {
            return Err(PackError::SchemaViolation {
                field: "buddy.dir".to_owned(),
                reason: format!(
                    "buddy directory '{}' must be flat with zero overlay subdirectories (found '{name}')",
                    dir.display()
                ),
            });
        }
        if Path::new(&name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            json_files.push(name);
        }
    }

    if json_files != ["buddy.json"] {
        return Err(PackError::SchemaViolation {
            field: "buddy.dir".to_owned(),
            reason: format!(
                "buddy directory '{}' must contain strictly one manifest 'buddy.json' (found {:?})",
                dir.display(),
                json_files
            ),
        });
    }

    if check_dir_name {
        // Resolve `.` / `..` relative paths via canonicalize only when `file_name()` is absent.
        let resolved_dir;
        let name_source = if dir.file_name().is_some() {
            dir
        } else {
            resolved_dir = std::fs::canonicalize(dir).map_err(|_| PackError::SchemaViolation {
                field: "buddy.dir".to_owned(),
                reason: format!(
                    "buddy directory '{}' has no resolvable directory name",
                    dir.display()
                ),
            })?;
            resolved_dir.as_path()
        };
        let dir_name = name_source
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| PackError::SchemaViolation {
                field: "buddy.dir".to_owned(),
                reason: format!(
                    "buddy directory '{}' has non-UTF-8 or missing directory name",
                    dir.display()
                ),
            })?;
        if buddy.id != dir_name {
            return Err(PackError::SchemaViolation {
                field: "buddy.id".to_owned(),
                reason: format!(
                    "buddy id '{}' must match directory name '{dir_name}'",
                    buddy.id
                ),
            });
        }
    }

    Ok(())
}

fn detect_manifest_file(root_fd: RawFd, dir: &Path) -> Result<String, PackError> {
    for group in [PRIMARY_MANIFEST_FILES, STANDALONE_MANIFEST_FILES] {
        let mut matches = Vec::new();
        for &candidate in group {
            if root_entry_is_regular(root_fd, candidate)? {
                matches.push(candidate.to_owned());
            }
        }
        match matches.len() {
            1 => {
                if let Some(found) = matches.pop() {
                    return Ok(found);
                }
            }
            2.. => {
                return Err(PackError::AmbiguousManifest {
                    dir: dir.display().to_string(),
                    found: matches,
                });
            }
            0 => {}
        }
    }
    Err(PackError::MissingManifest {
        dir: dir.display().to_string(),
    })
}

fn parse_manifest_named(path: &str, json: &str, strict: bool) -> Result<PackManifest, PackError> {
    let val: Value = serde_json::from_str(json).map_err(|e| PackError::InvalidJson {
        path: path.to_owned(),
        message: e.to_string(),
    })?;

    // Unconditional security invariant: zero remote URLs anywhere in keys or values (even `extra`).
    scan_json_for_remote_urls(path, &val)?;
    // Reject explicit JSON `null` anywhere in strict mode, and on security/const fields always.
    reject_disallowed_nulls(path, &val, strict)?;

    let obj = val.as_object().ok_or_else(|| PackError::InvalidJson {
        path: path.to_owned(),
        message: "manifest root must be a JSON object".to_owned(),
    })?;

    let schema = match obj.get("schema") {
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Err(PackError::SchemaViolation {
                field: format!("{path}.schema"),
                reason: "schema must be a string".to_owned(),
            });
        }
        None => None,
    };

    let manifest = match schema {
        Some(SCHEMA_BIOME | SCHEMA_BIOME_V2) => {
            let parsed: BiomePack = decode_json_value(path, val)?;
            validate_biome_manifest(&parsed, strict)?;
            PackManifest::Biome(Box::new(parsed))
        }
        Some(SCHEMA_BUDDY) => {
            let parsed: BuddyPersonality = decode_json_value(path, val)?;
            validate_buddy_manifest(&parsed, strict)?;
            PackManifest::Buddy(Box::new(parsed))
        }
        Some(SCHEMA_GEAR) => {
            let parsed: GearPack = decode_json_value(path, val)?;
            validate_gear_manifest(&parsed, strict)?;
            PackManifest::Gear(Box::new(parsed))
        }
        Some(SCHEMA_PROP) => {
            let parsed: PropPack = decode_json_value(path, val)?;
            validate_prop_manifest(&parsed, strict)?;
            PackManifest::Prop(Box::new(parsed))
        }
        Some(SCHEMA_AUDIO) => {
            let parsed: AudioPack = decode_json_value(path, val)?;
            validate_audio_manifest(&parsed, strict)?;
            PackManifest::Audio(Box::new(parsed))
        }
        Some(SCHEMA_SKIN) => {
            reject_forbidden_skin_json(path, &val)?;
            let parsed: SkinPack = decode_json_value(path, val)?;
            validate_skin_manifest(&parsed, strict)?;
            PackManifest::Skin(Box::new(parsed))
        }
        Some(SCHEMA_SPRITE)
        | None
            if schema == Some(SCHEMA_SPRITE)
                || (obj.contains_key("sheet_path") && obj.contains_key("animations")) =>
        {
            let parsed: SpriteDescriptor = decode_json_value(path, val)?;
            validate_sprite_manifest("sprite", &parsed, strict, false)?;
            PackManifest::Sprite(Box::new(parsed))
        }
        Some(other) => {
            return Err(PackError::UnsupportedSchema {
                schema: other.to_owned(),
            });
        }
        None => {
            return Err(PackError::UnsupportedSchema {
                schema: "<missing>".to_owned(),
            });
        }
    };

    Ok(manifest)
}

fn validate_pack_assets(
    root_fd: RawFd,
    manifest: &PackManifest,
    strict: bool,
) -> Result<usize, PackError> {
    let mut count = 0usize;
    match manifest {
        PackManifest::Sprite(sprite) => {
            validate_sprite_disk(root_fd, sprite)?;
            count += 1;
        }
        PackManifest::Buddy(buddy) => {
            validate_sprite_disk(root_fd, &buddy.sprite)?;
            count += 1;
        }
        PackManifest::Gear(gear) => {
            if let Some(sprite) = &gear.sprite {
                validate_sprite_disk(root_fd, sprite)?;
                count += 1;
            } else if let Some(static_path) = &gear.static_path {
                validate_visual_asset_disk(root_fd, static_path)?;
                count += 1;
            }
        }
        PackManifest::Prop(prop) => {
            validate_sprite_disk(root_fd, &prop.sprite)?;
            count += 1;
        }
        PackManifest::Audio(audio) => {
            count += validate_audio_disk(root_fd, audio, strict)?;
        }
        PackManifest::Biome(biome) => {
            count += validate_biome_disk(root_fd, biome, strict)?;
        }
        PackManifest::Skin(_) => {}
    }
    Ok(count)
}

fn validate_biome_disk(
    root_fd: RawFd,
    biome: &BiomePack,
    strict: bool,
) -> Result<usize, PackError> {
    let mut count = 0usize;
    if let Some(fs_cfg) = &biome.frame_style {
        if let Some(pattern) = &fs_cfg.pattern {
            count += validate_visual_or_json_asset_disk(root_fd, pattern, strict)?;
        }
    }
    if let Some(icons) = &biome.icons {
        for (_, slot_opt) in icons.named_slots() {
            if let Some(slot) = slot_opt {
                count += validate_visual_slot_disk(root_fd, slot, strict)?;
            }
        }
    }
    if let Some(corners) = &biome.corner_ornaments {
        for (_, slot_opt) in corners.named_slots() {
            if let Some(slot) = slot_opt {
                count += validate_visual_slot_disk(root_fd, slot, strict)?;
            }
        }
    }
    if let Some(edges) = &biome.edge_decor {
        for (_, slot_opt) in edges.named_slots() {
            if let Some(slot) = slot_opt {
                count += validate_visual_slot_disk(root_fd, slot, strict)?;
            }
        }
    }
    if let Some(rooms) = &biome.rooms {
        for (_, slot_opt) in rooms.named_slots() {
            if let Some(slot) = slot_opt {
                count += validate_visual_slot_disk(root_fd, slot, strict)?;
            }
        }
        if let Some(props) = &rooms.props {
            for prop_ref in props {
                match prop_ref {
                    PropRef::Path(rel) => {
                        let text = read_utf8_rel_file(root_fd, rel, MAX_MANIFEST_BYTES)?;
                        let prop_manifest = parse_manifest_named(rel, &text, strict)?;
                        match prop_manifest {
                            PackManifest::Prop(prop) => {
                                validate_sprite_disk(root_fd, &prop.sprite)?;
                                count += 2;
                            }
                            _ => {
                                return Err(PackError::SchemaViolation {
                                    field: format!("rooms.props({rel})"),
                                    reason: "referenced prop file must use schema owo.prop-pack.v1"
                                        .to_owned(),
                                });
                            }
                        }
                    }
                    PropRef::Inline(prop) => {
                        validate_sprite_disk(root_fd, &prop.sprite)?;
                        count += 1;
                    }
                }
            }
        }
    }
    if let Some(DeleteFx::Path(rel)) = &biome.delete_fx {
        let val = read_clean_json_rel_file(root_fd, rel, MAX_MANIFEST_BYTES, strict)?;
        let spec: DeleteFxSpec = decode_json_value(rel, val)?;
        validate_delete_fx_spec(&spec, strict)?;
        count += 1;
    }
    if let Some(audio_ref) = &biome.audio {
        match audio_ref {
            AudioRef::Path(rel) => {
                let text = read_utf8_rel_file(root_fd, rel, MAX_MANIFEST_BYTES)?;
                let audio_manifest = parse_manifest_named(rel, &text, strict)?;
                match audio_manifest {
                    PackManifest::Audio(audio) => {
                        count += 1 + validate_audio_disk(root_fd, &audio, strict)?;
                    }
                    _ => {
                        return Err(PackError::SchemaViolation {
                            field: format!("audio({rel})"),
                            reason: "referenced audio file must use schema owo.audio-pack.v1"
                                .to_owned(),
                        });
                    }
                }
            }
            AudioRef::Inline(audio) => {
                count += validate_audio_disk(root_fd, audio, strict)?;
            }
        }
    }
    if let Some(skin) = &biome.speak_pill_skin {
        if skin.ends_with(".json") {
            read_clean_json_rel_file(root_fd, skin, MAX_MANIFEST_BYTES, strict)?;
            count += 1;
        }
    }
    for rel in biome.referenced_v2_png_assets() {
        validate_visual_asset_disk(root_fd, rel)?;
        count += 1;
    }
    Ok(count)
}

fn validate_visual_slot_disk(
    root_fd: RawFd,
    slot: &VisualSlot,
    strict: bool,
) -> Result<usize, PackError> {
    match slot {
        VisualSlot::Path(rel) => validate_visual_or_json_asset_disk(root_fd, rel, strict),
        VisualSlot::Sprite(sprite) => {
            validate_sprite_disk(root_fd, sprite)?;
            Ok(1)
        }
    }
}

fn validate_visual_or_json_asset_disk(
    root_fd: RawFd,
    rel: &str,
    strict: bool,
) -> Result<usize, PackError> {
    if rel.ends_with(".json") {
        let val = read_clean_json_rel_file(root_fd, rel, MAX_MANIFEST_BYTES, strict)?;
        let is_sprite = val.as_object().is_some_and(|obj| {
            obj.get("schema").and_then(Value::as_str) == Some(SCHEMA_SPRITE)
                || (obj.contains_key("sheet_path") && obj.contains_key("animations"))
        });
        if is_sprite {
            let sprite: SpriteDescriptor = decode_json_value(rel, val)?;
            validate_sprite_manifest(rel, &sprite, strict, false)?;
            validate_sprite_disk(root_fd, &sprite)?;
            return Ok(2);
        }
        return Ok(1);
    }
    validate_visual_asset_disk(root_fd, rel)?;
    Ok(1)
}

fn validate_visual_asset_disk(root_fd: RawFd, rel: &str) -> Result<(), PackError> {
    if rel.ends_with(".svg") {
        let svg = read_utf8_rel_file(root_fd, rel, MAX_SVG_BYTES).map_err(|e| match e {
            PackError::InvalidJson { path, message } => PackError::SvgSecurityViolation {
                path,
                reason: message,
            },
            other => other,
        })?;
        validate_svg_named(rel, &svg)?;
        Ok(())
    } else if rel.ends_with(".png") {
        let bytes = read_rel_file_nofollow(root_fd, rel, MAX_PNG_FILE_BYTES)?;
        validate_png_bytes_named(rel, &bytes)?;
        Ok(())
    } else {
        Err(PackError::SchemaViolation {
            field: rel.to_owned(),
            reason: "unsupported visual asset extension".to_owned(),
        })
    }
}

fn validate_sprite_disk(root_fd: RawFd, sprite: &SpriteDescriptor) -> Result<(), PackError> {
    let bytes = read_rel_file_nofollow(root_fd, &sprite.sheet_path, MAX_PNG_FILE_BYTES)?;
    validate_sprite_png_named(&sprite.sheet_path, &bytes, sprite)?;
    Ok(())
}

fn validate_audio_disk(
    root_fd: RawFd,
    audio: &AudioPack,
    strict: bool,
) -> Result<usize, PackError> {
    let mut count = 0usize;
    if let Some(sfx) = &audio.sfx {
        for cue in sfx.values() {
            let bytes = read_rel_file_nofollow(root_fd, &cue.path, MAX_WAV_BYTES as usize)?;
            validate_wav_bytes(&cue.path, &bytes, cue.byte_len)?;
            count += 1;
        }
    }
    if let Some(ambient) = &audio.ambient {
        for track in ambient.values() {
            let bytes = read_rel_file_nofollow(root_fd, &track.path, MAX_OPUS_BYTES as usize)?;
            validate_opus_bytes(&track.path, &bytes, track.byte_len)?;
            count += 1;
        }
    }
    if let Some(tones) = &audio.tones {
        let bytes = read_rel_file_nofollow(root_fd, &tones.path, MAX_TONES_BYTES as usize)?;
        let actual_len = bytes.len() as u64;
        if actual_len != tones.byte_len {
            return Err(PackError::AudioAssetInvalid {
                path: tones.path.clone(),
                reason: format!(
                    "tones.json actual byte length {actual_len} does not match manifest byte_len {}",
                    tones.byte_len
                ),
            });
        }
        let text = std::str::from_utf8(&bytes).map_err(|e| PackError::AudioAssetInvalid {
            path: tones.path.clone(),
            reason: format!("tones.json is not valid UTF-8: {e}"),
        })?;
        let val: Value = serde_json::from_str(text).map_err(|e| PackError::AudioAssetInvalid {
            path: tones.path.clone(),
            reason: format!("tones.json is not valid JSON: {e}"),
        })?;
        if !val.is_object() {
            return Err(PackError::AudioAssetInvalid {
                path: tones.path.clone(),
                reason: "tones.json root must be a JSON object".to_owned(),
            });
        }
        scan_json_for_remote_urls(&tones.path, &val)?;
        reject_disallowed_nulls(&tones.path, &val, strict)?;
        let presets: BTreeMap<String, Vec<ToneStep>> =
            serde_json::from_value(val).map_err(|e| PackError::AudioAssetInvalid {
                path: tones.path.clone(),
                reason: format!("tones.json must map preset names to tone step arrays: {e}"),
            })?;
        validate_tone_presets(&tones.path, &presets, strict)?;
        count += 1;
    }
    Ok(count)
}

fn validate_sprite_manifest(
    prefix: &str,
    sprite: &SpriteDescriptor,
    strict: bool,
    buddy_local_only: bool,
) -> Result<(), PackError> {
    check_no_extra(prefix, &sprite.extra, strict)?;
    if let Some(schema) = &sprite.schema {
        if schema != SCHEMA_SPRITE {
            return Err(PackError::UnsupportedSchema {
                schema: schema.clone(),
            });
        }
    }
    validate_safe_rel_path(&format!("{prefix}.sheet_path"), &sprite.sheet_path)?;
    if !has_nonempty_stem_with_ext(&sprite.sheet_path, ".png") {
        return Err(PackError::SchemaViolation {
            field: format!("{prefix}.sheet_path"),
            reason: "sheet_path must have a non-empty stem ending in .png".to_owned(),
        });
    }
    if buddy_local_only {
        if sprite.sheet_path.contains('/') {
            return Err(PackError::PathTraversal {
                path: sprite.sheet_path.clone(),
            });
        }
        if !is_valid_buddy_sheet_filename(&sprite.sheet_path) {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.sheet_path"),
                reason: "buddy sheet_path must match ^[A-Za-z0-9_-]+(\\.[A-Za-z0-9_-]+)*\\.png$"
                    .to_owned(),
            });
        }
    }

    let (min_dim, max_dim) = if buddy_local_only { (16, 256) } else { (8, 1024) };
    if !(min_dim..=max_dim).contains(&sprite.frame_w) {
        return Err(PackError::SchemaViolation {
            field: format!("{prefix}.frame_w"),
            reason: format!("frame_w {} must be {min_dim}..={max_dim}", sprite.frame_w),
        });
    }
    if !(min_dim..=max_dim).contains(&sprite.frame_h) {
        return Err(PackError::SchemaViolation {
            field: format!("{prefix}.frame_h"),
            reason: format!("frame_h {} must be {min_dim}..={max_dim}", sprite.frame_h),
        });
    }

    if sprite.sockets.len() > MAX_SOCKETS {
        return Err(PackError::SchemaViolation {
            field: format!("{prefix}.sockets"),
            reason: format!("socket count {} exceeds cap {MAX_SOCKETS}", sprite.sockets.len()),
        });
    }
    let (min_sock, max_sock) = if buddy_local_only { (-16, 32) } else { (-64, 256) };
    for (sock_name, pt) in &sprite.sockets {
        if !is_ascii_slug(sock_name, 1, 32, false, b"_-") {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.sockets.{sock_name}"),
                reason: "invalid socket name".to_owned(),
            });
        }
        check_no_extra(&format!("{prefix}.sockets.{sock_name}"), &pt.extra, strict)?;
        if !(min_sock..=max_sock).contains(&pt.x) || !(min_sock..=max_sock).contains(&pt.y) {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.sockets.{sock_name}"),
                reason: format!("socket coordinates must be {min_sock}..={max_sock}"),
            });
        }
    }

    if sprite.animations.is_empty() || sprite.animations.len() > MAX_ANIMATIONS {
        return Err(PackError::SchemaViolation {
            field: format!("{prefix}.animations"),
            reason: format!(
                "animation count {} must be 1..={MAX_ANIMATIONS}",
                sprite.animations.len()
            ),
        });
    }
    for (anim_name, anim) in &sprite.animations {
        if !is_ascii_slug(anim_name, 1, 32, false, b"_-") {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.animations.{anim_name}"),
                reason: "invalid animation name".to_owned(),
            });
        }
        check_no_extra(
            &format!("{prefix}.animations.{anim_name}"),
            &anim.extra,
            strict,
        )?;
        if anim.row > 255 {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.animations.{anim_name}.row"),
                reason: "row must be 0..=255".to_owned(),
            });
        }
        if anim.frames == 0 || anim.frames > 256 {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.animations.{anim_name}.frames"),
                reason: "frames must be 1..=256".to_owned(),
            });
        }
        if !anim.fps.is_finite() || !(0.5..=60.0).contains(&anim.fps) {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.animations.{anim_name}.fps"),
                reason: "fps must be 0.5..=60.0".to_owned(),
            });
        }
        if let Some(fb) = &anim.fallback {
            if !is_ascii_slug(fb, 1, 32, false, b"_-") || !sprite.animations.contains_key(fb) {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.animations.{anim_name}.fallback"),
                    reason: format!("fallback '{fb}' missing from animations"),
                });
            }
        }
        if let Some(luma) = anim.luma_scale {
            if !luma.is_finite() || !(0.0..=1.0).contains(&luma) {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.animations.{anim_name}.luma_scale"),
                    reason: "luma_scale must be 0.0..=1.0".to_owned(),
                });
            }
        }
        if let Some(bob) = &anim.bob {
            if bob.is_empty() || bob.len() > 256 || bob.len() > anim.frames as usize {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.animations.{anim_name}.bob"),
                    reason: format!(
                        "bob length {} must be 1..={}",
                        bob.len(),
                        anim.frames.min(256)
                    ),
                });
            }
            for (idx, step) in bob.iter().enumerate() {
                check_no_extra(
                    &format!("{prefix}.animations.{anim_name}.bob[{idx}]"),
                    &step.extra,
                    strict,
                )?;
                if !(-8..=8).contains(&step.dx) || !(-8..=8).contains(&step.dy) {
                    return Err(PackError::SchemaViolation {
                        field: format!("{prefix}.animations.{anim_name}.bob[{idx}]"),
                        reason: "bob dx/dy must be -8..=8".to_owned(),
                    });
                }
            }
        }
    }

    Ok(())
}

fn validate_palette_fields(prefix: &str, p: &Palette, strict: bool) -> Result<(), PackError> {
    check_no_extra(prefix, &p.extra, strict)?;
    for (field, val) in [
        ("bg", p.bg.as_str()),
        ("surface", p.surface.as_str()),
        ("chrome", p.chrome.as_str()),
        ("border", p.border.as_str()),
        ("accent", p.accent.as_str()),
        ("glow", p.glow.as_str()),
        ("text", p.text.as_str()),
        ("muted", p.muted.as_str()),
    ] {
        parse_color(&format!("{prefix}.{field}"), val)?;
    }
    for (field, opt) in [
        ("border_hi", &p.border_hi),
        ("term_bg", &p.term_bg),
        ("accent2", &p.accent2),
        ("panel", &p.panel),
        ("panel2", &p.panel2),
        ("ok", &p.ok),
        ("warn", &p.warn),
        ("err", &p.err),
        ("idle", &p.idle),
        ("drag", &p.drag),
        ("scrollbar_thumb", &p.scrollbar_thumb),
    ] {
        if let Some(val) = opt {
            parse_color(&format!("{prefix}.{field}"), val)?;
        }
    }
    if let Some(shadow) = &p.shadow {
        validate_shadow(&format!("{prefix}.shadow"), shadow)?;
    }
    if let Some(track) = &p.scrollbar_track {
        if track != "transparent" {
            parse_color(&format!("{prefix}.scrollbar_track"), track)?;
        }
    }
    check_palette_wcag_aa(&p.text, &p.bg, &p.surface, &p.chrome, p.panel.as_deref())?;
    Ok(())
}

fn validate_color_schemes(
    schemes: &[ColorSchemeSpec],
    default_scheme: Option<&str>,
    strict: bool,
) -> Result<(), PackError> {
    if schemes.is_empty() || schemes.len() > 32 {
        return Err(PackError::SchemaViolation {
            field: "biome.color_schemes".to_owned(),
            reason: format!("color_schemes count {} must be 1..=32", schemes.len()),
        });
    }
    let mut seen = BTreeSet::new();
    for (idx, scheme) in schemes.iter().enumerate() {
        let prefix = format!("biome.color_schemes[{idx}]");
        check_no_extra(&prefix, &scheme.extra, strict)?;
        if !is_ascii_slug(&scheme.id, 2, 32, true, b"_-") {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.id"),
                reason: "must match ^[a-z0-9][a-z0-9_-]{1,31}$".to_owned(),
            });
        }
        if !seen.insert(scheme.id.as_str()) {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.id"),
                reason: format!("duplicate color scheme id '{}'", scheme.id),
            });
        }
        let name_len = scheme.name.chars().count();
        if name_len == 0 || name_len > 48 {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.name"),
                reason: "length must be 1..=48".to_owned(),
            });
        }
        if let Some(short_label) = &scheme.short_label {
            let len = short_label.chars().count();
            if len == 0 || len > 24 {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.short_label"),
                    reason: "length must be 1..=24".to_owned(),
                });
            }
        }
        if let Some(tag) = &scheme.tag {
            let len = tag.chars().count();
            if len == 0 || len > 32 {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.tag"),
                    reason: "length must be 1..=32".to_owned(),
                });
            }
        }
        if let Some(bw) = scheme.border_width {
            if !(1..=4).contains(&bw) {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.border_width"),
                    reason: "must be 1..=4".to_owned(),
                });
            }
        }
        validate_palette_fields(&format!("{prefix}.palette"), &scheme.palette, strict)?;
    }
    if let Some(def) = default_scheme {
        if !seen.contains(def) {
            return Err(PackError::SchemaViolation {
                field: "biome.default_color_scheme".to_owned(),
                reason: format!("default_color_scheme '{def}' missing from color_schemes"),
            });
        }
    }
    Ok(())
}

fn validate_biome_manifest(biome: &BiomePack, strict: bool) -> Result<(), PackError> {
    check_no_extra("biome", &biome.extra, strict)?;
    if !is_ascii_slug(&biome.id, 2, 32, true, b"_-") {
        return Err(PackError::SchemaViolation {
            field: "biome.id".to_owned(),
            reason: "must match ^[a-z0-9][a-z0-9_-]{1,31}$".to_owned(),
        });
    }
    let name_len = biome.name.chars().count();
    if name_len == 0 || name_len > 48 {
        return Err(PackError::SchemaViolation {
            field: "biome.name".to_owned(),
            reason: "length must be 1..=48".to_owned(),
        });
    }
    if let Some(short_label) = &biome.short_label {
        let len = short_label.chars().count();
        if len == 0 || len > 24 {
            return Err(PackError::SchemaViolation {
                field: "biome.short_label".to_owned(),
                reason: "length must be 1..=24".to_owned(),
            });
        }
    }
    if let Some(tag) = &biome.tag {
        let len = tag.chars().count();
        if len == 0 || len > 32 {
            return Err(PackError::SchemaViolation {
                field: "biome.tag".to_owned(),
                reason: "length must be 1..=32".to_owned(),
            });
        }
    }
    if biome.schema == SCHEMA_BIOME && biome.mode.is_none() {
        return Err(PackError::SchemaViolation {
            field: "biome.mode".to_owned(),
            reason: "owo.biome-pack.v1 requires 'mode'".to_owned(),
        });
    }
    if biome.schema == SCHEMA_BIOME_V2 && biome.chrome_style.is_none() && biome.mode.is_none() {
        return Err(PackError::SchemaViolation {
            field: "biome.chrome_style".to_owned(),
            reason: "owo.biome-pack.v2 requires 'chrome_style' (or legacy 'mode')".to_owned(),
        });
    }
    match (biome.mode, biome.chrome_style) {
        (Some(BiomeMode::Boring), Some(ChromeStyle::Pixel)) => {
            return Err(PackError::SchemaViolation {
                field: "biome.chrome_style".to_owned(),
                reason: "mode 'boring' requires chrome_style 'minimal'".to_owned(),
            });
        }
        (Some(BiomeMode::Pixel), Some(ChromeStyle::Minimal)) => {
            return Err(PackError::SchemaViolation {
                field: "biome.chrome_style".to_owned(),
                reason: "mode 'pixel' requires chrome_style 'pixel'".to_owned(),
            });
        }
        _ => {}
    }
    match (biome.slot_mode, biome.show_habitat) {
        (Some(SlotMode::Metrics), Some(true)) => {
            return Err(PackError::SchemaViolation {
                field: "biome.slot_mode".to_owned(),
                reason: "slot_mode 'metrics' contradicts show_habitat=true".to_owned(),
            });
        }
        (Some(SlotMode::Habitat), Some(false)) => {
            return Err(PackError::SchemaViolation {
                field: "biome.slot_mode".to_owned(),
                reason: "slot_mode 'habitat' contradicts show_habitat=false".to_owned(),
            });
        }
        _ => {}
    }

    validate_palette_fields("biome.palette", &biome.palette, strict)?;

    if let Some(default_scheme) = &biome.default_color_scheme {
        if !is_ascii_slug(default_scheme, 2, 32, true, b"_-") {
            return Err(PackError::SchemaViolation {
                field: "biome.default_color_scheme".to_owned(),
                reason: "must match ^[a-z0-9][a-z0-9_-]{1,31}$".to_owned(),
            });
        }
    }
    if let Some(schemes) = &biome.color_schemes {
        validate_color_schemes(schemes, biome.default_color_scheme.as_deref(), strict)?;
    }

    if let Some(fs_cfg) = &biome.frame_style {
        check_no_extra("biome.frame_style", &fs_cfg.extra, strict)?;
        if let Some(bw) = fs_cfg.border_width {
            if !(1..=4).contains(&bw) {
                return Err(PackError::SchemaViolation {
                    field: "frame_style.border_width".to_owned(),
                    reason: "must be 1..=4".to_owned(),
                });
            }
        }
        if let Some(br) = fs_cfg.border_radius {
            if br > 4 {
                return Err(PackError::SchemaViolation {
                    field: "frame_style.border_radius".to_owned(),
                    reason: "must be 0..=4".to_owned(),
                });
            }
            if biome.effective_chrome_style() == ChromeStyle::Pixel && br != 0 {
                return Err(PackError::SchemaViolation {
                    field: "frame_style.border_radius".to_owned(),
                    reason: "pixel chrome_style requires border_radius == 0".to_owned(),
                });
            }
        }
        if let Some(pattern) = &fs_cfg.pattern {
            validate_visual_or_json_path("frame_style.pattern", pattern)?;
        }
        if let Some(tex) = &fs_cfg.texture {
            validate_frame_texture(tex, strict)?;
        }
    }

    if let Some(icons) = &biome.icons {
        check_no_extra("biome.icons", &icons.extra, strict)?;
        for (field, slot_opt) in icons.named_slots() {
            if let Some(slot) = slot_opt {
                validate_visual_slot(field, slot, strict)?;
            }
        }
    }
    if let Some(corners) = &biome.corner_ornaments {
        check_no_extra("biome.corner_ornaments", &corners.extra, strict)?;
        for (field, slot_opt) in corners.named_slots() {
            if let Some(slot) = slot_opt {
                validate_visual_slot(field, slot, strict)?;
            }
        }
    }
    if let Some(edges) = &biome.edge_decor {
        check_no_extra("biome.edge_decor", &edges.extra, strict)?;
        for (field, slot_opt) in edges.named_slots() {
            if let Some(slot) = slot_opt {
                validate_visual_slot(field, slot, strict)?;
            }
        }
    }
    if let Some(ornaments) = &biome.ornaments {
        validate_biome_ornaments(ornaments, strict)?;
    }
    if let Some(rooms) = &biome.rooms {
        check_no_extra("biome.rooms", &rooms.extra, strict)?;
        for (field, slot_opt) in rooms.named_slots() {
            if let Some(slot) = slot_opt {
                validate_visual_slot(field, slot, strict)?;
            }
        }
        if let Some(diorama) = &rooms.habitat_diorama {
            validate_habitat_diorama(diorama, strict)?;
        }
        if let Some(sconces) = &rooms.hallway_sconces {
            validate_hallway_sconces(sconces, strict)?;
        }
        if let Some(props) = &rooms.props {
            if props.len() > MAX_BIOME_PROPS {
                return Err(PackError::FsmCapViolation {
                    field: "rooms.props".to_owned(),
                    reason: format!("prop count {} exceeds cap {MAX_BIOME_PROPS}", props.len()),
                });
            }
            for (idx, prop_ref) in props.iter().enumerate() {
                match prop_ref {
                    PropRef::Path(p) => validate_json_rel_path(&format!("rooms.props[{idx}]"), p)?,
                    PropRef::Inline(prop) => validate_prop_manifest(prop, strict)?,
                }
            }
        }
    }

    if let Some(fx) = &biome.backdrop_fx {
        check_no_extra("biome.backdrop_fx", &fx.extra, strict)?;
        if let Some(density) = fx.density {
            if density > 100 {
                return Err(PackError::SchemaViolation {
                    field: "backdrop_fx.density".to_owned(),
                    reason: "must be 0..=100".to_owned(),
                });
            }
        }
        if let Some(color) = &fx.color {
            parse_color("backdrop_fx.color", color)?;
        }
        if let Some(speed) = fx.speed {
            if !speed.is_finite() || !(0.1..=5.0).contains(&speed) {
                return Err(PackError::SchemaViolation {
                    field: "backdrop_fx.speed".to_owned(),
                    reason: "must be 0.1..=5.0".to_owned(),
                });
            }
        }
        if let Some(layers) = &fx.layers {
            validate_backdrop_layers(layers, strict)?;
        }
    }

    if let Some(dfx) = &biome.delete_fx {
        match dfx {
            DeleteFx::Path(p) => validate_json_rel_path("biome.delete_fx", p)?,
            DeleteFx::Inline(spec) => validate_delete_fx_spec(spec, strict)?,
        }
    }

    if let Some(audio_ref) = &biome.audio {
        match audio_ref {
            AudioRef::Path(p) => validate_json_rel_path("biome.audio", p)?,
            AudioRef::Inline(audio) => validate_audio_manifest(audio, strict)?,
        }
    }

    if let Some(hat) = &biome.biome_auto_hat {
        if !is_ascii_slug(hat, 1, 32, true, b"_-") {
            return Err(PackError::SchemaViolation {
                field: "biome.biome_auto_hat".to_owned(),
                reason: "must match ^[a-z0-9][a-z0-9_-]{0,31}$".to_owned(),
            });
        }
    }

    if let Some(skin) = &biome.speak_pill_skin {
        if !matches!(skin.as_str(), "pixel" | "enterprise" | "minimal") {
            validate_json_rel_path("biome.speak_pill_skin", skin)?;
        }
    }

    Ok(())
}

fn validate_png_rel_path(field: &str, rel: &str) -> Result<(), PackError> {
    validate_safe_rel_path(field, rel)?;
    if !has_nonempty_stem_with_ext(rel, ".png") {
        return Err(PackError::SchemaViolation {
            field: field.to_owned(),
            reason: "must be a safe relative .png path".to_owned(),
        });
    }
    Ok(())
}

fn validate_finite_range(field: &str, val: f64, min: f64, max: f64) -> Result<(), PackError> {
    if !val.is_finite() || !(min..=max).contains(&val) {
        return Err(PackError::SchemaViolation {
            field: field.to_owned(),
            reason: format!("value {val} must be finite and within {min}..={max}"),
        });
    }
    Ok(())
}

fn validate_color_stops3(field: &str, stops: &[String; 3]) -> Result<(), PackError> {
    for (idx, c) in stops.iter().enumerate() {
        parse_color(&format!("{field}[{idx}]"), c)?;
    }
    Ok(())
}

fn validate_frame_texture(tex: &FrameTextureSpec, strict: bool) -> Result<(), PackError> {
    check_no_extra("frame_style.texture", &tex.extra, strict)?;
    if tex.id_prefix.is_empty() || tex.id_prefix.chars().count() > 32 {
        return Err(PackError::SchemaViolation {
            field: "frame_style.texture.id_prefix".to_owned(),
            reason: "length must be 1..=32".to_owned(),
        });
    }
    validate_finite_range("frame_style.texture.step_x", tex.step_x, 1.0, 256.0)?;
    validate_finite_range("frame_style.texture.step_y", tex.step_y, 1.0, 256.0)?;
    validate_finite_range("frame_style.texture.offset_x", tex.offset_x, 0.0, 256.0)?;
    validate_finite_range("frame_style.texture.offset_y", tex.offset_y, 0.0, 256.0)?;
    validate_finite_range("frame_style.texture.width", tex.width, 1.0, 64.0)?;
    validate_finite_range("frame_style.texture.height", tex.height, 1.0, 64.0)?;
    parse_color("frame_style.texture.color", &tex.color)?;
    Ok(())
}

fn validate_backdrop_layers(layers: &BackdropLayersSpec, strict: bool) -> Result<(), PackError> {
    check_no_extra("backdrop_fx.layers", &layers.extra, strict)?;
    if layers.glows.len() > 8 {
        return Err(PackError::SchemaViolation {
            field: "backdrop_fx.layers.glows".to_owned(),
            reason: "cannot exceed 8 glows".to_owned(),
        });
    }
    for (i, g) in layers.glows.iter().enumerate() {
        let p = format!("backdrop_fx.layers.glows[{i}]");
        check_no_extra(&p, &g.extra, strict)?;
        validate_finite_range(&format!("{p}.x_pct"), g.x_pct, 0.0, 1.0)?;
        validate_finite_range(&format!("{p}.y_pct"), g.y_pct, 0.0, 1.0)?;
        if let Some(y_px) = g.y_px {
            validate_finite_range(&format!("{p}.y_px"), y_px, 0.0, 4096.0)?;
        }
        if let Some(rp) = g.radius_pct {
            validate_finite_range(&format!("{p}.radius_pct"), rp, 0.01, 2.0)?;
        }
        if let Some(rpx) = g.radius_px {
            validate_finite_range(&format!("{p}.radius_px"), rpx, 1.0, 4096.0)?;
        }
        validate_color_stops3(&format!("{p}.stops"), &g.stops)?;
    }
    if let Some(b) = &layers.bands {
        check_no_extra("backdrop_fx.layers.bands", &b.extra, strict)?;
        validate_finite_range("backdrop_fx.layers.bands.step", b.step, 1.0, 256.0)?;
        validate_finite_range("backdrop_fx.layers.bands.thickness", b.thickness, 1.0, 256.0)?;
        validate_finite_range("backdrop_fx.layers.bands.offset", b.offset, 0.0, 256.0)?;
        parse_color("backdrop_fx.layers.bands.color", &b.color)?;
    }
    if let Some(g) = &layers.grid {
        check_no_extra("backdrop_fx.layers.grid", &g.extra, strict)?;
        validate_finite_range("backdrop_fx.layers.grid.step", g.step, 2.0, 256.0)?;
        parse_color("backdrop_fx.layers.grid.h_color", &g.h_color)?;
        parse_color("backdrop_fx.layers.grid.v_color", &g.v_color)?;
    }
    if let Some(tile) = &layers.tile_sprite {
        check_no_extra("backdrop_fx.layers.tile_sprite", &tile.extra, strict)?;
        validate_png_rel_path("backdrop_fx.layers.tile_sprite.asset", &tile.asset)?;
        if !(8..=512).contains(&tile.tile_w) || !(8..=512).contains(&tile.tile_h) {
            return Err(PackError::SchemaViolation {
                field: "backdrop_fx.layers.tile_sprite".to_owned(),
                reason: "tile_w/tile_h must be 8..=512".to_owned(),
            });
        }
    }
    if let Some(s) = &layers.scanlines {
        check_no_extra("backdrop_fx.layers.scanlines", &s.extra, strict)?;
        validate_finite_range("backdrop_fx.layers.scanlines.step", s.step, 2.0, 64.0)?;
        validate_finite_range("backdrop_fx.layers.scanlines.thickness", s.thickness, 1.0, 32.0)?;
        if !(100..=60_000).contains(&s.period_ms) {
            return Err(PackError::SchemaViolation {
                field: "backdrop_fx.layers.scanlines.period_ms".to_owned(),
                reason: "must be 100..=60000".to_owned(),
            });
        }
        validate_finite_range("backdrop_fx.layers.scanlines.min_shimmer", s.min_shimmer, 0.0, 1.0)?;
        validate_finite_range("backdrop_fx.layers.scanlines.amp_shimmer", s.amp_shimmer, 0.0, 1.0)?;
        validate_finite_range("backdrop_fx.layers.scanlines.base_alpha", s.base_alpha, 0.0, 255.0)?;
    }
    if let Some(p) = &layers.particles {
        validate_backdrop_particles("backdrop_fx.layers.particles", p, strict)?;
    }
    if let Some(p) = &layers.extra_particles {
        validate_backdrop_particles("backdrop_fx.layers.extra_particles", p, strict)?;
    }
    if layers.creatures.len() > 8 {
        return Err(PackError::SchemaViolation {
            field: "backdrop_fx.layers.creatures".to_owned(),
            reason: "cannot exceed 8 creatures".to_owned(),
        });
    }
    for (i, c) in layers.creatures.iter().enumerate() {
        validate_backdrop_creature(&format!("backdrop_fx.layers.creatures[{i}]"), c, strict)?;
    }
    Ok(())
}

fn validate_backdrop_particles(
    prefix: &str,
    particles: &BackdropParticlesSpec,
    strict: bool,
) -> Result<(), PackError> {
    match particles {
        BackdropParticlesSpec::Embers {
            color,
            glow_color,
            alternate_color,
            alternate_glow_color,
            points,
            size,
            glow_radius,
            extra,
            ..
        } => {
            check_no_extra(prefix, extra, strict)?;
            parse_color(&format!("{prefix}.color"), color)?;
            parse_color(&format!("{prefix}.glow_color"), glow_color)?;
            if let Some(c) = alternate_color {
                parse_color(&format!("{prefix}.alternate_color"), c)?;
            }
            if let Some(c) = alternate_glow_color {
                parse_color(&format!("{prefix}.alternate_glow_color"), c)?;
            }
            validate_finite_range(&format!("{prefix}.size"), *size, 1.0, 32.0)?;
            validate_finite_range(&format!("{prefix}.glow_radius"), *glow_radius, 1.0, 64.0)?;
            if points.is_empty() || points.len() > 32 {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.points"),
                    reason: "length must be 1..=32".to_owned(),
                });
            }
            for (i, &[x, y]) in points.iter().enumerate() {
                validate_finite_range(&format!("{prefix}.points[{i}][0]"), x, 0.0, 1.0)?;
                validate_finite_range(&format!("{prefix}.points[{i}][1]"), y, 0.0, 1.0)?;
            }
        }
        BackdropParticlesSpec::Stars {
            color,
            points,
            extra,
            ..
        } => {
            check_no_extra(prefix, extra, strict)?;
            parse_color(&format!("{prefix}.color"), color)?;
            if points.is_empty() || points.len() > 32 {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.points"),
                    reason: "length must be 1..=32".to_owned(),
                });
            }
            for (i, &[x, y, sz]) in points.iter().enumerate() {
                validate_finite_range(&format!("{prefix}.points[{i}][0]"), x, 0.0, 1.0)?;
                validate_finite_range(&format!("{prefix}.points[{i}][1]"), y, 0.0, 1.0)?;
                validate_finite_range(&format!("{prefix}.points[{i}][2]"), sz, 0.5, 32.0)?;
            }
        }
        BackdropParticlesSpec::Snow {
            color, cols, extra, ..
        } => {
            check_no_extra(prefix, extra, strict)?;
            parse_color(&format!("{prefix}.color"), color)?;
            if cols.is_empty() || cols.len() > 32 {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.cols"),
                    reason: "length must be 1..=32".to_owned(),
                });
            }
            for (i, &c) in cols.iter().enumerate() {
                if c > 100 {
                    return Err(PackError::SchemaViolation {
                        field: format!("{prefix}.cols[{i}]"),
                        reason: "col percent must be 0..=100".to_owned(),
                    });
                }
            }
        }
        BackdropParticlesSpec::Bubbles {
            fill_color,
            border_color,
            cols,
            extra,
            ..
        } => {
            check_no_extra(prefix, extra, strict)?;
            parse_color(&format!("{prefix}.fill_color"), fill_color)?;
            parse_color(&format!("{prefix}.border_color"), border_color)?;
            if cols.is_empty() || cols.len() > 32 {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.cols"),
                    reason: "length must be 1..=32".to_owned(),
                });
            }
            for (i, &c) in cols.iter().enumerate() {
                if c > 100 {
                    return Err(PackError::SchemaViolation {
                        field: format!("{prefix}.cols[{i}]"),
                        reason: "col percent must be 0..=100".to_owned(),
                    });
                }
            }
        }
        BackdropParticlesSpec::Petals {
            color,
            shadow_color,
            cols,
            extra,
            ..
        } => {
            check_no_extra(prefix, extra, strict)?;
            parse_color(&format!("{prefix}.color"), color)?;
            parse_color(&format!("{prefix}.shadow_color"), shadow_color)?;
            if cols.is_empty() || cols.len() > 32 {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.cols"),
                    reason: "length must be 1..=32".to_owned(),
                });
            }
            for (i, &c) in cols.iter().enumerate() {
                if c > 100 {
                    return Err(PackError::SchemaViolation {
                        field: format!("{prefix}.cols[{i}]"),
                        reason: "col percent must be 0..=100".to_owned(),
                    });
                }
            }
        }
        BackdropParticlesSpec::Fireworks { bursts, extra, .. } => {
            check_no_extra(prefix, extra, strict)?;
            if bursts.is_empty() || bursts.len() > 16 {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.bursts"),
                    reason: "length must be 1..=16".to_owned(),
                });
            }
            for (i, b) in bursts.iter().enumerate() {
                let bp = format!("{prefix}.bursts[{i}]");
                check_no_extra(&bp, &b.extra, strict)?;
                validate_finite_range(&format!("{bp}.x_pct"), b.x_pct, 0.0, 1.0)?;
                validate_finite_range(&format!("{bp}.y_pct"), b.y_pct, 0.0, 1.0)?;
                parse_color(&format!("{bp}.c1"), &b.c1)?;
                parse_color(&format!("{bp}.c2"), &b.c2)?;
            }
        }
        BackdropParticlesSpec::Bats {
            asset,
            draw_w,
            draw_h,
            lanes,
            extra,
            ..
        } => {
            check_no_extra(prefix, extra, strict)?;
            validate_png_rel_path(&format!("{prefix}.asset"), asset)?;
            validate_finite_range(&format!("{prefix}.draw_w"), *draw_w, 4.0, 128.0)?;
            validate_finite_range(&format!("{prefix}.draw_h"), *draw_h, 4.0, 128.0)?;
            if lanes.is_empty() || lanes.len() > 16 {
                return Err(PackError::SchemaViolation {
                    field: format!("{prefix}.lanes"),
                    reason: "length must be 1..=16".to_owned(),
                });
            }
            for (i, l) in lanes.iter().enumerate() {
                let lp = format!("{prefix}.lanes[{i}]");
                check_no_extra(&lp, &l.extra, strict)?;
                validate_finite_range(&format!("{lp}.y_pct"), l.y_pct, 0.0, 1.0)?;
                if !(100..=120_000).contains(&l.period_ms) {
                    return Err(PackError::SchemaViolation {
                        field: format!("{lp}.period_ms"),
                        reason: "period_ms must be 100..=120000".to_owned(),
                    });
                }
            }
        }
    }
    Ok(())
}

fn validate_backdrop_creature(
    prefix: &str,
    creature: &BackdropCreatureSpec,
    strict: bool,
) -> Result<(), PackError> {
    check_no_extra(prefix, &creature.extra, strict)?;
    for (i, f) in creature.frames.iter().enumerate() {
        validate_png_rel_path(&format!("{prefix}.frames[{i}]"), f)?;
    }
    validate_finite_range(&format!("{prefix}.draw_w"), creature.draw_w, 4.0, 128.0)?;
    validate_finite_range(&format!("{prefix}.draw_h"), creature.draw_h, 4.0, 128.0)?;
    validate_finite_range(&format!("{prefix}.glow_dx"), creature.glow_dx, -256.0, 256.0)?;
    validate_finite_range(&format!("{prefix}.glow_dy"), creature.glow_dy, -256.0, 256.0)?;
    if let Some(r) = creature.glow_radius {
        validate_finite_range(&format!("{prefix}.glow_radius"), r, 0.0, 128.0)?;
    }
    if let Some(stops) = &creature.glow_stops {
        validate_color_stops3(&format!("{prefix}.glow_stops"), stops)?;
    }
    Ok(())
}

fn validate_habitat_diorama(diorama: &HabitatDioramaSpec, strict: bool) -> Result<(), PackError> {
    check_no_extra("rooms.habitat_diorama", &diorama.extra, strict)?;
    validate_color_stops3("rooms.habitat_diorama.sky_stops", &diorama.sky_stops)?;
    validate_png_rel_path("rooms.habitat_diorama.ground_asset", &diorama.ground_asset)?;
    for (i, f) in diorama.prop_left_frames.iter().enumerate() {
        validate_png_rel_path(&format!("rooms.habitat_diorama.prop_left_frames[{i}]"), f)?;
    }
    for (i, f) in diorama.prop_right_frames.iter().enumerate() {
        validate_png_rel_path(&format!("rooms.habitat_diorama.prop_right_frames[{i}]"), f)?;
    }
    parse_color("rooms.habitat_diorama.accent_color", &diorama.accent_color)?;
    parse_color("rooms.habitat_diorama.sub_color", &diorama.sub_color)?;
    if let Some(hearts) = &diorama.hearts {
        check_no_extra("rooms.habitat_diorama.hearts", &hearts.extra, strict)?;
        validate_png_rel_path(
            "rooms.habitat_diorama.hearts.filled_asset",
            &hearts.filled_asset,
        )?;
        validate_png_rel_path(
            "rooms.habitat_diorama.hearts.empty_asset",
            &hearts.empty_asset,
        )?;
        if let Some(glow) = &hearts.glow_color {
            parse_color("rooms.habitat_diorama.hearts.glow_color", glow)?;
        }
    }
    if let Some(poof) = &diorama.poof {
        check_no_extra("rooms.habitat_diorama.poof", &poof.extra, strict)?;
        if !(2..=4).contains(&poof.colors.len()) {
            return Err(PackError::SchemaViolation {
                field: "rooms.habitat_diorama.poof.colors".to_owned(),
                reason: "length must be 2..=4".to_owned(),
            });
        }
        for (i, c) in poof.colors.iter().enumerate() {
            parse_color(&format!("rooms.habitat_diorama.poof.colors[{i}]"), c)?;
        }
        if let Some(duration_ms) = poof.duration_ms {
            if !(160..=600).contains(&duration_ms) {
                return Err(PackError::SchemaViolation {
                    field: "rooms.habitat_diorama.poof.duration_ms".to_owned(),
                    reason: "duration_ms must be 160..=600".to_owned(),
                });
            }
        }
        if let Some(frames) = &poof.frames {
            if frames.is_empty() || frames.len() > 8 {
                return Err(PackError::SchemaViolation {
                    field: "rooms.habitat_diorama.poof.frames".to_owned(),
                    reason: "length must be 1..=8".to_owned(),
                });
            }
            for (i, f) in frames.iter().enumerate() {
                validate_png_rel_path(&format!("rooms.habitat_diorama.poof.frames[{i}]"), f)?;
            }
        }
        if let Some(asset) = &poof.asset {
            validate_png_rel_path("rooms.habitat_diorama.poof.asset", asset)?;
        }
    }
    if diorama.extras.len() > 8 {
        return Err(PackError::SchemaViolation {
            field: "rooms.habitat_diorama.extras".to_owned(),
            reason: "cannot exceed 8 extras".to_owned(),
        });
    }
    for (i, ex) in diorama.extras.iter().enumerate() {
        let ep = format!("rooms.habitat_diorama.extras[{i}]");
        match ex {
            HabitatExtraSpec::SwayingKelp {
                frames,
                draw_w,
                draw_h,
                extra,
                ..
            } => {
                check_no_extra(&ep, extra, strict)?;
                if frames.is_empty() || frames.len() > 16 {
                    return Err(PackError::SchemaViolation {
                        field: format!("{ep}.frames"),
                        reason: "length must be 1..=16".to_owned(),
                    });
                }
                for (fi, f) in frames.iter().enumerate() {
                    validate_png_rel_path(&format!("{ep}.frames[{fi}]"), f)?;
                }
                validate_finite_range(&format!("{ep}.draw_w"), *draw_w, 4.0, 128.0)?;
                validate_finite_range(&format!("{ep}.draw_h"), *draw_h, 4.0, 128.0)?;
            }
            HabitatExtraSpec::SwimmingFish {
                frames,
                draw_w,
                draw_h,
                extra,
                ..
            } => {
                check_no_extra(&ep, extra, strict)?;
                for (fi, f) in frames.iter().enumerate() {
                    validate_png_rel_path(&format!("{ep}.frames[{fi}]"), f)?;
                }
                validate_finite_range(&format!("{ep}.draw_w"), *draw_w, 4.0, 128.0)?;
                validate_finite_range(&format!("{ep}.draw_h"), *draw_h, 4.0, 128.0)?;
            }
            HabitatExtraSpec::CornerSpider {
                web_asset,
                spider_frames,
                silk_color,
                extra,
                ..
            } => {
                check_no_extra(&ep, extra, strict)?;
                validate_png_rel_path(&format!("{ep}.web_asset"), web_asset)?;
                for (fi, f) in spider_frames.iter().enumerate() {
                    validate_png_rel_path(&format!("{ep}.spider_frames[{fi}]"), f)?;
                }
                parse_color(&format!("{ep}.silk_color"), silk_color)?;
            }
        }
    }
    Ok(())
}

fn validate_hallway_sconces(sconces: &HallwaySconcesSpec, strict: bool) -> Result<(), PackError> {
    check_no_extra("rooms.hallway_sconces", &sconces.extra, strict)?;
    parse_color("rooms.hallway_sconces.color", &sconces.color)?;
    if sconces.x_positions.is_empty() || sconces.x_positions.len() > 8 {
        return Err(PackError::SchemaViolation {
            field: "rooms.hallway_sconces.x_positions".to_owned(),
            reason: "length must be 1..=8".to_owned(),
        });
    }
    for (i, &x) in sconces.x_positions.iter().enumerate() {
        validate_finite_range(
            &format!("rooms.hallway_sconces.x_positions[{i}]"),
            x,
            0.0,
            512.0,
        )?;
    }
    validate_finite_range("rooms.hallway_sconces.y_norm", sconces.y_norm, 0.0, 1.0)?;
    validate_finite_range("rooms.hallway_sconces.radius", sconces.radius, 1.0, 64.0)?;
    if !(100..=60_000).contains(&sconces.period_ms) {
        return Err(PackError::SchemaViolation {
            field: "rooms.hallway_sconces.period_ms".to_owned(),
            reason: "period_ms must be 100..=60000".to_owned(),
        });
    }
    Ok(())
}

fn validate_biome_ornaments(ornaments: &BiomeOrnaments, strict: bool) -> Result<(), PackError> {
    check_no_extra("biome.ornaments", &ornaments.extra, strict)?;
    if ornaments.top_bar_underlay.len() > 16 {
        return Err(PackError::SchemaViolation {
            field: "ornaments.top_bar_underlay".to_owned(),
            reason: "cannot exceed 16 placements".to_owned(),
        });
    }
    if ornaments.primary.len() > 32 {
        return Err(PackError::SchemaViolation {
            field: "ornaments.primary".to_owned(),
            reason: "cannot exceed 32 placements".to_owned(),
        });
    }
    if ornaments.modal.len() > 32 {
        return Err(PackError::SchemaViolation {
            field: "ornaments.modal".to_owned(),
            reason: "cannot exceed 32 placements".to_owned(),
        });
    }
    for (group, list) in [
        ("ornaments.top_bar_underlay", &ornaments.top_bar_underlay),
        ("ornaments.primary", &ornaments.primary),
        ("ornaments.modal", &ornaments.modal),
    ] {
        for (i, p) in list.iter().enumerate() {
            validate_ornament_placement(&format!("{group}[{i}]"), p, strict)?;
        }
    }
    Ok(())
}

fn validate_ornament_placement(
    prefix: &str,
    p: &OrnamentPlacement,
    strict: bool,
) -> Result<(), PackError> {
    check_no_extra(prefix, &p.extra, strict)?;
    validate_finite_range(&format!("{prefix}.dx"), p.dx, -1024.0, 1024.0)?;
    validate_finite_range(&format!("{prefix}.dy"), p.dy, -1024.0, 1024.0)?;
    let sp = format!("{prefix}.spec");
    match &p.spec {
        OrnamentSpec::Sprite {
            frames,
            draw_w,
            draw_h,
            width_pad,
            period_ms,
            sway_px,
            glow,
            extra,
            ..
        } => {
            check_no_extra(&sp, extra, strict)?;
            if frames.is_empty() || frames.len() > 16 {
                return Err(PackError::SchemaViolation {
                    field: format!("{sp}.frames"),
                    reason: "length must be 1..=16".to_owned(),
                });
            }
            for (fi, f) in frames.iter().enumerate() {
                validate_png_rel_path(&format!("{sp}.frames[{fi}]"), f)?;
            }
            validate_finite_range(&format!("{sp}.draw_w"), *draw_w, 1.0, 512.0)?;
            validate_finite_range(&format!("{sp}.draw_h"), *draw_h, 1.0, 512.0)?;
            validate_finite_range(&format!("{sp}.width_pad"), *width_pad, -64.0, 64.0)?;
            if let Some(pm) = period_ms {
                if !(100..=60_000).contains(pm) {
                    return Err(PackError::SchemaViolation {
                        field: format!("{sp}.period_ms"),
                        reason: "period_ms must be 100..=60000".to_owned(),
                    });
                }
            }
            if let Some(sw) = sway_px {
                validate_finite_range(&format!("{sp}.sway_px"), *sw, 0.0, 32.0)?;
            }
            if let Some(g) = glow {
                check_no_extra(&format!("{sp}.glow"), &g.extra, strict)?;
                validate_color_stops3(&format!("{sp}.glow.stops"), &g.stops)?;
                validate_finite_range(&format!("{sp}.glow.dx"), g.dx, -256.0, 256.0)?;
                validate_finite_range(&format!("{sp}.glow.dy"), g.dy, -256.0, 256.0)?;
                validate_finite_range(&format!("{sp}.glow.radius"), g.radius, 1.0, 128.0)?;
                if let Some(v) = g.min_scale {
                    validate_finite_range(&format!("{sp}.glow.min_scale"), v, 0.0, 4.0)?;
                }
                if let Some(v) = g.amp_scale {
                    validate_finite_range(&format!("{sp}.glow.amp_scale"), v, 0.0, 4.0)?;
                }
                if let Some(v) = g.min_alpha {
                    validate_finite_range(&format!("{sp}.glow.min_alpha"), v, 0.0, 1.0)?;
                }
                if let Some(v) = g.amp_alpha {
                    validate_finite_range(&format!("{sp}.glow.amp_alpha"), v, 0.0, 1.0)?;
                }
                if let Some(pm) = g.pulse_period_ms {
                    if !(100..=60_000).contains(&pm) {
                        return Err(PackError::SchemaViolation {
                            field: format!("{sp}.glow.pulse_period_ms"),
                            reason: "pulse_period_ms must be 100..=60000".to_owned(),
                        });
                    }
                }
            }
        }
        OrnamentSpec::FourCornersSprite {
            asset,
            draw_w,
            draw_h,
            inset,
            extra,
        } => {
            check_no_extra(&sp, extra, strict)?;
            validate_png_rel_path(&format!("{sp}.asset"), asset)?;
            validate_finite_range(&format!("{sp}.draw_w"), *draw_w, 1.0, 64.0)?;
            validate_finite_range(&format!("{sp}.draw_h"), *draw_h, 1.0, 64.0)?;
            validate_finite_range(&format!("{sp}.inset"), *inset, 0.0, 64.0)?;
        }
        OrnamentSpec::TiledBanner {
            asset,
            swag_w,
            swag_h,
            bulb_colors,
            star_color,
            extra,
            ..
        } => {
            check_no_extra(&sp, extra, strict)?;
            validate_png_rel_path(&format!("{sp}.asset"), asset)?;
            validate_finite_range(&format!("{sp}.swag_w"), *swag_w, 8.0, 256.0)?;
            validate_finite_range(&format!("{sp}.swag_h"), *swag_h, 4.0, 128.0)?;
            if bulb_colors.len() > 8 {
                return Err(PackError::SchemaViolation {
                    field: format!("{sp}.bulb_colors"),
                    reason: "cannot exceed 8 bulb_colors".to_owned(),
                });
            }
            for (ci, c) in bulb_colors.iter().enumerate() {
                parse_color(&format!("{sp}.bulb_colors[{ci}]"), c)?;
            }
            if let Some(sc) = star_color {
                parse_color(&format!("{sp}.star_color"), sc)?;
            }
        }
        OrnamentSpec::LedBank {
            bg,
            border,
            leds,
            extra,
        } => {
            check_no_extra(&sp, extra, strict)?;
            parse_color(&format!("{sp}.bg"), bg)?;
            parse_color(&format!("{sp}.border"), border)?;
            if leds.is_empty() || leds.len() > 8 {
                return Err(PackError::SchemaViolation {
                    field: format!("{sp}.leds"),
                    reason: "length must be 1..=8".to_owned(),
                });
            }
            for (li, led) in leds.iter().enumerate() {
                check_no_extra(&format!("{sp}.leds[{li}]"), &led.extra, strict)?;
                parse_color(&format!("{sp}.leds[{li}].color"), &led.color)?;
                if !(100..=60_000).contains(&led.period_ms) {
                    return Err(PackError::SchemaViolation {
                        field: format!("{sp}.leds[{li}].period_ms"),
                        reason: "period_ms must be 100..=60000".to_owned(),
                    });
                }
            }
        }
        OrnamentSpec::KeycapCharms {
            pin_color,
            border_color,
            charms,
            extra,
        } => {
            check_no_extra(&sp, extra, strict)?;
            parse_color(&format!("{sp}.pin_color"), pin_color)?;
            parse_color(&format!("{sp}.border_color"), border_color)?;
            if charms.is_empty() || charms.len() > 8 {
                return Err(PackError::SchemaViolation {
                    field: format!("{sp}.charms"),
                    reason: "length must be 1..=8".to_owned(),
                });
            }
            for (ci, ch) in charms.iter().enumerate() {
                check_no_extra(&format!("{sp}.charms[{ci}]"), &ch.extra, strict)?;
                parse_color(&format!("{sp}.charms[{ci}].bg"), &ch.bg)?;
                parse_color(&format!("{sp}.charms[{ci}].fg"), &ch.fg)?;
            }
        }
        OrnamentSpec::SonarBeacon { color, extra, .. } => {
            check_no_extra(&sp, extra, strict)?;
            parse_color(&format!("{sp}.color"), color)?;
        }
        OrnamentSpec::ArcadeHud {
            bg,
            border,
            heart_asset,
            coin_asset,
            led_color,
            extra,
            ..
        } => {
            check_no_extra(&sp, extra, strict)?;
            parse_color(&format!("{sp}.bg"), bg)?;
            parse_color(&format!("{sp}.border"), border)?;
            validate_png_rel_path(&format!("{sp}.heart_asset"), heart_asset)?;
            validate_png_rel_path(&format!("{sp}.coin_asset"), coin_asset)?;
            parse_color(&format!("{sp}.led_color"), led_color)?;
        }
        OrnamentSpec::RoamingSpider {
            frames,
            silk_color,
            span_x_param,
            span_x_max,
            drop_y,
            sprite_w,
            sprite_h,
            extra,
            ..
        } => {
            check_no_extra(&sp, extra, strict)?;
            for (fi, f) in frames.iter().enumerate() {
                validate_png_rel_path(&format!("{sp}.frames[{fi}]"), f)?;
            }
            parse_color(&format!("{sp}.silk_color"), silk_color)?;
            validate_finite_range(&format!("{sp}.span_x_param"), *span_x_param, 0.0, 512.0)?;
            validate_finite_range(&format!("{sp}.span_x_max"), *span_x_max, 0.0, 512.0)?;
            validate_finite_range(&format!("{sp}.drop_y"), *drop_y, 0.0, 256.0)?;
            validate_finite_range(&format!("{sp}.sprite_w"), *sprite_w, 4.0, 128.0)?;
            validate_finite_range(&format!("{sp}.sprite_h"), *sprite_h, 4.0, 128.0)?;
        }
        OrnamentSpec::GutterPetals {
            color,
            shadow_color,
            extra,
        } => {
            check_no_extra(&sp, extra, strict)?;
            parse_color(&format!("{sp}.color"), color)?;
            parse_color(&format!("{sp}.shadow_color"), shadow_color)?;
        }
        OrnamentSpec::ModalPetals {
            color,
            x_fracs,
            extra,
            ..
        } => {
            check_no_extra(&sp, extra, strict)?;
            parse_color(&format!("{sp}.color"), color)?;
            if x_fracs.is_empty() || x_fracs.len() > 16 {
                return Err(PackError::SchemaViolation {
                    field: format!("{sp}.x_fracs"),
                    reason: "length must be 1..=16".to_owned(),
                });
            }
            for (fi, &xf) in x_fracs.iter().enumerate() {
                validate_finite_range(&format!("{sp}.x_fracs[{fi}]"), xf, 0.0, 1.0)?;
            }
        }
    }
    Ok(())
}

fn validate_delete_fx_spec(spec: &DeleteFxSpec, strict: bool) -> Result<(), PackError> {
    check_no_extra("delete_fx", &spec.extra, strict)?;
    if spec.hold_ms < MIN_DELETE_HOLD_MS {
        return Err(PackError::DeleteHoldTooShort {
            hold_ms: spec.hold_ms,
            min_ms: MIN_DELETE_HOLD_MS,
        });
    }
    if spec.hold_ms > MAX_DELETE_HOLD_MS {
        return Err(PackError::SchemaViolation {
            field: "delete_fx.hold_ms".to_owned(),
            reason: format!("hold_ms {} exceeds max {MAX_DELETE_HOLD_MS}", spec.hold_ms),
        });
    }
    if let Some(preset) = &spec.preset {
        let len = preset.chars().count();
        if len == 0 || len > 32 {
            return Err(PackError::SchemaViolation {
                field: "delete_fx.preset".to_owned(),
                reason: "length must be 1..=32".to_owned(),
            });
        }
    }
    if let Some(easing) = &spec.easing {
        let len = easing.chars().count();
        if len == 0 || len > 32 {
            return Err(PackError::SchemaViolation {
                field: "delete_fx.easing".to_owned(),
                reason: "length must be 1..=32".to_owned(),
            });
        }
    }
    Ok(())
}

fn validate_buddy_manifest(buddy: &BuddyPersonality, strict: bool) -> Result<(), PackError> {
    check_no_extra("buddy", &buddy.extra, strict)?;
    if !is_ascii_slug(&buddy.id, 2, 32, false, b"_") {
        return Err(PackError::SchemaViolation {
            field: "buddy.id".to_owned(),
            reason: "must match ^[a-z][a-z0-9_]{1,31}$".to_owned(),
        });
    }
    let label_len = buddy.label.chars().count();
    if label_len == 0 || label_len > 24 {
        return Err(PackError::SchemaViolation {
            field: "buddy.label".to_owned(),
            reason: "length must be 1..=24".to_owned(),
        });
    }
    let trait_len = buddy.trait_label.chars().count();
    if !(2..=24).contains(&trait_len) {
        return Err(PackError::SchemaViolation {
            field: "buddy.trait".to_owned(),
            reason: "length must be 2..=24".to_owned(),
        });
    }
    let bio_len = buddy.bio.chars().count();
    if !(4..=72).contains(&bio_len) || has_line_breaks_or_tab(&buddy.bio) {
        return Err(PackError::SchemaViolation {
            field: "buddy.bio".to_owned(),
            reason: "single-line bio length must be 4..=72".to_owned(),
        });
    }
    if let Some(vp) = &buddy.voice_prompt {
        let vp_len = vp.chars().count();
        if !(4..=280).contains(&vp_len) {
            return Err(PackError::SchemaViolation {
                field: "buddy.voice_prompt".to_owned(),
                reason: format!("voice_prompt length {vp_len} must be 4..=280"),
            });
        }
    }
    if let Some(expr) = &buddy.face_expression {
        let expr_len = expr.chars().count();
        if !(3..=9).contains(&expr_len) {
            return Err(PackError::SchemaViolation {
                field: "buddy.face_expression".to_owned(),
                reason: "length must be 3..=9".to_owned(),
            });
        }
    }

    validate_sprite_manifest("buddy.sprite", &buddy.sprite, strict, true)?;

    check_no_extra("buddy.pace", &buddy.pace.extra, strict)?;
    if !buddy.pace.speed.is_finite() || !(0.5..=1.75).contains(&buddy.pace.speed) {
        return Err(PackError::SchemaViolation {
            field: "buddy.pace.speed".to_owned(),
            reason: "must be 0.5..=1.75".to_owned(),
        });
    }
    if !buddy.pace.nap_chance.is_finite() || !(0.0..=0.6).contains(&buddy.pace.nap_chance) {
        return Err(PackError::SchemaViolation {
            field: "buddy.pace.nap_chance".to_owned(),
            reason: "must be 0.0..=0.6".to_owned(),
        });
    }

    check_no_extra("buddy.quips", &buddy.quips.extra, strict)?;
    validate_quip_list("buddy.quips.idle", &buddy.quips.idle)?;
    validate_quip_list("buddy.quips.work", &buddy.quips.work)?;
    validate_quip_list("buddy.quips.react", &buddy.quips.react)?;
    if let Some(alert) = &buddy.quips.alert {
        validate_quip_list("buddy.quips.alert", alert)?;
    }

    if let Some(pairing) = &buddy.pairing {
        check_no_extra("buddy.pairing", &pairing.extra, strict)?;
        if let Some(hat) = &pairing.hat {
            if !is_ascii_slug(hat, 1, 32, true, b"_-") {
                return Err(PackError::SchemaViolation {
                    field: "buddy.pairing.hat".to_owned(),
                    reason: "invalid slug".to_owned(),
                });
            }
        }
        if let Some(acc) = &pairing.accessory {
            if !is_ascii_slug(acc, 1, 32, true, b"_-") {
                return Err(PackError::SchemaViolation {
                    field: "buddy.pairing.accessory".to_owned(),
                    reason: "invalid slug".to_owned(),
                });
            }
        }
    }

    if let Some(oled) = &buddy.oled {
        check_no_extra("buddy.oled", &oled.extra, strict)?;
        if let Some(tok) = &oled.color_token {
            if !OLED_COLOR_TOKENS.contains(&tok.as_str()) {
                return Err(PackError::SchemaViolation {
                    field: "buddy.oled.color_token".to_owned(),
                    reason: format!("unknown OLED token '{tok}'"),
                });
            }
        }
        if let Some(hex) = &oled.accent_hex {
            if hex.len() != 7
                || !hex.starts_with('#')
                || !hex[1..].bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(PackError::InvalidColor {
                    field: "buddy.oled.accent_hex".to_owned(),
                    value: hex.clone(),
                });
            }
        }
    }

    Ok(())
}

fn validate_gear_manifest(gear: &GearPack, strict: bool) -> Result<(), PackError> {
    check_no_extra("gear", &gear.extra, strict)?;
    if !is_ascii_slug(&gear.id, 1, 32, true, b"_-") {
        return Err(PackError::SchemaViolation {
            field: "gear.id".to_owned(),
            reason: "must match ^[a-z0-9][a-z0-9_-]{0,31}$".to_owned(),
        });
    }
    let label_len = gear.label.chars().count();
    if label_len == 0 || label_len > 32 {
        return Err(PackError::SchemaViolation {
            field: "gear.label".to_owned(),
            reason: "length must be 1..=32".to_owned(),
        });
    }
    if !is_ascii_slug(&gear.slot, 1, 32, true, b"_-") {
        return Err(PackError::SchemaViolation {
            field: "gear.slot".to_owned(),
            reason: "must match ^[a-z0-9][a-z0-9_-]{0,31}$".to_owned(),
        });
    }
    if let Some(socket) = &gear.socket {
        if !is_ascii_slug(socket, 1, 32, false, b"_-") {
            return Err(PackError::SchemaViolation {
                field: "gear.socket".to_owned(),
                reason: "invalid socket name".to_owned(),
            });
        }
    }
    if let Some(z) = gear.z_order {
        if !(-10..=20).contains(&z) {
            return Err(PackError::SchemaViolation {
                field: "gear.z_order".to_owned(),
                reason: "must be -10..=20".to_owned(),
            });
        }
    }
    if let Some(off) = &gear.offset {
        check_no_extra("gear.offset", &off.extra, strict)?;
        if !(-16..=16).contains(&off.dx) || !(-16..=16).contains(&off.dy) {
            return Err(PackError::SchemaViolation {
                field: "gear.offset".to_owned(),
                reason: "dx/dy must be -16..=16".to_owned(),
            });
        }
    }

    match (&gear.static_path, &gear.sprite) {
        (Some(path), None) => {
            validate_safe_rel_path("gear.static_path", path)?;
            if !(has_nonempty_stem_with_ext(path, ".svg")
                || has_nonempty_stem_with_ext(path, ".png"))
            {
                return Err(PackError::SchemaViolation {
                    field: "gear.static_path".to_owned(),
                    reason: "static_path must have a non-empty stem ending in .svg or .png"
                        .to_owned(),
                });
            }
        }
        (None, Some(sprite)) => {
            validate_sprite_manifest("gear.sprite", sprite, strict, false)?;
        }
        (Some(_), Some(_)) => {
            return Err(PackError::SchemaViolation {
                field: "gear".to_owned(),
                reason: "cannot declare both static_path and sprite (oneOf)".to_owned(),
            });
        }
        (None, None) => {
            return Err(PackError::SchemaViolation {
                field: "gear".to_owned(),
                reason: "must declare either static_path or sprite".to_owned(),
            });
        }
    }
    Ok(())
}

fn validate_prop_manifest(prop: &PropPack, strict: bool) -> Result<(), PackError> {
    check_no_extra("prop", &prop.extra, strict)?;
    if prop.schema != SCHEMA_PROP {
        return Err(PackError::UnsupportedSchema {
            schema: prop.schema.clone(),
        });
    }
    if !is_ascii_slug(&prop.id, 2, 32, true, b"_-") {
        return Err(PackError::SchemaViolation {
            field: "prop.id".to_owned(),
            reason: "must match ^[a-z0-9][a-z0-9_-]{1,31}$".to_owned(),
        });
    }
    let name_len = prop.name.chars().count();
    if name_len == 0 || name_len > 48 {
        return Err(PackError::SchemaViolation {
            field: "prop.name".to_owned(),
            reason: "length must be 1..=48".to_owned(),
        });
    }
    validate_sprite_manifest("prop.sprite", &prop.sprite, strict, false)?;

    if let Some(rate) = prop.max_transitions_per_sec {
        if rate == 0 || rate > MAX_PROP_TRANSITIONS_PER_SEC {
            return Err(PackError::FsmCapViolation {
                field: "prop.max_transitions_per_sec".to_owned(),
                reason: format!("rate {rate} must be 1..={MAX_PROP_TRANSITIONS_PER_SEC}"),
            });
        }
    }
    if prop.states.is_empty() || prop.states.len() > MAX_PROP_STATES {
        return Err(PackError::FsmCapViolation {
            field: "prop.states".to_owned(),
            reason: format!("state count {} must be 1..={MAX_PROP_STATES}", prop.states.len()),
        });
    }
    if !is_ascii_slug(&prop.initial_state, 1, 32, false, b"_-")
        || !prop.states.contains_key(&prop.initial_state)
    {
        return Err(PackError::FsmReferenceInvalid {
            field: "prop.initial_state".to_owned(),
            reason: format!("initial_state '{}' missing from states", prop.initial_state),
        });
    }

    for (state_name, state) in &prop.states {
        if !is_ascii_slug(state_name, 1, 32, false, b"_-") {
            return Err(PackError::SchemaViolation {
                field: format!("prop.states.{state_name}"),
                reason: "invalid state name".to_owned(),
            });
        }
        check_no_extra(&format!("prop.states.{state_name}"), &state.extra, strict)?;
        if !prop.sprite.animations.contains_key(&state.animation) {
            return Err(PackError::FsmReferenceInvalid {
                field: format!("prop.states.{state_name}.animation"),
                reason: format!(
                    "animation '{}' missing from sprite.animations",
                    state.animation
                ),
            });
        }
        if let Some(quip) = &state.quip {
            let len = quip.chars().count();
            if !(2..=40).contains(&len) || has_line_breaks_or_tab(quip) {
                return Err(PackError::SchemaViolation {
                    field: format!("prop.states.{state_name}.quip"),
                    reason: "single-line quip length must be 2..=40".to_owned(),
                });
            }
        }
        if let Some(cue) = &state.audio_cue {
            if !is_ascii_slug(cue, 1, 64, true, b"_.-") {
                return Err(PackError::SchemaViolation {
                    field: format!("prop.states.{state_name}.audio_cue"),
                    reason: "invalid audio_cue identifier".to_owned(),
                });
            }
        }
        if let Some(auto) = &state.auto_next {
            check_no_extra(
                &format!("prop.states.{state_name}.auto_next"),
                &auto.extra,
                strict,
            )?;
            if !prop.states.contains_key(&auto.to) {
                return Err(PackError::FsmReferenceInvalid {
                    field: format!("prop.states.{state_name}.auto_next.to"),
                    reason: format!("target state '{}' missing from states", auto.to),
                });
            }
            if !(100..=60_000).contains(&auto.after_ms) {
                return Err(PackError::FsmCapViolation {
                    field: format!("prop.states.{state_name}.auto_next.after_ms"),
                    reason: "after_ms must be 100..=60000".to_owned(),
                });
            }
        }
    }

    if prop.triggers.is_empty() || prop.triggers.len() > MAX_PROP_TRIGGERS {
        return Err(PackError::FsmCapViolation {
            field: "prop.triggers".to_owned(),
            reason: format!(
                "trigger count {} must be 1..={MAX_PROP_TRIGGERS}",
                prop.triggers.len()
            ),
        });
    }
    for (idx, trig) in prop.triggers.iter().enumerate() {
        check_no_extra(&format!("prop.triggers[{idx}]"), &trig.extra, strict)?;
        if trig.from != "*" && !prop.states.contains_key(&trig.from) {
            return Err(PackError::FsmReferenceInvalid {
                field: format!("prop.triggers[{idx}].from"),
                reason: format!("source state '{}' missing from states", trig.from),
            });
        }
        if !prop.states.contains_key(&trig.to) {
            return Err(PackError::FsmReferenceInvalid {
                field: format!("prop.triggers[{idx}].to"),
                reason: format!("target state '{}' missing from states", trig.to),
            });
        }
        if let Some(cue) = &trig.audio_cue {
            if !is_ascii_slug(cue, 1, 64, true, b"_.-") {
                return Err(PackError::SchemaViolation {
                    field: format!("prop.triggers[{idx}].audio_cue"),
                    reason: "invalid audio_cue identifier".to_owned(),
                });
            }
        }
        if let Some(cd) = trig.cooldown_ms {
            if cd > 60_000 {
                return Err(PackError::FsmCapViolation {
                    field: format!("prop.triggers[{idx}].cooldown_ms"),
                    reason: "cooldown_ms must be 0..=60000".to_owned(),
                });
            }
        }
    }

    Ok(())
}

fn reject_forbidden_skin_json(location: &str, val: &Value) -> Result<(), PackError> {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                if let Some(&forbidden) = FORBIDDEN_SKIN_KEYS
                    .iter()
                    .find(|&&f| k.eq_ignore_ascii_case(f))
                {
                    return Err(PackError::SchemaViolation {
                        field: format!("{location}.{k}"),
                        reason: format!("forbidden executable key '{forbidden}' in skin pack"),
                    });
                }
                reject_forbidden_skin_json(&format!("{location}.{k}"), v)?;
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                reject_forbidden_skin_json(&format!("{location}[{idx}]"), item)?;
            }
        }
        Value::String(s) => {
            if s.contains("..") || s.contains("//") || s.to_ascii_lowercase().contains("@import") {
                return Err(PackError::RemoteUrlForbidden {
                    location: location.to_owned(),
                    value: s.to_owned(),
                });
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    Ok(())
}

fn is_skin_slug(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || s.contains("..") {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_hex_color(s: &str) -> bool {
    let bytes = s.as_bytes();
    (bytes.len() == 7 || bytes.len() == 9)
        && bytes[0] == b'#'
        && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

fn validate_skin_manifest(skin: &SkinPack, strict: bool) -> Result<(), PackError> {
    check_no_extra("skin", &skin.extra, strict)?;
    if skin.schema != SCHEMA_SKIN {
        return Err(PackError::UnsupportedSchema {
            schema: skin.schema.clone(),
        });
    }
    if !is_skin_slug(&skin.id) {
        return Err(PackError::SchemaViolation {
            field: "skin.id".to_owned(),
            reason: "must be 1..=64 ASCII slug chars without '..'".to_owned(),
        });
    }
    if let Some(label) = &skin.label {
        let len = label.chars().count();
        if len == 0 || len > 48 || has_line_breaks_or_tab(label) {
            return Err(PackError::SchemaViolation {
                field: "skin.label".to_owned(),
                reason: "length must be 1..=48 single-line chars".to_owned(),
            });
        }
    }
    if let Some(palette_id) = &skin.palette_id {
        if !is_skin_slug(palette_id) {
            return Err(PackError::SchemaViolation {
                field: "skin.palette_id".to_owned(),
                reason: "must be 1..=64 ASCII slug chars without '..'".to_owned(),
            });
        }
    }
    if let Some(tokens) = &skin.tokens {
        for (slot, hex) in tokens {
            if !SKIN_TOKEN_KEYS.contains(&slot.as_str()) {
                if strict {
                    return Err(PackError::UnknownField {
                        path: "skin.tokens".to_owned(),
                        field: slot.clone(),
                    });
                }
                continue;
            }
            if !is_hex_color(hex) {
                return Err(PackError::InvalidColor {
                    field: format!("skin.tokens.{slot}"),
                    value: hex.clone(),
                });
            }
        }
    }

    if let Some(ref legacy_mode) = skin.legacy_mode {
        let mapped = match legacy_mode.as_str() {
            "boring" => ChromeStyle::Minimal,
            "fun" => ChromeStyle::Pixel,
            other => {
                return Err(PackError::SchemaViolation {
                    field: "skin.mode".to_owned(),
                    reason: format!("invalid legacy skin mode '{other}' (expected boring | fun)"),
                });
            }
        };
        if let Some(explicit) = skin.chrome_style {
            if explicit != mapped {
                return Err(PackError::SchemaViolation {
                    field: "skin.chrome_style".to_owned(),
                    reason: "skin.chrome_style contradicts legacy skin.mode".to_owned(),
                });
            }
        }
    }
    let effective_chrome_style = skin.effective_chrome_style();
    if let Some(chrome) = &skin.chrome {
        check_no_extra("skin.chrome", &chrome.extra, strict)?;
        if let Some(bw) = chrome.border_px {
            if bw > 8 {
                return Err(PackError::SchemaViolation {
                    field: "skin.chrome.border_px".to_owned(),
                    reason: "must be 0..=8".to_owned(),
                });
            }
        }
        if let Some(radius) = chrome.corner_radius_px {
            if radius > 32 {
                return Err(PackError::SchemaViolation {
                    field: "skin.chrome.corner_radius_px".to_owned(),
                    reason: "must be 0..=32".to_owned(),
                });
            }
            let pixel_snapped = chrome
                .pixel_snapped
                .unwrap_or(effective_chrome_style == ChromeStyle::Pixel);
            if pixel_snapped && radius != 0 {
                return Err(PackError::SchemaViolation {
                    field: "skin.chrome.corner_radius_px".to_owned(),
                    reason: "pixel_snapped chrome requires corner_radius_px == 0".to_owned(),
                });
            }
        }
    }

    if let Some(ornaments) = &skin.ornaments {
        if ornaments.len() > MAX_SKIN_ORNAMENTS {
            return Err(PackError::SchemaViolation {
                field: "skin.ornaments".to_owned(),
                reason: format!(
                    "ornament count {} exceeds cap {MAX_SKIN_ORNAMENTS}",
                    ornaments.len()
                ),
            });
        }
        if effective_chrome_style == ChromeStyle::Minimal && !ornaments.is_empty() {
            return Err(PackError::SchemaViolation {
                field: "skin.ornaments".to_owned(),
                reason: "minimal skins must carry zero ornaments".to_owned(),
            });
        }
        for (idx, orn) in ornaments.iter().enumerate() {
            check_no_extra(&format!("skin.ornaments[{idx}]"), &orn.extra, strict)?;
            if !is_skin_slug(&orn.id) {
                return Err(PackError::SchemaViolation {
                    field: format!("skin.ornaments[{idx}].id"),
                    reason: "invalid ornament id slug".to_owned(),
                });
            }
            if orn.pointer_events {
                return Err(PackError::SchemaViolation {
                    field: format!("skin.ornaments[{idx}].pointer_events"),
                    reason: "ornaments must keep pointer_events == false".to_owned(),
                });
            }
            if orn.z_index != SKIN_ORNAMENT_Z_INDEX {
                return Err(PackError::SchemaViolation {
                    field: format!("skin.ornaments[{idx}].z_index"),
                    reason: format!("ornaments must use z_index == {SKIN_ORNAMENT_Z_INDEX}"),
                });
            }
            if !orn.x.is_finite()
                || !orn.y.is_finite()
                || !orn.width.is_finite()
                || !orn.height.is_finite()
                || orn.x < 0.0
                || orn.y < 0.0
                || orn.width <= 0.0
                || orn.height <= 0.0
                || !(orn.x + orn.width).is_finite()
                || !(orn.y + orn.height).is_finite()
            {
                return Err(PackError::SchemaViolation {
                    field: format!("skin.ornaments[{idx}]"),
                    reason: "ornament geometry must be finite with x,y >= 0 and width,height > 0"
                        .to_owned(),
                });
            }
            if !is_hex_color(&orn.color) {
                return Err(PackError::InvalidColor {
                    field: format!("skin.ornaments[{idx}].color"),
                    value: orn.color.clone(),
                });
            }
        }
    }

    Ok(())
}

fn validate_visual_slot(field: &str, slot: &VisualSlot, strict: bool) -> Result<(), PackError> {
    match slot {
        VisualSlot::Path(p) => validate_visual_or_json_path(field, p),
        VisualSlot::Sprite(sprite) => validate_sprite_manifest(field, sprite, strict, false),
    }
}

fn validate_visual_or_json_path(field: &str, path: &str) -> Result<(), PackError> {
    validate_safe_rel_path(field, path)?;
    if !(has_nonempty_stem_with_ext(path, ".svg")
        || has_nonempty_stem_with_ext(path, ".png")
        || has_nonempty_stem_with_ext(path, ".json"))
    {
        return Err(PackError::SchemaViolation {
            field: field.to_owned(),
            reason: "path must have a non-empty stem ending in .svg, .png, or .json".to_owned(),
        });
    }
    Ok(())
}

fn validate_json_rel_path(field: &str, path: &str) -> Result<(), PackError> {
    validate_safe_rel_path(field, path)?;
    if !has_nonempty_stem_with_ext(path, ".json") {
        return Err(PackError::SchemaViolation {
            field: field.to_owned(),
            reason: "path must have a non-empty stem ending in .json".to_owned(),
        });
    }
    Ok(())
}

fn validate_quip_list(field: &str, list: &[String]) -> Result<(), PackError> {
    if list.is_empty() || list.len() > 8 {
        return Err(PackError::SchemaViolation {
            field: field.to_owned(),
            reason: "quip list must have 1..=8 entries".to_owned(),
        });
    }
    let mut seen = BTreeSet::new();
    for item in list {
        let len = item.chars().count();
        if !(2..=40).contains(&len) || has_line_breaks_or_tab(item) {
            return Err(PackError::SchemaViolation {
                field: field.to_owned(),
                reason: "quip must be single-line and 2..=40 chars".to_owned(),
            });
        }
        if !seen.insert(item.as_str()) {
            return Err(PackError::SchemaViolation {
                field: field.to_owned(),
                reason: format!("duplicate quip '{item}'"),
            });
        }
    }
    Ok(())
}

fn read_utf8_rel_file(root_fd: RawFd, rel: &str, max_bytes: usize) -> Result<String, PackError> {
    let bytes = read_rel_file_nofollow(root_fd, rel, max_bytes)?;
    String::from_utf8(bytes).map_err(|e| PackError::InvalidJson {
        path: rel.to_owned(),
        message: format!("file is not valid UTF-8: {e}"),
    })
}

fn read_clean_json_rel_file(
    root_fd: RawFd,
    rel: &str,
    max_bytes: usize,
    strict: bool,
) -> Result<Value, PackError> {
    let text = read_utf8_rel_file(root_fd, rel, max_bytes)?;
    let val: Value = serde_json::from_str(&text).map_err(|e| PackError::InvalidJson {
        path: rel.to_owned(),
        message: e.to_string(),
    })?;
    scan_json_for_remote_urls(rel, &val)?;
    reject_disallowed_nulls(rel, &val, strict)?;
    Ok(val)
}

fn decode_json_value<T: DeserializeOwned>(path: &str, val: Value) -> Result<T, PackError> {
    serde_json::from_value(val).map_err(|e| PackError::InvalidJson {
        path: path.to_owned(),
        message: e.to_string(),
    })
}

pub(crate) fn scan_json_for_remote_urls(location: &str, val: &Value) -> Result<(), PackError> {
    match val {
        Value::String(s) => check_string_no_remote_url(location, s)?,
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                scan_json_for_remote_urls(&format!("{location}[{idx}]"), item)?;
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                check_string_no_remote_url(&format!("{location}.<key>"), k)?;
                scan_json_for_remote_urls(&format!("{location}.{k}"), v)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    Ok(())
}

fn check_string_no_remote_url(location: &str, s: &str) -> Result<(), PackError> {
    let lower = s.to_ascii_lowercase();
    for scheme in FORBIDDEN_URL_SCHEMES {
        if lower.contains(scheme) {
            return Err(PackError::RemoteUrlForbidden {
                location: location.to_owned(),
                value: s.to_owned(),
            });
        }
    }
    Ok(())
}

/// None of the six OwO v2 pack schemas allow JSON `null`. In strict mode, reject `null` anywhere;
/// in runtime mode, reject `null` on security-critical / const fields so `"default_enabled": null`
/// or `"schema": null` can never silently deserialize as `None`.
fn reject_disallowed_nulls(location: &str, val: &Value, strict: bool) -> Result<(), PackError> {
    const ALWAYS_NON_NULL_KEYS: &[&str] = &[
        "schema",
        "default_enabled",
        "respect_speak_mute",
        "delete_fx",
        "frame_style",
        "palette",
        "sprite",
        "chrome",
        "ornaments",
        "pointer_events",
        "z_index",
    ];
    match val {
        Value::Null if strict => Err(PackError::SchemaViolation {
            field: location.to_owned(),
            reason: "null value is disallowed by OwO v2 pack schemas".to_owned(),
        }),
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                reject_disallowed_nulls(&format!("{location}[{idx}]"), item, strict)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (k, v) in map {
                let child = format!("{location}.{k}");
                if v.is_null() && (strict || ALWAYS_NON_NULL_KEYS.contains(&k.as_str())) {
                    return Err(PackError::SchemaViolation {
                        field: child,
                        reason: "null value is disallowed by OwO v2 pack schemas".to_owned(),
                    });
                }
                reject_disallowed_nulls(&child, v, strict)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(crate) fn check_no_extra(
    path: &str,
    extra: &BTreeMap<String, Value>,
    strict: bool,
) -> Result<(), PackError> {
    if strict {
        if let Some(first_key) = extra.keys().next() {
            return Err(PackError::UnknownField {
                path: path.to_owned(),
                field: first_key.clone(),
            });
        }
    }
    Ok(())
}

pub(crate) fn has_nonempty_stem_with_ext(path: &str, ext: &str) -> bool {
    let leaf = path.rsplit('/').next().unwrap_or(path);
    leaf.strip_suffix(ext).is_some_and(|stem| !stem.is_empty())
}

fn is_valid_buddy_sheet_filename(path: &str) -> bool {
    let Some(stem) = path.strip_suffix(".png") else {
        return false;
    };
    !stem.is_empty()
        && stem.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

pub(crate) fn is_ascii_slug(
    s: &str,
    min: usize,
    max: usize,
    digit_start: bool,
    extra: &[u8],
) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < min || bytes.len() > max {
        return false;
    }
    let first_ok = bytes[0].is_ascii_lowercase() || (digit_start && bytes[0].is_ascii_digit());
    first_ok
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || extra.contains(b))
}

fn has_line_breaks_or_tab(s: &str) -> bool {
    s.contains('\r') || s.contains('\n') || s.contains('\t')
}
