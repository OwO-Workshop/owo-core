//! Layer 4 stateful sequence fuzzer for `owo-packs` (`CHARTER.md` Pillar 4, Almanac Ch 1):
//! exercises seeded untrusted PNG/zlib/SVG/XML/WAV/Opus/tones/WCAG-palette mutations alongside
//! stateful atomic `install_pack` upgrades & corrupt-pack rejections against an independent
//! filesystem effect-counting oracle verifying LKG preservation and zero leftover staging dirs,
//! with automatic `ddmin` shrinking and fault-injected checker self-tests.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use owo_ctl::fuzz::{
    run_stateful_fuzzer, shrink_failing_sequence, FuzzBudget, FuzzTempDir, SplitMix64,
};
use owo_packs::{
    decode_png_rgba_bounded, encode_rgba_png, install_pack, png_crc32,
    validate_custom_palette_value, validate_pack, validate_png_bytes, validate_svg_str,
    MAX_DECODED_RGBA_BYTES,
};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Reads the destination pack directory's Unix inode directly from the filesystem so the oracle
/// independently detects atomic directory swaps (`install_pack` creates a fresh staging dir with
/// a new inode on every commit, even when final `gear.json` bytes are identical!).
fn read_dir_inode(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path).ok().map(|m| m.ino())
}

fn make_valid_wav(sample_rate: u32, channels: u16, bits: u16, pcm_len: usize) -> Vec<u8> {
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits / 8);
    let block_align = channels * (bits / 8);
    let data_size = pcm_len as u32;
    let riff_size = 36 + data_size;
    let mut out = Vec::with_capacity(44 + pcm_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());
    out.resize(44 + pcm_len, 0u8);
    out
}

fn make_valid_opus_ogg() -> Vec<u8> {
    let mut out = Vec::with_capacity(47);
    out.extend_from_slice(b"OggS");
    out.push(0);
    out.push(0x02);
    out.extend_from_slice(&[0u8; 20]);
    out.push(1);
    out.push(19);
    out.extend_from_slice(b"OpusHead");
    out.extend_from_slice(&[1, 1, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
    out
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&png_crc32(&out[crc_start..]).to_be_bytes());
}

fn stage_valid_gear_pack(src_dir: &Path, revision: u32, fill: u8) -> Result<String, String> {
    let _ = fs::remove_dir_all(src_dir);
    fs::create_dir_all(src_dir).map_err(|e| format!("mkdir src: {e}"))?;
    let manifest = json!({
        "schema": "owo.gear-pack.v1",
        "id": "fuzz-crown",
        "label": format!("Fuzz Crown Rev {revision}"),
        "slot": "hat",
        "socket": "hat",
        "z_order": 5,
        "silhouette_tint": false,
        "offset": { "dx": 0, "dy": -1 },
        "sprite": {
            "schema": "owo.sprite.v1",
            "sheet_path": "sheet.png",
            "frame_w": 32,
            "frame_h": 32,
            "animations": {
                "idle": { "row": 0, "frames": 2, "fps": 4.0, "loop": true }
            }
        }
    });
    let manifest_text =
        serde_json::to_string_pretty(&manifest).map_err(|e| format!("encode gear: {e}"))?;
    // 2 frames x 32px = 64x32 RGBA PNG
    let rgba = vec![fill; 64 * 32 * 4];
    let png = encode_rgba_png(64, 32, &rgba).map_err(|e| format!("encode gear png: {e}"))?;
    fs::write(src_dir.join("gear.json"), &manifest_text).map_err(|e| format!("write gear: {e}"))?;
    fs::write(src_dir.join("sheet.png"), png).map_err(|e| format!("write png: {e}"))?;
    Ok(manifest_text)
}

fn stage_corrupt_gear_pack(src_dir: &Path, variant: u8) -> Result<(), String> {
    let _ = fs::remove_dir_all(src_dir);
    fs::create_dir_all(src_dir).map_err(|e| format!("mkdir corrupt src: {e}"))?;
    let manifest = json!({
        "schema": "owo.gear-pack.v1",
        "id": "fuzz-crown",
        "label": "Corrupt Pack",
        "slot": "hat",
        "socket": "hat",
        "z_order": 5,
        "sprite": {
            "schema": "owo.sprite.v1",
            "sheet_path": "sheet.png",
            "frame_w": 32,
            "frame_h": 32,
            "animations": {
                "idle": { "row": 0, "frames": 2, "fps": 4.0, "loop": true }
            }
        }
    });
    let manifest_text =
        serde_json::to_string_pretty(&manifest).map_err(|e| format!("encode corrupt gear: {e}"))?;
    fs::write(src_dir.join("gear.json"), manifest_text)
        .map_err(|e| format!("write corrupt gear: {e}"))?;
    let bad_png: Vec<u8> = match variant % 4 {
        0 => b"NOT_A_PNG_FILE".to_vec(),
        1 => {
            // Wrong dimensions (16x16 instead of 64x32 for 2x 32x32 frames).
            encode_rgba_png(16, 16, &[0x11u8; 16 * 16 * 4])
                .map_err(|e| format!("small png: {e}"))?
        }
        2 => {
            // Valid dims but flipped CRC byte.
            let mut p = encode_rgba_png(64, 32, &[0x22u8; 64 * 32 * 4])
                .map_err(|e| format!("bad crc png: {e}"))?;
            if let Some(b) = p.get_mut(20) {
                *b ^= 0xAA;
            }
            p
        }
        _ => {
            // Truncated before IEND.
            let p = encode_rgba_png(64, 32, &[0x33u8; 64 * 32 * 4])
                .map_err(|e| format!("trunc png: {e}"))?;
            p[..p.len().saturating_sub(12)].to_vec()
        }
    };
    fs::write(src_dir.join("sheet.png"), bad_png)
        .map_err(|e| format!("write corrupt png: {e}"))?;
    Ok(())
}

/// Counts leftover temporary staging directories under `dst_root` (independent FS oracle).
fn count_staging_leftovers(dst_root: &Path) -> Result<usize, String> {
    let mut leftovers = 0usize;
    for entry in fs::read_dir(dst_root).map_err(|e| format!("read_dir dst: {e}"))? {
        let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".owo-pack-stage-") || name.contains(".tmp") {
            leftovers += 1;
        }
    }
    Ok(leftovers)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PacksFuzzOp {
    /// Fuzz PNG/zlib decoder & validator with valid roundtrips and mutated/bomb streams.
    FuzzPngZlib {
        valid: bool,
        mut_kind: u8,
        seed: u64,
    },
    /// Fuzz SVG/XML security validator with valid SVGs and XXE/XSS/URL/NUL payloads.
    FuzzSvgSecurity { valid: bool, attack_kind: u8 },
    /// Fuzz WAV + Opus OGG + `tones.json` audio pack validation (valid vs cap/header violations).
    FuzzAudioPack { valid: bool, violation_kind: u8 },
    /// Fuzz Biome #1 WCAG AA custom color palette validation.
    FuzzCustomPalette { valid: bool, bad_kind: u8 },
    /// Statefully install a valid gear pack upgrade into isolated `dst_root`.
    InstallValidGearUpgrade { color_idx: u8 },
    /// Statefully attempt to install a corrupt gear pack (MUST fail closed & preserve LKG!).
    InstallCorruptGearRejected { variant: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PacksFaultMode {
    None,
    /// Deliberate fault for checker self-test: mutates the destination pack manifest on a
    /// rejected corrupt install (breaking LKG preservation!).
    CorruptDestinationOnFailedInstall,
    /// Deliberate fault for checker self-test: performs a duplicate destination write effect on a
    /// single valid upgrade while leaving the final manifest identical!
    DuplicateInstallEffect,
}

fn generate_packs_sequence(rng: &mut SplitMix64, len: usize) -> Vec<PacksFuzzOp> {
    let mut ops = Vec::with_capacity(len);
    for _ in 0..len {
        let op = match rng.next_usize(6) {
            0 => PacksFuzzOp::FuzzPngZlib {
                valid: rng.next_bool(),
                mut_kind: (rng.next_u64() % 6) as u8,
                seed: rng.next_u64(),
            },
            1 => PacksFuzzOp::FuzzSvgSecurity {
                valid: rng.next_bool(),
                attack_kind: (rng.next_u64() % 6) as u8,
            },
            2 => PacksFuzzOp::FuzzAudioPack {
                valid: rng.next_bool(),
                violation_kind: (rng.next_u64() % 5) as u8,
            },
            3 => PacksFuzzOp::FuzzCustomPalette {
                valid: rng.next_bool(),
                bad_kind: (rng.next_u64() % 4) as u8,
            },
            4 => PacksFuzzOp::InstallValidGearUpgrade {
                color_idx: (rng.next_u64() % 4) as u8,
            },
            _ => PacksFuzzOp::InstallCorruptGearRejected {
                variant: (rng.next_u64() % 4) as u8,
            },
        };
        ops.push(op);
    }
    ops
}

fn bucket_packs_op(op: &PacksFuzzOp) -> usize {
    match op {
        PacksFuzzOp::FuzzPngZlib { .. } => 0,
        PacksFuzzOp::FuzzSvgSecurity { .. } => 1,
        PacksFuzzOp::FuzzAudioPack { .. } => 2,
        PacksFuzzOp::FuzzCustomPalette { .. } => 3,
        PacksFuzzOp::InstallValidGearUpgrade { .. } => 4,
        PacksFuzzOp::InstallCorruptGearRejected { .. } => 5,
    }
}

fn run_packs_sequence(ops: &[PacksFuzzOp], fault_mode: PacksFaultMode) -> Result<(), String> {
    let tmp = FuzzTempDir::new("packs-seq")?;
    let dst_root = tmp.path().join("installed");
    let src_dir = tmp.path().join("staging-src");
    let audio_dir = tmp.path().join("audio-work");
    fs::create_dir_all(&dst_root).map_err(|e| format!("mkdir dst_root: {e}"))?;
    fs::set_permissions(&dst_root, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod dst_root: {e}"))?;

    let fills = [0x20u8, 0x60u8, 0xA0u8, 0xE0u8];
    let mut expected_lkg_manifest: Option<String> = None;
    let mut expected_dest_inode: Option<u64> = None;
    let mut rev: u32 = 0;

    for (step_idx, op) in ops.iter().enumerate() {
        match op {
            PacksFuzzOp::FuzzPngZlib {
                valid,
                mut_kind,
                seed,
            } => {
                if *valid {
                    let mut r = SplitMix64::new(*seed);
                    let w = r.gen_range_usize(1, 8) as u32;
                    let h = r.gen_range_usize(1, 8) as u32;
                    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
                    r.fill_bytes(&mut rgba);
                    let png = encode_rgba_png(w, h, &rgba)
                        .map_err(|e| format!("step {step_idx} encode png: {e}"))?;
                    let info = validate_png_bytes(&png)
                        .map_err(|e| format!("step {step_idx} validate png: {e}"))?;
                    if info.width != w || info.height != h {
                        return Err(format!("step {step_idx}: PNG IHDR dims mismatch"));
                    }
                    let max_rgba =
                        usize::try_from(MAX_DECODED_RGBA_BYTES).unwrap_or(16 * 1024 * 1024);
                    let decoded = decode_png_rgba_bounded(&png, max_rgba)
                        .map_err(|e| format!("step {step_idx} decode png: {e}"))?;
                    if decoded.rgba != rgba {
                        return Err(format!("step {step_idx}: PNG zlib roundtrip pixel mismatch"));
                    }
                } else {
                    let base = encode_rgba_png(2, 2, &[0x44u8; 16])
                        .map_err(|e| format!("base png: {e}"))?;
                    let bad_png: Vec<u8> = match mut_kind % 6 {
                        0 => {
                            // Flip a byte inside PNG (CRC32 mismatch MUST fail closed).
                            let mut b = base.clone();
                            let idx = (*seed as usize % (b.len().saturating_sub(8))) + 8;
                            b[idx] ^= 0x55;
                            b
                        }
                        1 => {
                            // Dimension bomb: 8192 x 8192 RGBA = 256 MiB > 16 MiB cap.
                            let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
                            let mut ihdr = Vec::with_capacity(13);
                            ihdr.extend_from_slice(&8192u32.to_be_bytes());
                            ihdr.extend_from_slice(&8192u32.to_be_bytes());
                            ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
                            push_png_chunk(&mut b, b"IHDR", &ihdr);
                            push_png_chunk(&mut b, b"IDAT", &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
                            push_png_chunk(&mut b, b"IEND", &[]);
                            b
                        }
                        2 => {
                            // Trailing byte after IEND MUST fail closed.
                            let mut b = base.clone();
                            b.push(0x00);
                            b
                        }
                        3 => {
                            // Truncated PNG (missing IEND).
                            base[..base.len().saturating_sub(12)].to_vec()
                        }
                        4 => {
                            // Valid CRC32 framing, corrupt zlib stream in IDAT -> decode_png_rgba_bounded MUST fail.
                            let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
                            let mut ihdr = Vec::with_capacity(13);
                            ihdr.extend_from_slice(&2u32.to_be_bytes());
                            ihdr.extend_from_slice(&2u32.to_be_bytes());
                            ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
                            push_png_chunk(&mut b, b"IHDR", &ihdr);
                            push_png_chunk(&mut b, b"IDAT", &[0xFF, 0xEE, 0xDD, 0xCC, 0xBB]);
                            push_png_chunk(&mut b, b"IEND", &[]);
                            b
                        }
                        _ => {
                            let mut r = SplitMix64::new(*seed);
                            let len = r.gen_range_usize(0, 64);
                            let mut garbage = vec![0u8; len];
                            r.fill_bytes(&mut garbage);
                            garbage
                        }
                    };
                    let max_rgba =
                        usize::try_from(MAX_DECODED_RGBA_BYTES).unwrap_or(16 * 1024 * 1024);
                    let decode_res = decode_png_rgba_bounded(&bad_png, max_rgba);
                    if decode_res.is_ok() {
                        return Err(format!(
                            "step {step_idx}: adversarial PNG/zlib mut_kind={mut_kind} failed OPEN"
                        ));
                    }
                    if *mut_kind % 6 != 4 && validate_png_bytes(&bad_png).is_ok() {
                        return Err(format!(
                            "step {step_idx}: malformed PNG header/CRC mut_kind={mut_kind} failed OPEN"
                        ));
                    }
                }
            }
            PacksFuzzOp::FuzzSvgSecurity { valid, attack_kind } => {
                if *valid {
                    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" shape-rendering="crispEdges"><rect x="0" y="0" width="16" height="16" fill="#0f172a"/></svg>"##;
                    validate_svg_str(svg)
                        .map_err(|e| format!("step {step_idx} valid svg rejected: {e}"))?;
                } else {
                    let bad = match attack_kind % 6 {
                        0 => r##"<!DOCTYPE svg><svg shape-rendering="crispEdges"></svg>"##,
                        1 => r##"<svg shape-rendering="crispEdges"><foreignObject><div>hi</div></foreignObject></svg>"##,
                        2 => r##"<svg shape-rendering="crispEdges"><image href="https://evil.invalid/x.png"/></svg>"##,
                        3 => "<svg shape-rendering=\"crispEdges\">\0</svg>",
                        4 => r##"<svg shape-rendering="crispEdges"><rect onclick="alert(1)"/></svg>"##,
                        _ => r##"<svg shape-rendering="crispEdges"><image href="&#106;avascript:alert(1)"/></svg>"##,
                    };
                    if validate_svg_str(bad).is_ok() {
                        return Err(format!(
                            "step {step_idx}: adversarial SVG attack_kind={attack_kind} failed OPEN"
                        ));
                    }
                }
            }
            PacksFuzzOp::FuzzAudioPack {
                valid,
                violation_kind,
            } => {
                let _ = fs::remove_dir_all(&audio_dir);
                fs::create_dir_all(&audio_dir).map_err(|e| format!("mkdir audio: {e}"))?;
                let wav = if *valid || *violation_kind % 5 != 0 {
                    make_valid_wav(22_050, 1, 16, 64)
                } else {
                    // Wrong sample rate (48 kHz instead of required 22.05 kHz).
                    make_valid_wav(48_000, 1, 16, 64)
                };
                let opus = if *valid || *violation_kind % 5 != 1 {
                    make_valid_opus_ogg()
                } else {
                    // Corrupt OggS/OpusHead header.
                    b"BAD_OGG_PAYLOAD_NOT_OPUS_HEADER_AT_ALL_0123456789".to_vec()
                };
                let default_enabled = !*valid && *violation_kind % 5 == 2;
                let respect_speak_mute = *valid || *violation_kind % 5 != 3;
                let tones_presets = if !*valid && *violation_kind % 5 == 4 {
                    // Out-of-bounds frequency (999_999 Hz).
                    json!({ "alert": [{ "freq_hz": 999_999, "duration_ms": 50 }] })
                } else {
                    json!({ "alert": [{ "freq_hz": 880, "duration_ms": 60 }] })
                };
                fs::write(audio_dir.join("ping.wav"), &wav).map_err(|e| format!("wav: {e}"))?;
                fs::write(audio_dir.join("rain.ogg"), &opus).map_err(|e| format!("ogg: {e}"))?;
                let tones_bytes =
                    serde_json::to_vec(&tones_presets).map_err(|e| format!("tones: {e}"))?;
                fs::write(audio_dir.join("tones.json"), &tones_bytes)
                    .map_err(|e| format!("write tones: {e}"))?;
                let manifest = json!({
                    "schema": "owo.audio-pack.v1",
                    "id": "fuzz-audio",
                    "name": "Fuzz Audio",
                    "default_enabled": default_enabled,
                    "respect_speak_mute": respect_speak_mute,
                    "sfx": {
                        "ping": {
                            "path": "ping.wav",
                            "sample_rate_hz": 22_050,
                            "channels": 1,
                            "bit_depth": 16,
                            "byte_len": wav.len()
                        }
                    },
                    "ambient": {
                        "rain": {
                            "path": "rain.ogg",
                            "codec": "opus",
                            "byte_len": opus.len()
                        }
                    },
                    "tones": {
                        "path": "tones.json",
                        "byte_len": tones_bytes.len(),
                        "presets": tones_presets
                    }
                });
                fs::write(
                    audio_dir.join("audio.json"),
                    serde_json::to_vec_pretty(&manifest).map_err(|e| format!("audio.json: {e}"))?,
                )
                .map_err(|e| format!("write audio.json: {e}"))?;
                let res = validate_pack(&audio_dir, true);
                if *valid {
                    let _ = res.map_err(|e| format!("step {step_idx} valid audio pack failed: {e}"))?;
                } else if res.is_ok() {
                    return Err(format!(
                        "step {step_idx}: invalid audio pack violation_kind={violation_kind} failed OPEN"
                    ));
                }
            }
            PacksFuzzOp::FuzzCustomPalette { valid, bad_kind } => {
                if *valid {
                    let ok = json!({
                        "bg": "#0f172a",
                        "surface": "#1e293b",
                        "text": "#f8fafc",
                        "muted": "#cbd5e1",
                        "accent": "#38bdf8",
                        "border": "#334155"
                    });
                    validate_custom_palette_value(&ok)
                        .map_err(|e| format!("step {step_idx} valid palette rejected: {e}"))?;
                } else {
                    let bad = match bad_kind % 4 {
                        0 => json!({ "bg": "#111111", "text": "#181818" }), // fails WCAG AA < 4.5:1
                        1 => json!({ "bg": "javascript:alert(1)", "text": "#ffffff" }),
                        2 => json!("not-an-object"),
                        _ => json!({ "bg": "#000000", "text": "#ffffff", "pad": "x".repeat(5_000) }),
                    };
                    if validate_custom_palette_value(&bad).is_ok() {
                        return Err(format!(
                            "step {step_idx}: invalid custom palette bad_kind={bad_kind} failed OPEN"
                        ));
                    }
                }
            }
            PacksFuzzOp::InstallValidGearUpgrade { color_idx } => {
                rev += 1;
                let fill = fills[usize::from(*color_idx % 4)];
                let manifest_text = stage_valid_gear_pack(&src_dir, rev, fill)?;
                let installed = install_pack(&src_dir, &dst_root)
                    .map_err(|e| format!("step {step_idx} install_pack valid: {e}"))?;
                let first_inode = read_dir_inode(&installed.dest_dir)
                    .ok_or_else(|| format!("step {step_idx}: installed dir missing inode"))?;
                if fault_mode == PacksFaultMode::DuplicateInstallEffect {
                    // Deliberate fault: installs a second time into the same destination
                    // (identical final `gear.json` bytes on disk, yet a fresh staging dir swap
                    // replaces the directory inode!).
                    let _ = install_pack(&src_dir, &dst_root);
                }
                let observed_inode = read_dir_inode(&installed.dest_dir)
                    .ok_or_else(|| format!("step {step_idx}: installed dir vanished"))?;
                if observed_inode != first_inode {
                    return Err(format!(
                        "step {step_idx}: duplicate atomic pack swap detected via destination inode change ({first_inode} -> {observed_inode})"
                    ));
                }
                expected_lkg_manifest = Some(manifest_text.clone());
                expected_dest_inode = Some(first_inode);

                // Independent filesystem check: read destination manifest directly & verify 0 leftovers.
                let on_disk = fs::read_to_string(installed.dest_dir.join("gear.json"))
                    .map_err(|e| format!("step {step_idx} read installed gear.json: {e}"))?;
                if on_disk != manifest_text {
                    return Err(format!(
                        "step {step_idx}: installed gear.json content mismatch"
                    ));
                }
                if count_staging_leftovers(&dst_root)? != 0 {
                    return Err(format!(
                        "step {step_idx}: install_pack left staging temp dir behind"
                    ));
                }
            }
            PacksFuzzOp::InstallCorruptGearRejected { variant } => {
                let dest_dir = dst_root.join("fuzz-crown");
                let before_inode = read_dir_inode(&dest_dir);
                stage_corrupt_gear_pack(&src_dir, *variant)?;
                if install_pack(&src_dir, &dst_root).is_ok() {
                    return Err(format!(
                        "step {step_idx}: corrupt gear pack variant={variant} installed OPEN"
                    ));
                }
                if fault_mode == PacksFaultMode::CorruptDestinationOnFailedInstall {
                    let _ = fs::create_dir_all(&dest_dir);
                    let _ = fs::write(dest_dir.join("gear.json"), "CORRUPTED");
                }
                // Independent LKG preservation check on destination directory inode & manifest!
                let after_inode = read_dir_inode(&dest_dir);
                if after_inode != before_inode || after_inode != expected_dest_inode {
                    return Err(format!(
                        "step {step_idx}: rejected install mutated destination directory inode ({before_inode:?} -> {after_inode:?})"
                    ));
                }
                let dest_manifest = dest_dir.join("gear.json");
                match &expected_lkg_manifest {
                    Some(lkg) => {
                        let on_disk = fs::read_to_string(&dest_manifest).map_err(|e| {
                            format!("step {step_idx}: failed install destroyed LKG gear.json: {e}")
                        })?;
                        if &on_disk != lkg {
                            return Err(format!(
                                "step {step_idx}: rejected install corrupted LKG gear.json"
                            ));
                        }
                    }
                    None => {
                        if dest_manifest.exists() {
                            return Err(format!(
                                "step {step_idx}: rejected install created unauthorized destination file"
                            ));
                        }
                    }
                }
                if count_staging_leftovers(&dst_root)? != 0 {
                    return Err(format!(
                        "step {step_idx}: rejected install left staging temp dir behind"
                    ));
                }
            }
        }
    }

    if read_dir_inode(&dst_root.join("fuzz-crown")) != expected_dest_inode {
        return Err("final destination inode diverged from last committed pack install".into());
    }
    Ok(())
}

#[test]
fn layer4_owo_packs_stateful_untrusted_parsers_and_lkg_install_fuzzer() -> TestResult {
    let budget = FuzzBudget::from_env(0x0628_0004_0001, 48, 12, 22);
    let report = run_stateful_fuzzer(
        "owo-packs",
        "png_zlib_svg_wav_opus_palette_and_lkg_install",
        budget,
        6,
        generate_packs_sequence,
        bucket_packs_op,
        |ops| run_packs_sequence(ops, PacksFaultMode::None),
    )
    .map_err(|fail| fail.to_string())?;
    assert!(report.total_ops >= budget.sequences * budget.min_len);
    println!("{}", report.to_json());
    Ok(())
}

#[test]
fn layer4_owo_packs_fault_injected_oracle_catches_lkg_corruption_and_duplicate_install()
-> TestResult {
    let mut rng = SplitMix64::new(0x0628_DEAD_0004);

    // 1. Corrupt install overwriting destination LKG file.
    let mut noisy_lkg = generate_packs_sequence(&mut rng, 10);
    noisy_lkg.push(PacksFuzzOp::InstallCorruptGearRejected { variant: 1 });
    let lkg_err = run_packs_sequence(&noisy_lkg, PacksFaultMode::CorruptDestinationOnFailedInstall)
        .err()
        .ok_or("filesystem oracle MUST catch destination mutation on rejected install")?;
    assert!(
        lkg_err.contains("rejected install"),
        "expected rejected-install LKG diagnostic, got: {lkg_err}"
    );
    let shrunk_lkg = shrink_failing_sequence(&noisy_lkg, |cand| {
        run_packs_sequence(cand, PacksFaultMode::CorruptDestinationOnFailedInstall).is_err()
    });
    assert_eq!(
        shrunk_lkg.len(),
        1,
        "shrinker must reduce 11-op LKG fault to 1 op; got {shrunk_lkg:?}"
    );

    // 2. Duplicate atomic swap detected independently via filesystem directory inode change
    //    even though final `gear.json` bytes on disk are identical!
    let mut noisy_dup = generate_packs_sequence(&mut rng, 10);
    noisy_dup.push(PacksFuzzOp::InstallValidGearUpgrade { color_idx: 0 });
    let dup_err = run_packs_sequence(&noisy_dup, PacksFaultMode::DuplicateInstallEffect)
        .err()
        .ok_or("independent inode oracle MUST catch duplicate atomic install swap")?;
    assert!(
        dup_err.contains("duplicate atomic pack swap detected via destination inode change"),
        "expected inode duplicate-swap diagnostic, got: {dup_err}"
    );
    let shrunk_dup = shrink_failing_sequence(&noisy_dup, |cand| {
        run_packs_sequence(cand, PacksFaultMode::DuplicateInstallEffect).is_err()
    });
    assert_eq!(
        shrunk_dup.len(),
        1,
        "shrinker must reduce 11-op duplicate install fault to 1 op; got {shrunk_dup:?}"
    );
    println!(
        "{}",
        json!({
            "tier": 4,
            "crate": "owo-packs",
            "self_test": "lkg_corruption_and_duplicate_install_caught_and_shrunk",
            "lkg_shrunk_len": shrunk_lkg.len(),
            "dup_shrunk_len": shrunk_dup.len(),
            "status": "verified"
        })
    );
    Ok(())
}
