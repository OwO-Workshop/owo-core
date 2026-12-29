use owo_packs::{
    install_pack, load_pack, parse_manifest_str, png_crc32, validate_pack, validate_png_bytes,
    validate_sprite_png, validate_svg_str, wcag_contrast_ratio, AnimationSpec, ChromeStyle,
    PackError, PackKind, PackManifest, SpriteDescriptor, MAX_DECODED_RGBA_BYTES,
    MIN_DELETE_HOLD_MS, MIN_WCAG_AA_CONTRAST,
};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("owo-packs-test-{prefix}-{pid}-{seq}"));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    let len = data.len() as u32;
    out.extend_from_slice(&len.to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = png_crc32(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn make_minimal_png(width: u32, height: u32, include_iend: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    push_png_chunk(&mut out, b"IHDR", &ihdr);
    // Minimal non-empty IDAT payload for chunk-structure validation.
    push_png_chunk(&mut out, b"IDAT", &[0x78, 0x01, 0x01, 0x00, 0x00, 0xff, 0xff]);
    if include_iend {
        push_png_chunk(&mut out, b"IEND", &[]);
    }
    out
}

/// Minimal valid 16-bit mono 22.05 kHz PCM WAV generator.
fn make_valid_wav(sample_rate: u32, channels: u16, bits_per_sample: u16, pcm_len: usize) -> Vec<u8> {
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample / 8);
    let block_align = channels * (bits_per_sample / 8);
    let data_size = pcm_len as u32;
    let riff_size = 36 + data_size;
    let mut out = Vec::with_capacity(44 + pcm_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());
    out.resize(44 + pcm_len, 0u8);
    out
}

fn make_valid_opus_ogg() -> Vec<u8> {
    // Valid Ogg BOS page header (27 bytes) + 1 lacing byte (19) + 19-byte OpusHead packet.
    let mut out = Vec::with_capacity(47);
    out.extend_from_slice(b"OggS"); // capture_pattern
    out.push(0); // stream_structure_version = 0
    out.push(0x02); // header_type_flag = BOS
    out.extend_from_slice(&[0u8; 20]); // granule, serial, page_seq, crc
    out.push(1); // page_segments = 1
    out.push(19); // lacing value = 19 bytes
    out.extend_from_slice(b"OpusHead");
    out.extend_from_slice(&[1, 1, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
    out
}

fn valid_svg() -> &'static str {
    r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" shape-rendering="crispEdges"><rect x="2" y="2" width="12" height="12" fill="#84cc16"/></svg>"##
}

#[test]
fn validates_all_16_real_buddy_folders_strict_and_runtime() -> TestResult {
    let buddies_dir = repo_root().join("spec/buddies");
    let mut count = 0usize;
    for entry in fs::read_dir(&buddies_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let buddy_dir = entry.path();
        if !buddy_dir.join("buddy.json").exists() {
            continue;
        }
        let strict_res = validate_pack(&buddy_dir, true)?;
        assert_eq!(strict_res.kind, PackKind::Buddy);
        assert_eq!(strict_res.manifest_file, "buddy.json");
        assert!(strict_res.validated_assets >= 1);

        let runtime_res = load_pack(&buddy_dir)?;
        assert_eq!(runtime_res.kind, PackKind::Buddy);
        count += 1;
    }
    assert_eq!(count, 16, "expected all 16 split buddy folders to validate");
    Ok(())
}

#[test]
fn validates_real_pincer_buddy_fields() -> TestResult {
    let pincer_dir = repo_root().join("spec/buddies/pincer");
    let validated = validate_pack(&pincer_dir, true)?;
    assert_eq!(validated.kind, PackKind::Buddy);
    match validated.manifest {
        PackManifest::Buddy(buddy) => {
            assert_eq!(buddy.id, "pincer");
            assert_eq!(buddy.label, "Pincer");
            assert_eq!(buddy.sprite.frame_w, 64);
            assert_eq!(buddy.sprite.frame_h, 64);
            assert_eq!(buddy.sprite.animations.len(), 4);
        }
        other => return Err(format!("expected Buddy manifest, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn validates_all_v2_schema_valid_pack_fixtures() -> TestResult {
    let valid_dir = repo_root().join("spec/schemas/v2/fixtures/valid");
    let fixtures = [
        ("sprite-pincer.json", PackKind::Sprite),
        ("biome-pack-boring.json", PackKind::Biome),
        ("biome-pack-living.json", PackKind::Biome),
        ("biome-pack-minimal.json", PackKind::Biome),
        ("buddy-personality-pincer.json", PackKind::Buddy),
        ("gear-pack-crown.json", PackKind::Gear),
        ("gear-pack-custom-slug.json", PackKind::Gear),
        ("prop-pack-temple-brazier.json", PackKind::Prop),
        ("audio-pack-temple.json", PackKind::Audio),
        ("skin-pack-clean-studio.json", PackKind::Skin),
        ("skin-pack-temple-frame.json", PackKind::Skin),
    ];
    for (filename, expected_kind) in fixtures {
        let content = fs::read_to_string(valid_dir.join(filename))?;
        let manifest = parse_manifest_str(&content, true)?;
        assert_eq!(
            manifest.kind(),
            expected_kind,
            "fixture {filename} kind mismatch"
        );
    }
    Ok(())
}

#[test]
fn rejects_all_v2_schema_invalid_pack_fixtures() -> TestResult {
    let invalid_dir = repo_root().join("spec/schemas/v2/fixtures/invalid");
    type ErrorPred = fn(&PackError) -> bool;
    let cases: [(&str, ErrorPred); 15] = [
        ("audio-pack-opus-over-512kib.json", |e| {
            matches!(e, PackError::AudioCapViolation { .. })
        }),
        ("audio-pack-tones-over-2kib.json", |e| {
            matches!(e, PackError::AudioCapViolation { .. })
        }),
        ("audio-pack-wav-over-128kib.json", |e| {
            matches!(e, PackError::AudioCapViolation { .. })
        }),
        ("biome-pack-contradictory-chrome-style.json", |e| {
            matches!(e, PackError::SchemaViolation { .. })
        }),
        ("biome-pack-hold-ms-below-floor.json", |e| {
            matches!(e, PackError::DeleteHoldTooShort { hold_ms: 400, .. })
        }),
        ("biome-pack-missing-palette.json", |e| {
            matches!(e, PackError::InvalidJson { .. } | PackError::SchemaViolation { .. })
        }),
        ("biome-pack-pixel-nonzero-radius.json", |e| {
            matches!(e, PackError::SchemaViolation { .. })
        }),
        ("buddy-personality-cross-buddy-sheet.json", |e| {
            matches!(e, PackError::PathTraversal { .. })
        }),
        ("buddy-personality-voice-prompt-too-long.json", |e| {
            matches!(e, PackError::SchemaViolation { .. })
        }),
        ("gear-pack-bad-slug.json", |e| {
            matches!(e, PackError::SchemaViolation { .. })
        }),
        ("gear-pack-both-static-and-sprite.json", |e| {
            matches!(e, PackError::SchemaViolation { .. })
        }),
        ("prop-pack-script-injection.json", |e| {
            matches!(e, PackError::UnknownField { .. })
        }),
        ("prop-pack-too-many-states.json", |e| {
            matches!(e, PackError::FsmCapViolation { .. })
        }),
        ("sprite-bob-out-of-bounds.json", |e| {
            matches!(e, PackError::SchemaViolation { .. })
        }),
        ("sprite-path-traversal.json", |e| {
            matches!(e, PackError::PathTraversal { .. })
        }),
    ];
    for (filename, check) in cases {
        let content = fs::read_to_string(invalid_dir.join(filename))?;
        let err = match parse_manifest_str(&content, true) {
            Ok(m) => {
                return Err(format!("invalid fixture {filename} unexpectedly passed: {m:?}").into())
            }
            Err(e) => e,
        };
        assert!(
            check(&err),
            "invalid fixture {filename} returned unexpected error: {err:?}"
        );
    }
    Ok(())
}

#[test]
fn runtime_loader_is_forward_tolerant_while_strict_rejects_unknown_keys() -> TestResult {
    let tmp = TempDir::new("fwd-tol")?;
    let json = r##"{
        "schema": "owo.biome-pack.v1",
        "id": "future-biome",
        "name": "Future Biome",
        "mode": "boring",
        "future_v3_flag": true,
        "palette": {
            "bg": "#0f172a",
            "surface": "#1e293b",
            "chrome": "#0b1120",
            "border": "#334155",
            "accent": "#38bdf8",
            "glow": "rgba(56, 189, 248, 0.30)",
            "text": "#f1f5f9",
            "muted": "#94a3b8",
            "future_swatch": "#ffffff"
        }
    }"##;
    fs::write(tmp.path().join("biome.json"), json)?;

    let loaded = load_pack(tmp.path())?;
    match loaded.manifest {
        PackManifest::Biome(b) => {
            assert!(b.extra.contains_key("future_v3_flag"));
            assert!(b.palette.extra.contains_key("future_swatch"));
        }
        other => return Err(format!("expected Biome, got {other:?}").into()),
    }

    let strict_err = validate_pack(tmp.path(), true).err();
    assert!(
        matches!(strict_err, Some(PackError::UnknownField { .. })),
        "expected UnknownField in strict mode, got {strict_err:?}"
    );
    Ok(())
}

#[test]
fn runtime_loader_still_rejects_remote_urls_inside_unknown_keys() -> TestResult {
    let tmp = TempDir::new("remote-url")?;
    let json = r##"{
        "schema": "owo.biome-pack.v1",
        "id": "evil-biome",
        "name": "Evil Biome",
        "mode": "boring",
        "tracking_pixel": "https://evil.example/pixel.png",
        "palette": {
            "bg": "#0f172a",
            "surface": "#1e293b",
            "chrome": "#0b1120",
            "border": "#334155",
            "accent": "#38bdf8",
            "glow": "rgba(56, 189, 248, 0.30)",
            "text": "#f1f5f9",
            "muted": "#94a3b8"
        }
    }"##;
    fs::write(tmp.path().join("biome.json"), json)?;
    let err = load_pack(tmp.path()).err();
    assert!(
        matches!(err, Some(PackError::RemoteUrlForbidden { .. })),
        "expected RemoteUrlForbidden, got {err:?}"
    );
    Ok(())
}

#[test]
fn rejects_symlink_escapes_in_asset_subdir_root_and_unreferenced_files() -> TestResult {
    let outside = TempDir::new("symlink-outside")?;
    let outside_png = outside.path().join("outside.png");
    fs::write(&outside_png, make_minimal_png(64, 64, true))?;

    // 1. Asset symlink escape
    let pack1 = TempDir::new("symlink-asset")?;
    fs::write(
        pack1.path().join("sprite.json"),
        r#"{
            "schema": "owo.sprite.v1",
            "sheet_path": "sheet.png",
            "frame_w": 64,
            "frame_h": 64,
            "animations": { "idle": { "row": 0, "frames": 1, "fps": 4.0 } }
        }"#,
    )?;
    symlink(&outside_png, pack1.path().join("sheet.png"))?;
    let err1 = validate_pack(pack1.path(), true).err();
    assert!(
        matches!(err1, Some(PackError::SymlinkForbidden { .. })),
        "expected SymlinkForbidden for symlinked sheet.png, got {err1:?}"
    );

    // 2. Pack root itself is a symlink
    let real_pack = TempDir::new("symlink-real-root")?;
    fs::write(real_pack.path().join("sheet.png"), make_minimal_png(64, 64, true))?;
    fs::write(
        real_pack.path().join("sprite.json"),
        r#"{
            "schema": "owo.sprite.v1",
            "sheet_path": "sheet.png",
            "frame_w": 64,
            "frame_h": 64,
            "animations": { "idle": { "row": 0, "frames": 1, "fps": 4.0 } }
        }"#,
    )?;
    let link_parent = TempDir::new("symlink-link-parent")?;
    let linked_root = link_parent.path().join("linked-pack");
    symlink(real_pack.path(), &linked_root)?;
    let err2 = validate_pack(&linked_root, true).err();
    assert!(
        matches!(err2, Some(PackError::SymlinkForbidden { .. })),
        "expected SymlinkForbidden for symlinked pack root, got {err2:?}"
    );

    // 2b. Symlinked pack root with trailing slash (macOS O_NOFOLLOW bypass guard)
    let linked_root_slash = PathBuf::from(format!("{}/", linked_root.display()));
    let err2b = validate_pack(&linked_root_slash, true).err();
    assert!(
        matches!(err2b, Some(PackError::SymlinkForbidden { .. })),
        "expected SymlinkForbidden for trailing-slash symlink root, got {err2b:?}"
    );

    // 3. Unreferenced symlink hiding inside pack dir
    let pack3 = TempDir::new("symlink-unreferenced")?;
    fs::write(pack3.path().join("sheet.png"), make_minimal_png(64, 64, true))?;
    fs::write(
        pack3.path().join("sprite.json"),
        r#"{
            "schema": "owo.sprite.v1",
            "sheet_path": "sheet.png",
            "frame_w": 64,
            "frame_h": 64,
            "animations": { "idle": { "row": 0, "frames": 1, "fps": 4.0 } }
        }"#,
    )?;
    symlink(&outside_png, pack3.path().join("sneaky-link"))?;
    let err3 = validate_pack(pack3.path(), true).err();
    assert!(
        matches!(err3, Some(PackError::SymlinkForbidden { .. })),
        "expected SymlinkForbidden for unreferenced symlink, got {err3:?}"
    );

    // 4. Symlinked subdirectory inside pack
    let pack4 = TempDir::new("symlink-subdir")?;
    symlink(outside.path(), pack4.path().join("icons"))?;
    fs::write(
        pack4.path().join("gear.json"),
        r#"{
            "schema": "owo.gear-pack.v1",
            "id": "link-hat",
            "label": "Link Hat",
            "slot": "hat",
            "static_path": "icons/outside.png"
        }"#,
    )?;
    let err4 = validate_pack(pack4.path(), true).err();
    assert!(
        matches!(err4, Some(PackError::SymlinkForbidden { .. })),
        "expected SymlinkForbidden for symlinked subdir, got {err4:?}"
    );
    Ok(())
}

#[test]
fn svg_security_rules_enforce_crisp_edges_and_reject_active_content() -> TestResult {
    validate_svg_str(valid_svg())?;

    let missing_crisp = r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16"/></svg>"#;
    assert!(matches!(
        validate_svg_str(missing_crisp),
        Err(PackError::SvgMissingCrispEdges { .. })
    ));

    let xxe = r#"<!DOCTYPE svg [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><svg shape-rendering="crispEdges">&xxe;</svg>"#;
    assert!(matches!(
        validate_svg_str(xxe),
        Err(PackError::SvgSecurityViolation { .. })
    ));

    let foreign = r#"<svg xmlns="http://www.w3.org/2000/svg" shape-rendering="crispEdges"><foreignObject><div>hi</div></foreignObject></svg>"#;
    assert!(matches!(
        validate_svg_str(foreign),
        Err(PackError::SvgSecurityViolation { .. })
    ));

    let script = r#"<svg xmlns="http://www.w3.org/2000/svg" shape-rendering="crispEdges"><script>alert(1)</script></svg>"#;
    assert!(matches!(
        validate_svg_str(script),
        Err(PackError::SvgSecurityViolation { .. })
    ));

    let event_attr = r#"<svg xmlns="http://www.w3.org/2000/svg" shape-rendering="crispEdges" onLoad="alert(1)"><rect width="4" height="4"/></svg>"#;
    assert!(matches!(
        validate_svg_str(event_attr),
        Err(PackError::SvgSecurityViolation { .. })
    ));

    let audio_tag = r#"<svg xmlns="http://www.w3.org/2000/svg" shape-rendering="crispEdges"><audio src="a.wav"/></svg>"#;
    assert!(matches!(
        validate_svg_str(audio_tag),
        Err(PackError::SvgSecurityViolation { .. })
    ));

    let remote_href = r#"<svg xmlns="http://www.w3.org/2000/svg" shape-rendering="crispEdges"><image href="https://evil.example/x.png"/></svg>"#;
    assert!(matches!(
        validate_svg_str(remote_href),
        Err(PackError::RemoteUrlForbidden { .. })
    ));

    // Step 4 review regression guards: stray '/' DoS, PIs, <style>, SMIL, entities, tab-obfuscation, data:, svg:on*, wrapped root
    let stray_slash_dos = r#"<svg/onload="alert(1)" shape-rendering="crispEdges"/>"#;
    assert!(matches!(
        validate_svg_str(stray_slash_dos),
        Err(PackError::SvgSecurityViolation { .. })
    ));
    let space_slash_dos =
        r#"<svg xmlns="http://www.w3.org/2000/svg" shape-rendering="crispEdges"><rect x="1" / ></svg>"#;
    assert!(matches!(
        validate_svg_str(space_slash_dos),
        Err(PackError::SvgSecurityViolation { .. })
    ));
    let xml_stylesheet = r#"<?xml-stylesheet type="text/xsl" href="//evil.example/x.xsl"?><svg shape-rendering="crispEdges"/>"#;
    assert!(matches!(
        validate_svg_str(xml_stylesheet),
        Err(PackError::SvgSecurityViolation { .. })
    ));
    let style_import = r#"<svg shape-rendering="crispEdges"><style>@import url("//evil.example/a.css");</style></svg>"#;
    assert!(matches!(
        validate_svg_str(style_import),
        Err(PackError::SvgSecurityViolation { .. })
    ));
    let entity_url =
        r#"<svg shape-rendering="crispEdges"><image href="&#x68;ttps://evil.example/x.png"/></svg>"#;
    assert!(matches!(
        validate_svg_str(entity_url),
        Err(PackError::SvgSecurityViolation { .. })
    ));
    let tab_scheme =
        "<svg shape-rendering=\"crispEdges\"><image href=\"ht\ttps://evil.example/x.png\"/></svg>";
    assert!(matches!(
        validate_svg_str(tab_scheme),
        Err(PackError::RemoteUrlForbidden { .. })
    ));
    let data_svg =
        r#"<svg shape-rendering="crispEdges"><image href="data:image/svg+xml;base64,PHN2Zz4="/></svg>"#;
    assert!(matches!(
        validate_svg_str(data_svg),
        Err(PackError::RemoteUrlForbidden { .. })
    ));
    let ns_onload =
        r#"<svg xmlns="http://www.w3.org/2000/svg" shape-rendering="crispEdges" svg:onload="alert(1)"/>"#;
    assert!(matches!(
        validate_svg_str(ns_onload),
        Err(PackError::SvgSecurityViolation { .. })
    ));
    let wrapped_root = r#"<html><svg shape-rendering="crispEdges"/></html>"#;
    assert!(matches!(
        validate_svg_str(wrapped_root),
        Err(PackError::SvgSecurityViolation { .. })
    ));
    let smil_set = r#"<svg shape-rendering="crispEdges"><set attributeName="href" to="x"/></svg>"#;
    assert!(matches!(
        validate_svg_str(smil_set),
        Err(PackError::SvgSecurityViolation { .. })
    ));
    // Local fragment `url(#grad)` is allowed; protocol-relative `url(//evil.example/x)` is rejected.
    let local_grad = r##"<svg xmlns="http://www.w3.org/2000/svg" shape-rendering="crispEdges"><defs><linearGradient id="g"/></defs><rect fill="url(#g)" width="4" height="4"/></svg>"##;
    validate_svg_str(local_grad)?;
    let remote_css_url = r#"<svg xmlns="http://www.w3.org/2000/svg" shape-rendering="crispEdges"><rect style="fill:url(//evil.example/x)" width="4" height="4"/></svg>"#;
    assert!(matches!(
        validate_svg_str(remote_css_url),
        Err(PackError::RemoteUrlForbidden { .. })
    ));
    Ok(())
}

#[test]
fn png_validation_checks_iend_crc_rgba_cap_and_grid_math() -> TestResult {
    // Boundary: 2048 x 2048 x 4 = exactly 16 MiB -> PASS
    let exact_cap = make_minimal_png(2048, 2048, true);
    let info = validate_png_bytes(&exact_cap)?;
    assert_eq!(info.decoded_rgba_bytes, MAX_DECODED_RGBA_BYTES);

    // Boundary + 1: 2049 x 2048 x 4 > 16 MiB -> FAIL
    let over_cap = make_minimal_png(2049, 2048, true);
    assert!(matches!(
        validate_png_bytes(&over_cap),
        Err(PackError::PngDecodedRgbaExceeded { .. })
    ));

    // Missing IEND -> FAIL
    let truncated = make_minimal_png(64, 64, false);
    assert!(matches!(
        validate_png_bytes(&truncated),
        Err(PackError::PngInvalid { .. })
    ));

    // Corrupted CRC -> FAIL
    let mut bad_crc = make_minimal_png(64, 64, true);
    if let Some(last) = bad_crc.last_mut() {
        *last ^= 0xff;
    }
    assert!(matches!(
        validate_png_bytes(&bad_crc),
        Err(PackError::PngInvalid { .. })
    ));

    // Grid math: 128 x 64 with frame 64x64, row 0, frames 2 -> PASS
    let mut anims = BTreeMap::new();
    anims.insert(
        "idle".to_owned(),
        AnimationSpec {
            row: 0,
            frames: 2,
            fps: 4.0,
            loop_anim: true,
            fallback: None,
            luma_scale: None,
            bob: None,
            extra: BTreeMap::new(),
        },
    );
    let sprite = SpriteDescriptor {
        schema: Some("owo.sprite.v1".to_owned()),
        sheet_path: "sheet.png".to_owned(),
        frame_w: 64,
        frame_h: 64,
        silhouette_tint: false,
        sockets: BTreeMap::new(),
        animations: anims,
        extra: BTreeMap::new(),
    };
    validate_sprite_png(&make_minimal_png(128, 64, true), &sprite)?;

    // Non-integer grid width (130 % 64 != 0) -> FAIL
    assert!(matches!(
        validate_sprite_png(&make_minimal_png(130, 64, true), &sprite),
        Err(PackError::PngGridMismatch { .. })
    ));

    // Animation frames > cols (sheet 64x64 has 1 col, anim needs 2) -> FAIL
    assert!(matches!(
        validate_sprite_png(&make_minimal_png(64, 64, true), &sprite),
        Err(PackError::PngGridMismatch { .. })
    ));
    Ok(())
}

#[test]
fn wcag_contrast_enforces_4_5_ratio_on_both_sides_of_boundary() -> TestResult {
    let black_on_white = wcag_contrast_ratio("#000000", "#ffffff")?;
    assert!((black_on_white - 21.0).abs() < 0.01);

    let pass_boundary = wcag_contrast_ratio("#757575", "#ffffff")?;
    assert!(pass_boundary >= MIN_WCAG_AA_CONTRAST);

    let fail_boundary = wcag_contrast_ratio("#777777", "#ffffff")?;
    assert!(fail_boundary < MIN_WCAG_AA_CONTRAST);

    let low_contrast_biome = r##"{
        "schema": "owo.biome-pack.v1",
        "id": "washed-out",
        "name": "Washed Out",
        "mode": "boring",
        "palette": {
            "bg": "#0f172a",
            "surface": "#666666",
            "chrome": "#0b1120",
            "border": "#334155",
            "accent": "#38bdf8",
            "glow": "rgba(56, 189, 248, 0.30)",
            "text": "#777777",
            "muted": "#94a3b8"
        }
    }"##;
    let err = parse_manifest_str(low_contrast_biome, true).err();
    assert!(
        matches!(err, Some(PackError::LowContrast { .. })),
        "expected LowContrast on text/surface, got {err:?}"
    );
    Ok(())
}

#[test]
fn delete_hold_ms_boundary_800_passes_and_799_fails() -> TestResult {
    let make_biome = |hold_ms: u64| {
        format!(
            r##"{{
            "schema": "owo.biome-pack.v1",
            "id": "hold-check",
            "name": "Hold Check",
            "mode": "pixel",
            "palette": {{
                "bg": "#0b1215",
                "surface": "#132026",
                "chrome": "#080e11",
                "border": "#2a444e",
                "accent": "#84cc16",
                "glow": "rgba(132, 204, 22, 0.38)",
                "text": "#ecfdf5",
                "muted": "#7da0a8"
            }},
            "delete_fx": {{ "preset": "fade", "hold_ms": {hold_ms} }}
        }}"##
        )
    };
    parse_manifest_str(&make_biome(MIN_DELETE_HOLD_MS), true)?;
    let err = parse_manifest_str(&make_biome(MIN_DELETE_HOLD_MS - 1), true).err();
    assert_eq!(
        err,
        Some(PackError::DeleteHoldTooShort {
            hold_ms: 799,
            min_ms: 800
        })
    );
    Ok(())
}

#[test]
fn validates_full_biome_pack_with_svg_png_prop_fsm_and_audio_assets() -> TestResult {
    let tmp = TempDir::new("full-biome")?;
    fs::create_dir_all(tmp.path().join("icons"))?;
    fs::create_dir_all(tmp.path().join("rooms/props"))?;
    fs::create_dir_all(tmp.path().join("sfx"))?;
    fs::create_dir_all(tmp.path().join("ambient"))?;

    fs::write(tmp.path().join("icons/lamp.svg"), valid_svg())?;
    fs::write(
        tmp.path().join("icons/term.png"),
        make_minimal_png(32, 16, true),
    )?;
    fs::write(
        tmp.path().join("rooms/props/lantern.png"),
        make_minimal_png(48, 24, true),
    )?;
    fs::write(
        tmp.path().join("rooms/props/lantern.json"),
        r#"{
            "schema": "owo.prop-pack.v1",
            "id": "moss-lantern",
            "name": "Moss Lantern",
            "initial_state": "glow",
            "max_transitions_per_sec": 4,
            "sprite": {
                "schema": "owo.sprite.v1",
                "sheet_path": "rooms/props/lantern.png",
                "frame_w": 24,
                "frame_h": 24,
                "animations": {
                    "glow": { "row": 0, "frames": 2, "fps": 2.0 }
                }
            },
            "states": {
                "glow": { "animation": "glow", "quip": "soft moss light" }
            },
            "triggers": [
                { "from": "glow", "event": "tap", "to": "glow", "cooldown_ms": 200 }
            ]
        }"#,
    )?;

    let wav = make_valid_wav(22_050, 1, 16, 100);
    fs::write(tmp.path().join("sfx/chime.wav"), &wav)?;
    let ogg = make_valid_opus_ogg();
    fs::write(tmp.path().join("ambient/breeze.ogg"), &ogg)?;
    let tones = br#"{"chime":[{"freq_hz":440,"duration_ms":60}]}"#;
    fs::write(tmp.path().join("tones.json"), tones)?;

    let audio_json = format!(
        r#"{{
        "schema": "owo.audio-pack.v1",
        "id": "moss-audio",
        "name": "Moss Audio",
        "default_enabled": false,
        "respect_speak_mute": true,
        "sfx": {{
            "chime": {{
                "path": "sfx/chime.wav",
                "byte_len": {},
                "sample_rate_hz": 22050,
                "channels": 1,
                "bit_depth": 16
            }}
        }},
        "ambient": {{
            "breeze": {{
                "path": "ambient/breeze.ogg",
                "codec": "opus",
                "byte_len": {}
            }}
        }},
        "tones": {{
            "path": "tones.json",
            "byte_len": {}
        }}
    }}"#,
        wav.len(),
        ogg.len(),
        tones.len()
    );
    fs::write(tmp.path().join("audio.json"), audio_json)?;

    fs::write(
        tmp.path().join("biome.json"),
        r##"{
            "schema": "owo.biome-pack.v1",
            "id": "moss-full",
            "name": "Moss Full",
            "mode": "pixel",
            "palette": {
                "bg": "#0b1215",
                "surface": "#132026",
                "chrome": "#080e11",
                "border": "#2a444e",
                "accent": "#84cc16",
                "glow": "rgba(132, 204, 22, 0.38)",
                "text": "#ecfdf5",
                "muted": "#7da0a8"
            },
            "frame_style": { "border_width": 2, "border_radius": 0 },
            "icons": {
                "status_lamp": "icons/lamp.svg",
                "terminal": {
                    "schema": "owo.sprite.v1",
                    "sheet_path": "icons/term.png",
                    "frame_w": 16,
                    "frame_h": 16,
                    "animations": { "idle": { "row": 0, "frames": 2, "fps": 2.0 } }
                }
            },
            "rooms": {
                "props": ["rooms/props/lantern.json"]
            },
            "delete_fx": { "preset": "dissolve", "hold_ms": 1200 },
            "audio": "audio.json"
        }"##,
    )?;

    let validated = validate_pack(tmp.path(), true)?;
    assert_eq!(validated.kind, PackKind::Biome);
    assert!(validated.validated_assets >= 6);
    Ok(())
}

#[test]
fn audio_and_fsm_asset_caps_fail_closed() -> TestResult {
    // Bad WAV sample rate on disk
    let tmp = TempDir::new("bad-wav")?;
    fs::create_dir_all(tmp.path().join("sfx"))?;
    let bad_wav = make_valid_wav(44_100, 1, 16, 64);
    fs::write(tmp.path().join("sfx/bad.wav"), &bad_wav)?;
    fs::write(
        tmp.path().join("audio.json"),
        format!(
            r#"{{
            "schema": "owo.audio-pack.v1",
            "id": "bad-audio",
            "name": "Bad Audio",
            "sfx": {{
                "bad": {{
                    "path": "sfx/bad.wav",
                    "byte_len": {},
                    "sample_rate_hz": 22050,
                    "channels": 1,
                    "bit_depth": 16
                }}
            }}
        }}"#,
            bad_wav.len()
        ),
    )?;
    let err = validate_pack(tmp.path(), true).err();
    assert!(
        matches!(err, Some(PackError::AudioAssetInvalid { .. })),
        "expected AudioAssetInvalid for 44.1kHz WAV header, got {err:?}"
    );

    // Prop FSM with dangling trigger target
    let bad_fsm = r#"{
        "schema": "owo.prop-pack.v1",
        "id": "bad-fsm",
        "name": "Bad FSM",
        "initial_state": "idle",
        "sprite": {
            "sheet_path": "prop.png",
            "frame_w": 16,
            "frame_h": 16,
            "animations": { "idle": { "row": 0, "frames": 1, "fps": 2.0 } }
        },
        "states": {
            "idle": { "animation": "idle" }
        },
        "triggers": [
            { "from": "idle", "event": "tap", "to": "nonexistent" }
        ]
    }"#;
    let fsm_err = parse_manifest_str(bad_fsm, true).err();
    assert!(
        matches!(fsm_err, Some(PackError::FsmReferenceInvalid { .. })),
        "expected FsmReferenceInvalid, got {fsm_err:?}"
    );
    Ok(())
}

#[test]
fn atomic_install_pack_succeeds_and_cleans_up_on_failure() -> TestResult {
    let dst_root = TempDir::new("install-dst")?;
    let pincer_src = repo_root().join("spec/buddies/pincer");

    let installed = install_pack(&pincer_src, dst_root.path())?;
    assert_eq!(installed.dest_dir, dst_root.path().join("pincer"));
    assert!(installed.dest_dir.join("buddy.json").is_file());
    assert!(installed.dest_dir.join("sheet.png").is_file());

    // Verify 0700 directory mode and 0600 file mode
    let dir_mode = fs::metadata(&installed.dest_dir)?.permissions().mode() & 0o777;
    let file_mode = fs::metadata(installed.dest_dir.join("buddy.json"))?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(file_mode, 0o600);

    // Verify zero leftover staging directories
    let entries: Vec<String> = fs::read_dir(dst_root.path())?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["pincer".to_owned()]);

    // Negative install: bad pack must fail closed and leave ZERO partial/staging state
    let bad_src = TempDir::new("install-bad-src")?;
    fs::write(
        bad_src.path().join("biome.json"),
        r##"{
            "schema": "owo.biome-pack.v1",
            "id": "bad-install",
            "name": "Bad Install",
            "mode": "pixel",
            "palette": {
                "bg": "#0b1215",
                "surface": "#132026",
                "chrome": "#080e11",
                "border": "#2a444e",
                "accent": "#84cc16",
                "glow": "rgba(132, 204, 22, 0.38)",
                "text": "#ecfdf5",
                "muted": "#7da0a8"
            },
            "delete_fx": { "preset": "fast", "hold_ms": 200 }
        }"##,
    )?;
    let err = install_pack(bad_src.path(), dst_root.path()).err();
    assert!(
        matches!(err, Some(PackError::DeleteHoldTooShort { hold_ms: 200, .. })),
        "expected DeleteHoldTooShort on bad install, got {err:?}"
    );
    assert!(!dst_root.path().join("bad-install").exists());

    // Confirm still zero leftover staging dirs and original pincer intact
    let entries_after: Vec<String> = fs::read_dir(dst_root.path())?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries_after, vec!["pincer".to_owned()]);

    // Upgrade existing pack with a modified valid copy, then verify failed upgrade preserves it
    let upgraded_src = TempDir::new("install-upgrade")?;
    let orig_json = fs::read_to_string(pincer_src.join("buddy.json"))?;
    let updated_json = orig_json.replace("\"Pincer\"", "\"Pincer v2\"");
    fs::write(upgraded_src.path().join("buddy.json"), updated_json)?;
    fs::copy(
        pincer_src.join("sheet.png"),
        upgraded_src.path().join("sheet.png"),
    )?;
    let upgraded = install_pack(upgraded_src.path(), dst_root.path())?;
    match upgraded.validated.manifest {
        PackManifest::Buddy(b) => assert_eq!(b.label, "Pincer v2"),
        other => return Err(format!("expected upgraded Buddy, got {other:?}").into()),
    }

    // Failed upgrade with same id ("pincer") must preserve "Pincer v2" untouched
    let broken_upgrade = TempDir::new("install-broken-upgrade")?;
    let broken_json = orig_json.replace("\"sheet.png\"", "\"../other/sheet.png\"");
    fs::write(broken_upgrade.path().join("buddy.json"), broken_json)?;
    let broken_err = install_pack(broken_upgrade.path(), dst_root.path()).err();
    assert!(matches!(broken_err, Some(PackError::PathTraversal { .. })));

    let preserved = validate_pack(&dst_root.path().join("pincer"), true)?;
    match preserved.manifest {
        PackManifest::Buddy(b) => assert_eq!(b.label, "Pincer v2"),
        other => return Err(format!("expected preserved Buddy, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn validates_gear_packs_and_rejects_external_delete_fx_below_floor_and_ambiguous_manifests(
) -> TestResult {
    // Valid static SVG gear pack
    let gear_dir = TempDir::new("gear-svg")?;
    fs::write(gear_dir.path().join("monocle.svg"), valid_svg())?;
    fs::write(
        gear_dir.path().join("gear.json"),
        r#"{
            "schema": "owo.gear-pack.v1",
            "id": "pixel-monocle",
            "label": "Pixel Monocle",
            "slot": "eyes",
            "static_path": "monocle.svg"
        }"#,
    )?;
    let gear = validate_pack(gear_dir.path(), true)?;
    assert_eq!(gear.kind, PackKind::Gear);
    assert_eq!(gear.validated_assets, 1);

    // External delete_fx.json below 800ms floor fails closed
    let bad_dfx = TempDir::new("bad-ext-dfx")?;
    fs::write(bad_dfx.path().join("delete_fx.json"), r#"{"hold_ms": 500}"#)?;
    fs::write(
        bad_dfx.path().join("biome.json"),
        r##"{
            "schema": "owo.biome-pack.v1",
            "id": "ext-dfx",
            "name": "Ext Dfx",
            "mode": "boring",
            "palette": {
                "bg": "#0f172a",
                "surface": "#1e293b",
                "chrome": "#0b1120",
                "border": "#334155",
                "accent": "#38bdf8",
                "glow": "rgba(56, 189, 248, 0.30)",
                "text": "#f1f5f9",
                "muted": "#94a3b8"
            },
            "delete_fx": "delete_fx.json"
        }"##,
    )?;
    assert_eq!(
        validate_pack(bad_dfx.path(), true).err(),
        Some(PackError::DeleteHoldTooShort {
            hold_ms: 500,
            min_ms: 800
        })
    );

    // Trailing bytes after PNG IEND fail closed
    let mut trailing = make_minimal_png(32, 32, true);
    trailing.push(0x00);
    assert!(matches!(
        validate_png_bytes(&trailing),
        Err(PackError::PngInvalid { .. })
    ));

    // Ambiguous root manifests (both biome.json and gear.json) fail closed
    let ambig = TempDir::new("ambig")?;
    fs::write(ambig.path().join("biome.json"), "{}")?;
    fs::write(ambig.path().join("gear.json"), "{}")?;
    assert!(matches!(
        validate_pack(ambig.path(), true).err(),
        Some(PackError::AmbiguousManifest { .. })
    ));

    // Translucent palette.bg cannot bypass WCAG AA contrast
    let translucent_bg = r##"{
        "schema": "owo.biome-pack.v1",
        "id": "clear-bg",
        "name": "Clear Bg",
        "mode": "boring",
        "palette": {
            "bg": "rgba(0, 0, 0, 0.0)",
            "surface": "#1e293b",
            "chrome": "#0b1120",
            "border": "#334155",
            "accent": "#38bdf8",
            "glow": "rgba(56, 189, 248, 0.30)",
            "text": "#ffffff",
            "muted": "#94a3b8"
        }
    }"##;
    assert!(matches!(
        parse_manifest_str(translucent_bg, true).err(),
        Some(PackError::LowContrast { .. })
    ));

    // Strict CSS color grammar rejects exponent/plus alpha and outer whitespace
    assert!(matches!(
        wcag_contrast_ratio(" #ffffff ", "#000000"),
        Err(PackError::InvalidColor { .. })
    ));
    assert!(matches!(
        wcag_contrast_ratio("rgba(255, 255, 255, +0.5)", "#000000"),
        Err(PackError::InvalidColor { .. })
    ));
    assert!(matches!(
        wcag_contrast_ratio("rgba(255, 255, 255, 1e-1)", "#000000"),
        Err(PackError::InvalidColor { .. })
    ));

    // Explicit JSON null on const/security fields fails closed even in runtime mode
    let null_audio = r#"{
        "schema": "owo.audio-pack.v1",
        "id": "null-audio",
        "name": "Null Audio",
        "default_enabled": null,
        "tones": { "path": "tones.json", "byte_len": 16 }
    }"#;
    assert!(matches!(
        parse_manifest_str(null_audio, false).err(),
        Some(PackError::SchemaViolation { .. })
    ));

    // Remote URL inside JSON object key & data: URI inside extra fail closed
    let url_in_key = r##"{
        "schema": "owo.biome-pack.v1",
        "id": "key-url",
        "name": "Key Url",
        "mode": "boring",
        "https://evil.example/k": true,
        "palette": {
            "bg": "#0f172a",
            "surface": "#1e293b",
            "chrome": "#0b1120",
            "border": "#334155",
            "accent": "#38bdf8",
            "glow": "rgba(56, 189, 248, 0.30)",
            "text": "#f1f5f9",
            "muted": "#94a3b8"
        }
    }"##;
    assert!(matches!(
        parse_manifest_str(url_in_key, false).err(),
        Some(PackError::RemoteUrlForbidden { .. })
    ));

    // External .json sprite slot in a biome MUST validate its PNG grid math
    let ext_sprite = TempDir::new("ext-sprite-slot")?;
    fs::create_dir_all(ext_sprite.path().join("icons"))?;
    fs::write(
        ext_sprite.path().join("icons/term.png"),
        make_minimal_png(30, 16, true), // 30 % 16 != 0 -> grid mismatch!
    )?;
    fs::write(
        ext_sprite.path().join("icons/term.json"),
        r#"{
            "schema": "owo.sprite.v1",
            "sheet_path": "icons/term.png",
            "frame_w": 16,
            "frame_h": 16,
            "animations": { "idle": { "row": 0, "frames": 2, "fps": 2.0 } }
        }"#,
    )?;
    fs::write(
        ext_sprite.path().join("biome.json"),
        r##"{
            "schema": "owo.biome-pack.v1",
            "id": "ext-sprite",
            "name": "Ext Sprite",
            "mode": "pixel",
            "palette": {
                "bg": "#0b1215",
                "surface": "#132026",
                "chrome": "#080e11",
                "border": "#2a444e",
                "accent": "#84cc16",
                "glow": "rgba(132, 204, 22, 0.38)",
                "text": "#ecfdf5",
                "muted": "#7da0a8"
            },
            "icons": { "terminal": "icons/term.json" }
        }"##,
    )?;
    assert!(matches!(
        validate_pack(ext_sprite.path(), true).err(),
        Some(PackError::PngGridMismatch { .. })
    ));

    // On-disk tones.json out-of-range frequency fails closed
    let bad_tones = TempDir::new("bad-tones")?;
    let tones_bytes = br#"{"boom":[{"freq_hz":99999,"duration_ms":60}]}"#;
    fs::write(bad_tones.path().join("tones.json"), tones_bytes)?;
    fs::write(
        bad_tones.path().join("audio.json"),
        format!(
            r#"{{
            "schema": "owo.audio-pack.v1",
            "id": "bad-tones",
            "name": "Bad Tones",
            "tones": {{ "path": "tones.json", "byte_len": {} }}
        }}"#,
            tones_bytes.len()
        ),
    )?;
    assert!(matches!(
        validate_pack(bad_tones.path(), true).err(),
        Some(PackError::AudioCapViolation { .. })
    ));

    // Bare extension path ".png" rejected
    let bare_ext = r#"{
        "schema": "owo.sprite.v1",
        "sheet_path": ".png",
        "frame_w": 16,
        "frame_h": 16,
        "animations": { "idle": { "row": 0, "frames": 1, "fps": 2.0 } }
    }"#;
    assert!(matches!(
        parse_manifest_str(bare_ext, true).err(),
        Some(PackError::SchemaViolation { .. })
    ));
    Ok(())
}

#[test]
fn validates_skin_pack_invariants_and_rejects_hostile_manifests() -> TestResult {
    let valid_pixel = r##"{
        "schema": "owo.skin-pack.v1",
        "id": "temple-frame",
        "label": "Temple Frame",
        "chrome_style": "pixel",
        "palette_id": "ancient-temple",
        "tokens": { "accent": "#eab308", "glow": "#84cc16" },
        "chrome": { "border_px": 2, "corner_radius_px": 0, "shadow_alpha": 160, "pixel_snapped": true },
        "ornaments": [
            { "id": "corner_tl", "x": 4.0, "y": 40.0, "width": 16.0, "height": 12.0, "color": "#84cc16", "z_index": 25, "pointer_events": false }
        ]
    }"##;
    let parsed = parse_manifest_str(valid_pixel, true)?;
    assert_eq!(parsed.kind(), PackKind::Skin);
    assert_eq!(parsed.pack_id(), Some("temple-frame"));
    if let PackManifest::Skin(skin) = parsed {
        assert_eq!(skin.effective_chrome_style(), ChromeStyle::Pixel);
    }

    let valid_minimal = r##"{
        "schema": "owo.skin-pack.v1",
        "id": "clean-studio",
        "chrome_style": "minimal",
        "palette_id": "slate-dark",
        "ornaments": []
    }"##;
    let parsed_min = parse_manifest_str(valid_minimal, true)?;
    if let PackManifest::Skin(skin) = parsed_min {
        assert_eq!(skin.effective_chrome_style(), ChromeStyle::Minimal);
    }

    for bad in [
        r##"{ "id": "no-schema", "chrome_style": "minimal" }"##,
        r##"{ "schema": "owo.skin-pack.v1", "id": "min-orn", "chrome_style": "minimal", "ornaments": [{ "id": "o", "x": 1.0, "y": 1.0, "width": 8.0, "height": 8.0, "color": "#ffffff", "z_index": 25, "pointer_events": false }] }"##,
        r##"{ "schema": "owo.skin-pack.v1", "id": "conflict", "chrome_style": "minimal", "mode": "fun" }"##,
        r##"{ "schema": "owo.skin-pack.v1", "id": "pe", "chrome_style": "pixel", "ornaments": [{ "id": "o", "x": 1.0, "y": 1.0, "width": 8.0, "height": 8.0, "color": "#ffffff", "z_index": 25, "pointer_events": true }] }"##,
        r##"{ "schema": "owo.skin-pack.v1", "id": "badz", "chrome_style": "pixel", "ornaments": [{ "id": "o", "x": 1.0, "y": 1.0, "width": 8.0, "height": 8.0, "color": "#ffffff", "z_index": 12, "pointer_events": false }] }"##,
        r##"{ "schema": "owo.skin-pack.v1", "id": "js", "chrome_style": "pixel", "script": "alert(1)" }"##,
        r##"{ "schema": "owo.skin-pack.v1", "id": "exec", "chrome_style": "pixel", "chrome": { "exec": "sh" } }"##,
        r##"{ "schema": "owo.skin-pack.v1", "id": "remote", "label": "https://evil.example/x.css", "chrome_style": "minimal" }"##,
        r##"{ "schema": "owo.skin-pack.v1", "id": "rounded", "chrome_style": "pixel", "chrome": { "pixel_snapped": true, "corner_radius_px": 4 } }"##,
    ] {
        assert!(
            parse_manifest_str(bad, false).is_err(),
            "expected runtime rejection for hostile skin manifest: {bad}"
        );
        assert!(
            parse_manifest_str(bad, true).is_err(),
            "expected strict rejection for hostile skin manifest: {bad}"
        );
    }
    Ok(())
}

#[test]
fn validates_all_on_disk_starter_packs_strict() -> TestResult {
    let packs_root = repo_root().join("spec/packs");
    let expected = [
        ("biomes/starter-temple", PackKind::Biome),
        ("gear/starter-crown", PackKind::Gear),
        ("props/starter-brazier", PackKind::Prop),
        ("audio/starter-temple", PackKind::Audio),
        ("skins/starter-temple", PackKind::Skin),
    ];
    for (rel, expected_kind) in expected {
        let dir = packs_root.join(rel);
        let validated = validate_pack(&dir, true)?;
        assert_eq!(
            validated.kind, expected_kind,
            "starter pack '{rel}' kind mismatch"
        );
    }
    Ok(())
}

#[test]
fn rejects_out_of_bounds_biome_v2_ornaments_and_accepts_all_10_shipped_biomes() -> TestResult {
    // Positive: all 10 shipped built-in biome packs pass strict validation on disk.
    let biomes_root = repo_root().join("spec/packs/biomes");
    for id in [
        "ancient-temple",
        "space",
        "christmas",
        "cozy-studio",
        "deep-ocean",
        "sakura-shrine",
        "cyber-arcade",
        "enchanted-forest",
        "fourth-of-july",
        "halloween",
    ] {
        let validated = validate_pack(&biomes_root.join(id), true)?;
        assert_eq!(validated.kind, PackKind::Biome);
        assert_eq!(validated.manifest.pack_id(), Some(id));
    }

    // Negative: adversarial v2 ornament bounds (negative span_x_max, oversized leds/charms/bulb_colors).
    let base_palette = r##"
        "bg": "#111827", "surface": "#1f2937", "chrome": "#273449", "border": "#4b5563",
        "accent": "#38bdf8", "glow": "rgba(56, 189, 248, 0.4)", "text": "#f9fafb", "muted": "#9ca3af"
    "##;

    let bad_spider = format!(
        r##"{{
            "schema": "owo.biome-pack.v2", "id": "bad-spider", "name": "Bad Spider", "mode": "pixel",
            "palette": {{ {base_palette} }},
            "ornaments": {{
                "primary": [{{
                    "id": "sp", "target": "top_bar", "anchor": "tl",
                    "spec": {{
                        "kind": "roaming_spider",
                        "frames": ["assets/a.png", "assets/b.png"],
                        "corner_flip_x": false,
                        "span_x_mode": "width_minus",
                        "silk_color": "#ffffff",
                        "span_x_param": 10.0,
                        "span_x_max": -1.0,
                        "drop_y": 8.0,
                        "sprite_w": 16.0,
                        "sprite_h": 16.0
                    }}
                }}]
            }}
        }}"##
    );
    assert!(
        parse_manifest_str(&bad_spider, false).is_err(),
        "negative span_x_max must be rejected before biome_art clamp"
    );

    let nine_leds = (0..9)
        .map(|_| r##"{ "color": "#ff0000", "period_ms": 1000 }"##)
        .collect::<Vec<_>>()
        .join(",");
    let bad_leds = format!(
        r##"{{
            "schema": "owo.biome-pack.v2", "id": "bad-leds", "name": "Bad LEDs", "mode": "pixel",
            "palette": {{ {base_palette} }},
            "ornaments": {{
                "primary": [{{
                    "id": "lb", "target": "top_bar", "anchor": "tr",
                    "spec": {{ "kind": "led_bank", "bg": "#000000", "border": "#ffffff", "leds": [{nine_leds}] }}
                }}]
            }}
        }}"##
    );
    assert!(
        parse_manifest_str(&bad_leds, false).is_err(),
        "led_bank with >8 leds must be rejected"
    );

    let nine_charms = (0..9)
        .map(|i| format!(r##"{{ "label": "K{i}", "bg": "#000000", "fg": "#ffffff" }}"##))
        .collect::<Vec<_>>()
        .join(",");
    let bad_charms = format!(
        r##"{{
            "schema": "owo.biome-pack.v2", "id": "bad-charms", "name": "Bad Charms", "mode": "pixel",
            "palette": {{ {base_palette} }},
            "ornaments": {{
                "primary": [{{
                    "id": "kc", "target": "top_bar", "anchor": "tr",
                    "spec": {{ "kind": "keycap_charms", "pin_color": "#ffffff", "border_color": "#ffffff", "charms": [{nine_charms}] }}
                }}]
            }}
        }}"##
    );
    assert!(
        parse_manifest_str(&bad_charms, false).is_err(),
        "keycap_charms with >8 charms must be rejected"
    );

    let nine_bulbs = (0..9).map(|_| r##""#ff0000""##).collect::<Vec<_>>().join(",");
    let bad_banner = format!(
        r##"{{
            "schema": "owo.biome-pack.v2", "id": "bad-banner", "name": "Bad Banner", "mode": "pixel",
            "palette": {{ {base_palette} }},
            "ornaments": {{
                "primary": [{{
                    "id": "tb", "target": "top_bar", "anchor": "tl",
                    "spec": {{ "kind": "tiled_banner", "asset": "assets/a.png", "swag_w": 32.0, "swag_h": 16.0, "bulb_colors": [{nine_bulbs}] }}
                }}]
            }}
        }}"##
    );
    assert!(
        parse_manifest_str(&bad_banner, false).is_err(),
        "tiled_banner with >8 bulb_colors must be rejected"
    );

    Ok(())
}

#[test]
fn ticket_393_habitat_diorama_hearts_schema_and_asset_refs() -> Result<(), Box<dyn std::error::Error>>
{
    let base_palette = r##"
        "bg": "#14100d", "surface": "#1f1915", "chrome": "#2a211b",
        "border": "#634d39", "accent": "#ff9f1c", "glow": "#ff9f1c7a",
        "text": "#f6eedc", "muted": "#b8a38b"
    "##;
    let valid_with_hearts = format!(
        r##"{{
            "schema": "owo.biome-pack.v2", "id": "hearts-ok", "name": "Hearts OK", "mode": "pixel",
            "palette": {{ {base_palette} }},
            "rooms": {{
                "habitat_diorama": {{
                    "sky_stops": ["#17110d", "#241911", "#2f2014"],
                    "ground_asset": "assets/ground.png",
                    "prop_left_frames": ["assets/la.png", "assets/lb.png"],
                    "prop_right_frames": ["assets/ra.png", "assets/rb.png"],
                    "accent_color": "#ff9f1c",
                    "sub_color": "#84cc16",
                    "hearts": {{
                        "filled_asset": "assets/heart_filled.png",
                        "empty_asset": "assets/heart_empty.png",
                        "glow_color": "#ff9f1c80"
                    }}
                }}
            }}
        }}"##
    );
    let parsed = parse_manifest_str(&valid_with_hearts, true)?;
    let PackManifest::Biome(biome) = parsed else {
        return Err("expected Biome manifest".into());
    };
    let refs = biome.referenced_v2_png_assets();
    assert!(refs.contains(&"assets/heart_filled.png"));
    assert!(refs.contains(&"assets/heart_empty.png"));

    let valid_without_hearts = format!(
        r##"{{
            "schema": "owo.biome-pack.v2", "id": "hearts-none", "name": "Hearts None", "mode": "pixel",
            "palette": {{ {base_palette} }},
            "rooms": {{
                "habitat_diorama": {{
                    "sky_stops": ["#17110d", "#241911", "#2f2014"],
                    "ground_asset": "assets/ground.png",
                    "prop_left_frames": ["assets/la.png", "assets/lb.png"],
                    "prop_right_frames": ["assets/ra.png", "assets/rb.png"],
                    "accent_color": "#ff9f1c",
                    "sub_color": "#84cc16"
                }}
            }}
        }}"##
    );
    assert!(parse_manifest_str(&valid_without_hearts, true).is_ok());

    let bad_svg = valid_with_hearts.replace("assets/heart_filled.png", "assets/heart_filled.svg");
    assert!(
        parse_manifest_str(&bad_svg, true).is_err(),
        "non-PNG heart filled_asset must be rejected"
    );

    let bad_traversal = valid_with_hearts.replace("assets/heart_empty.png", "../heart_empty.png");
    assert!(
        parse_manifest_str(&bad_traversal, true).is_err(),
        "path traversal in heart empty_asset must be rejected"
    );

    let bad_glow = valid_with_hearts.replace("#ff9f1c80", "not-a-color");
    assert!(
        parse_manifest_str(&bad_glow, true).is_err(),
        "invalid hearts glow_color must be rejected"
    );

    Ok(())
}

#[test]
fn habitat_diorama_poof_validation_and_asset_refs() -> Result<(), Box<dyn std::error::Error>> {
    let base_palette = r##"
        "bg": "#14100d", "surface": "#1f1915", "chrome": "#2a211b",
        "border": "#634d39", "accent": "#ff9f1c", "glow": "#ff9f1c7a",
        "text": "#f6eedc", "muted": "#b8a38b"
    "##;
    let valid_with_poof = format!(
        r##"{{
            "schema": "owo.biome-pack.v2", "id": "poof-ok", "name": "Poof OK", "mode": "pixel",
            "palette": {{ {base_palette} }},
            "rooms": {{
                "habitat_diorama": {{
                    "sky_stops": ["#17110d", "#241911", "#2f2014"],
                    "ground_asset": "assets/ground.png",
                    "prop_left_frames": ["assets/la.png", "assets/lb.png"],
                    "prop_right_frames": ["assets/ra.png", "assets/rb.png"],
                    "accent_color": "#ff9f1c",
                    "sub_color": "#84cc16",
                    "poof": {{
                        "style": "embers",
                        "colors": ["#ff9f1c", "#fbbf24", "#f87171"],
                        "duration_ms": 320,
                        "frames": ["assets/poof_0.png", "assets/poof_1.png"],
                        "asset": "assets/poof_spark.png"
                    }}
                }}
            }}
        }}"##
    );
    let parsed = parse_manifest_str(&valid_with_poof, true)?;
    let PackManifest::Biome(biome) = parsed else {
        return Err("expected Biome manifest".into());
    };
    let refs = biome.referenced_v2_png_assets();
    assert!(refs.contains(&"assets/poof_0.png"));
    assert!(refs.contains(&"assets/poof_1.png"));
    assert!(refs.contains(&"assets/poof_spark.png"));
    let poof = biome
        .rooms
        .as_ref()
        .and_then(|r| r.habitat_diorama.as_ref())
        .and_then(|d| d.poof.as_ref())
        .ok_or("expected poof spec")?;
    assert_eq!(poof.style, owo_packs::HabitatPoofStyle::Embers);
    assert_eq!(poof.duration_ms, Some(320));

    let bad_duration = valid_with_poof.replace("320", "100");
    assert!(parse_manifest_str(&bad_duration, true).is_err());

    let bad_colors = valid_with_poof.replace(
        r##"["#ff9f1c", "#fbbf24", "#f87171"]"##,
        r##"["#ff9f1c"]"##,
    );
    assert!(parse_manifest_str(&bad_colors, true).is_err());

    let bad_empty_frames = valid_with_poof.replace(
        r##"["assets/poof_0.png", "assets/poof_1.png"]"##,
        "[]",
    );
    assert!(parse_manifest_str(&bad_empty_frames, true).is_err());

    let bad_asset = valid_with_poof.replace("assets/poof_spark.png", "../escape.png");
    assert!(parse_manifest_str(&bad_asset, true).is_err());

    // All 10 shipped Fun biomes must strictly validate and carry bespoke poof specs.
    let biomes_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes");
    let shipped = [
        ("ancient-temple", owo_packs::HabitatPoofStyle::Embers),
        ("sakura-shrine", owo_packs::HabitatPoofStyle::Petals),
        ("cyber-arcade", owo_packs::HabitatPoofStyle::Glitch),
        ("deep-ocean", owo_packs::HabitatPoofStyle::Bubbles),
        ("space", owo_packs::HabitatPoofStyle::Starlight),
        ("christmas", owo_packs::HabitatPoofStyle::Snowflakes),
        ("halloween", owo_packs::HabitatPoofStyle::Ectoplasm),
        ("cozy-studio", owo_packs::HabitatPoofStyle::Sparks),
        ("enchanted-forest", owo_packs::HabitatPoofStyle::Spores),
        ("fourth-of-july", owo_packs::HabitatPoofStyle::Fireworks),
    ];
    for (id, expected_style) in shipped {
        let validated = validate_pack(&biomes_root.join(id), true)?;
        let PackManifest::Biome(b) = validated.manifest else {
            return Err(format!("{id}: expected biome manifest").into());
        };
        let p = b
            .rooms
            .as_ref()
            .and_then(|r| r.habitat_diorama.as_ref())
            .and_then(|d| d.poof.as_ref())
            .ok_or_else(|| format!("{id}: missing rooms.habitat_diorama.poof"))?;
        assert_eq!(p.style, expected_style, "{id}: unexpected poof style");
        let dur = p.duration_ms.unwrap_or(320);
        assert!(
            (280..=360).contains(&dur),
            "{id}: duration_ms {dur} outside 280..=360"
        );
    }

    Ok(())
}

#[test]
fn ticket_537_chrome_style_minimal_and_pixel_shipped_packs_validate() -> TestResult {
    let biomes_root = repo_root().join("spec/packs/biomes");

    let validated = validate_pack(&biomes_root.join("minimal"), true)?;
    assert_eq!(validated.kind, PackKind::Biome);
    let PackManifest::Biome(biome) = validated.manifest else {
        return Err("minimal: expected Biome manifest".into());
    };
    assert_eq!(biome.id, "minimal");
    assert_eq!(biome.chrome_style, Some(ChromeStyle::Minimal));
    assert_eq!(biome.slot_mode, Some(owo_packs::SlotMode::Metrics));
    assert_eq!(biome.show_habitat, Some(false));
    assert_eq!(biome.effective_chrome_style(), ChromeStyle::Minimal);
    assert_eq!(biome.effective_slot_mode(), owo_packs::SlotMode::Metrics);
    assert!(!biome.effective_show_habitat());
    assert_eq!(biome.speak_pill_skin.as_deref(), Some("minimal"));
    assert_eq!(
        biome.frame_style.as_ref().and_then(|f| f.border_radius),
        Some(4)
    );
    let schemes = biome
        .color_schemes
        .as_ref()
        .ok_or("minimal: missing color_schemes presets")?;
    let scheme_ids: Vec<&str> = schemes.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        scheme_ids,
        vec![
            "slate-dark",
            "graphite",
            "paper-light",
            "nord-clean",
            "high-contrast"
        ]
    );
    for scheme in schemes {
        assert!(
            wcag_contrast_ratio(&scheme.palette.text, &scheme.palette.bg)? >= MIN_WCAG_AA_CONTRAST
        );
        assert!(
            wcag_contrast_ratio(&scheme.palette.text, &scheme.palette.surface)?
                >= MIN_WCAG_AA_CONTRAST
        );
        assert!(
            wcag_contrast_ratio(&scheme.palette.text, &scheme.palette.chrome)?
                >= MIN_WCAG_AA_CONTRAST
        );
    }

    for id in [
        "ancient-temple",
        "christmas",
        "cozy-studio",
        "cyber-arcade",
        "deep-ocean",
        "enchanted-forest",
        "fourth-of-july",
        "halloween",
        "sakura-shrine",
        "space",
    ] {
        let validated = validate_pack(&biomes_root.join(id), true)?;
        assert_eq!(validated.kind, PackKind::Biome);
        let PackManifest::Biome(biome) = validated.manifest else {
            return Err(format!("{id}: expected Biome manifest").into());
        };
        assert_eq!(biome.chrome_style, Some(ChromeStyle::Pixel));
        assert_eq!(biome.show_habitat, Some(true));
        assert_eq!(biome.effective_chrome_style(), ChromeStyle::Pixel);
        assert!(biome.effective_show_habitat());
    }

    // Legacy packs omitting chrome_style and show_habitat default cleanly from mode.
    let legacy_boring = r##"{
        "schema": "owo.biome-pack.v1",
        "id": "legacy-boring",
        "name": "Legacy Boring",
        "mode": "boring",
        "palette": {
            "bg": "#0f1117", "surface": "#12151d", "chrome": "#1a1e29",
            "border": "#2b3242", "accent": "#5b8def", "glow": "#5b8def2e",
            "text": "#e6eaf2", "muted": "#8b95a8"
        }
    }"##;
    let PackManifest::Biome(lb) = parse_manifest_str(legacy_boring, true)? else {
        return Err("expected Biome".into());
    };
    assert_eq!(lb.chrome_style, None);
    assert_eq!(lb.show_habitat, None);
    assert_eq!(lb.effective_chrome_style(), ChromeStyle::Minimal);
    assert!(!lb.effective_show_habitat());

    let legacy_pixel = r##"{
        "schema": "owo.biome-pack.v1",
        "id": "legacy-pixel",
        "name": "Legacy Pixel",
        "mode": "pixel",
        "palette": {
            "bg": "#14100d", "surface": "#1f1915", "chrome": "#2a211b",
            "border": "#634d39", "accent": "#ff9f1c", "glow": "#ff9f1c7a",
            "text": "#f6eedc", "muted": "#b8a38b"
        }
    }"##;
    let PackManifest::Biome(lp) = parse_manifest_str(legacy_pixel, true)? else {
        return Err("expected Biome".into());
    };
    assert_eq!(lp.chrome_style, None);
    assert_eq!(lp.show_habitat, None);
    assert_eq!(lp.effective_chrome_style(), ChromeStyle::Pixel);
    assert!(lp.effective_show_habitat());

    // Contradictory mode/chrome_style combinations fail closed.
    let boring_with_pixel_chrome = r##"{
        "schema": "owo.biome-pack.v2",
        "id": "bad-combo-1",
        "name": "Bad Combo 1",
        "mode": "boring",
        "chrome_style": "pixel",
        "palette": {
            "bg": "#0f1117", "surface": "#12151d", "chrome": "#1a1e29",
            "border": "#2b3242", "accent": "#5b8def", "glow": "#5b8def2e",
            "text": "#e6eaf2", "muted": "#8b95a8"
        }
    }"##;
    assert!(matches!(
        parse_manifest_str(boring_with_pixel_chrome, true),
        Err(PackError::SchemaViolation { .. })
    ));

    let pixel_with_minimal_chrome = r##"{
        "schema": "owo.biome-pack.v2",
        "id": "bad-combo-2",
        "name": "Bad Combo 2",
        "mode": "pixel",
        "chrome_style": "minimal",
        "palette": {
            "bg": "#14100d", "surface": "#1f1915", "chrome": "#2a211b",
            "border": "#634d39", "accent": "#ff9f1c", "glow": "#ff9f1c7a",
            "text": "#f6eedc", "muted": "#b8a38b"
        }
    }"##;
    assert!(matches!(
        parse_manifest_str(pixel_with_minimal_chrome, true),
        Err(PackError::SchemaViolation { .. })
    ));

    // Pixel chrome_style with non-zero border_radius fails closed.
    let pixel_nonzero_radius = r##"{
        "schema": "owo.biome-pack.v2",
        "id": "bad-radius",
        "name": "Bad Radius",
        "mode": "pixel",
        "chrome_style": "pixel",
        "palette": {
            "bg": "#14100d", "surface": "#1f1915", "chrome": "#2a211b",
            "border": "#634d39", "accent": "#ff9f1c", "glow": "#ff9f1c7a",
            "text": "#f6eedc", "muted": "#b8a38b"
        },
        "frame_style": { "border_width": 2, "border_radius": 2 }
    }"##;
    assert!(matches!(
        parse_manifest_str(pixel_nonzero_radius, true),
        Err(PackError::SchemaViolation { .. })
    ));

    Ok(())
}

#[test]
fn public_color_parser_supports_hex_rgb_and_rgba_strictly() -> TestResult {
    let hex6 = owo_packs::parse_color("test", "#1a2b3c")?;
    assert_eq!(hex6.to_rgba8(), [0x1a, 0x2b, 0x3c, 255]);

    let hex8 = owo_packs::parse_color("test", "#ff9f1c7a")?;
    assert_eq!(hex8.to_rgba8(), [0xff, 0x9f, 0x1c, 0x7a]);

    let rgb_val = owo_packs::parse_color("test", "rgb(12, 34, 56)")?;
    assert_eq!(rgb_val.to_rgba8(), [12, 34, 56, 255]);

    let rgba_val = owo_packs::parse_color("test", "rgba(255, 128, 0, 0.5)")?;
    assert_eq!(rgba_val.to_rgba8(), [255, 128, 0, 128]);

    assert!(owo_packs::parse_color("test", "rgb(256, 0, 0)").is_err());
    assert!(owo_packs::parse_color("test", "hsl(0, 100%, 50%)").is_err());
    Ok(())
}

#[test]
fn builtin_biome_catalog_matches_every_shipped_manifest_on_disk() -> TestResult {
    let biomes_root = repo_root().join("spec/packs/biomes");
    let mut disk_ids = Vec::new();
    for entry in fs::read_dir(&biomes_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        if id == "starter-temple" {
            continue;
        }
        let validated = validate_pack(&entry.path(), true)?;
        assert_eq!(validated.kind, PackKind::Biome);
        let PackManifest::Biome(pack) = validated.manifest else {
            return Err("expected Biome manifest".into());
        };
        let from_disk = owo_packs::resolve_biome_descriptor(&pack)?;
        let from_catalog = owo_packs::builtin_biome_by_id(&id)
            .ok_or_else(|| format!("shipped biome '{id}' missing from owo_packs catalog"))?;
        assert_eq!(from_catalog, &from_disk, "catalog drift for '{id}'");
        disk_ids.push(id);
    }

    disk_ids.sort();
    let mut catalog_ids: Vec<String> = owo_packs::builtin_all_biomes()
        .iter()
        .map(|d| d.id.clone())
        .collect();
    catalog_ids.sort();
    assert_eq!(catalog_ids, disk_ids);
    assert_eq!(owo_packs::builtin_minimal_biomes().len(), 1);
    assert_eq!(owo_packs::builtin_pixel_biomes().len(), 10);
    assert_eq!(owo_packs::builtin_all_biomes().len(), 11);
    assert_eq!(owo_packs::builtin_color_schemes().len(), 5);

    // Biome #1 ("minimal") carries slot_mode=metrics, show_habitat=false, and all 5 presets.
    let minimal = owo_packs::builtin_minimal_biome();
    assert_eq!(minimal.id, "minimal");
    assert_eq!(minimal.chrome_style, ChromeStyle::Minimal);
    assert_eq!(minimal.slot_mode, owo_packs::SlotMode::Metrics);
    assert!(!minimal.show_habitat);
    assert_eq!(minimal.default_color_scheme.as_deref(), Some("slate-dark"));
    assert_eq!(
        owo_packs::builtin_biome_by_id("classic"),
        Some(minimal),
        "classic must alias Biome #1 minimal"
    );

    // High-contrast is a Biome #1 color scheme preset with WCAG AAA contrast + legacy alias support.
    let hc = owo_packs::builtin_color_scheme_by_id("high-contrast")
        .ok_or("missing high-contrast preset in Biome #1")?;
    assert!(owo_packs::is_builtin_minimal_biome("high-contrast"));
    assert_eq!(hc.palette.bg, owo_packs::Rgba8::rgb(0, 0, 0));
    assert_eq!(hc.palette.text, owo_packs::Rgba8::rgb(255, 255, 255));
    assert_eq!(hc.palette.accent, owo_packs::Rgba8::rgb(0xff, 0xd6, 0x0a));
    let hc_resolved = owo_packs::resolve_biome_palette("high-contrast", None);
    assert_eq!(hc_resolved.id, "minimal");
    assert_eq!(hc_resolved.color_scheme.as_deref(), Some("high-contrast"));
    assert_eq!(hc_resolved.palette.bg, owo_packs::Rgba8::rgb(0, 0, 0));

    // Paper Light preserves Variant #16 pure white panel fill.
    let paper = owo_packs::builtin_color_scheme_by_id("paper-light")
        .ok_or("missing paper-light preset in Biome #1")?;
    assert_eq!(paper.palette.panel, owo_packs::Rgba8::rgb(0xff, 0xff, 0xff));
    assert!(paper.palette.is_light);

    // Custom pack using rgb() syntax resolves directly via resolve_biome_palette.
    let custom_json = r##"{
        "schema": "owo.biome-pack.v2",
        "id": "custom-sunset",
        "name": "Custom Sunset",
        "chrome_style": "pixel",
        "slot_mode": "habitat",
        "show_habitat": true,
        "palette": {
            "bg": "rgb(28, 16, 36)",
            "surface": "rgb(42, 24, 54)",
            "chrome": "rgb(56, 32, 72)",
            "border": "#a855f7",
            "accent": "#fb7185",
            "glow": "rgba(251, 113, 133, 0.5)",
            "text": "#fff1f2",
            "muted": "#f9a8d4"
        }
    }"##;
    let PackManifest::Biome(custom_pack) = parse_manifest_str(custom_json, true)? else {
        return Err("expected Biome".into());
    };
    let resolved = owo_packs::resolve_biome_palette("custom-sunset", Some(&custom_pack));
    assert_eq!(resolved.id, "custom-sunset");
    assert_eq!(resolved.name, "Custom Sunset");
    assert_eq!(resolved.slot_mode, owo_packs::SlotMode::Habitat);
    assert_eq!(resolved.palette.bg, owo_packs::Rgba8::rgb(28, 16, 36));
    assert_eq!(resolved.palette.panel, owo_packs::Rgba8::rgb(42, 24, 54));
    assert_eq!(resolved.palette.accent, owo_packs::Rgba8::rgb(0xfb, 0x71, 0x85));

    Ok(())
}

#[test]
fn biome1_custom_palette_validates_wcag_aa_and_rejects_low_contrast_or_invalid_hex() -> TestResult {
    // Valid high-contrast custom palette passes and derives defaults cleanly.
    let valid = serde_json::json!({
        "bg": "#10141c",
        "surface": "#161c28",
        "chrome": "#1c2434",
        "text": "#f8fafc",
        "accent": "#10b981"
    });
    let resolved_pal = owo_packs::validate_custom_palette_value(&valid)?;
    assert_eq!(resolved_pal.bg, owo_packs::Rgba8::rgb(0x10, 0x14, 0x1c));
    assert_eq!(resolved_pal.panel, owo_packs::Rgba8::rgb(0x16, 0x1c, 0x28));
    assert_eq!(resolved_pal.term_bg, owo_packs::Rgba8::rgb(0x10, 0x14, 0x1c));
    assert_eq!(resolved_pal.accent, owo_packs::Rgba8::rgb(0x10, 0xb9, 0x81));

    let resolved_biome = owo_packs::resolve_biome_with_scheme(
        "minimal",
        Some("custom"),
        Some(&valid),
        None,
        &[],
    );
    assert_eq!(resolved_biome.id, "minimal");
    assert_eq!(resolved_biome.color_scheme.as_deref(), Some("custom"));
    assert_eq!(resolved_biome.slot_mode, owo_packs::SlotMode::Metrics);
    assert_eq!(resolved_biome.palette.accent, owo_packs::Rgba8::rgb(0x10, 0xb9, 0x81));

    // Counterexample: low-contrast text (#222222) on #1e1e1e bg fails closed with 3-part error.
    let low_contrast = serde_json::json!({
        "bg": "#1e1e1e",
        "surface": "#202020",
        "chrome": "#242424",
        "text": "#222222",
        "accent": "#38bdf8"
    });
    let err = owo_packs::validate_custom_palette_value(&low_contrast)
        .err()
        .ok_or("expected low-contrast custom palette to fail")?;
    assert!(matches!(err, PackError::LowContrast { .. }), "got {err:?}");
    let msg = err.to_three_part_message();
    assert!(msg.contains("Error:") && msg.contains("Cause:") && msg.contains("Fix:"));

    // Counterexample: invalid hex token fails closed.
    let bad_hex = serde_json::json!({
        "bg": "#10141c",
        "text": "#zzzzzz"
    });
    assert!(matches!(
        owo_packs::validate_custom_palette_value(&bad_hex),
        Err(PackError::InvalidColor { ref field, .. }) if field == "palette.text"
    ));

    // Counterexample: remote URL rejected fail-closed (Zone B1).
    let remote_url = serde_json::json!({
        "bg": "#10141c",
        "text": "https://evil.example/color"
    });
    assert!(matches!(
        owo_packs::validate_custom_palette_value(&remote_url),
        Err(PackError::RemoteUrlForbidden { .. })
    ));

    // Counterexample: unknown token key rejected fail-closed.
    let unknown_key = serde_json::json!({
        "bg": "#10141c",
        "text": "#f8fafc",
        "bogus_token": "#ffffff"
    });
    assert!(matches!(
        owo_packs::validate_custom_palette_value(&unknown_key),
        Err(PackError::UnknownField { ref field, .. }) if field == "bogus_token"
    ));

    // Counterexample: mixing top-level color keys with nested `tokens` rejected fail-closed.
    let mixed_tokens = serde_json::json!({
        "bg": "not-a-color",
        "tokens": { "bg": "#10141c", "text": "#f8fafc" }
    });
    assert!(matches!(
        owo_packs::validate_custom_palette_value(&mixed_tokens),
        Err(PackError::SchemaViolation { .. })
    ));

    // Counterexample: disk palette cannot shadow reserved `custom` or canonical preset IDs.
    assert!(owo_packs::parse_named_custom_palette_json(
        r##"{"id":"slate-dark","bg":"#0b1020","text":"#f8fafc"}"##
    )
    .is_err());
    assert!(owo_packs::parse_named_custom_palette_json(
        r##"{"id":"custom","bg":"#0b1020","text":"#f8fafc"}"##
    )
    .is_err());

    // Explicit `color_scheme` wins over legacy minimal biome ID (matches Swift OwoKit).
    let resolved_override = owo_packs::resolve_biome_with_scheme(
        "paper-light",
        Some("nord-clean"),
        None,
        None,
        &[],
    );
    assert_eq!(resolved_override.id, "minimal");
    assert_eq!(resolved_override.color_scheme.as_deref(), Some("nord-clean"));

    // Contradictory slot_mode + show_habitat fails closed.
    let bad_slot = r##"{
        "schema": "owo.biome-pack.v2",
        "id": "bad-slot",
        "name": "Bad Slot",
        "chrome_style": "minimal",
        "slot_mode": "metrics",
        "show_habitat": true,
        "palette": {
            "bg": "#0f1117",
            "surface": "#12151d",
            "chrome": "#1a1e29",
            "border": "#2b3242",
            "accent": "#5b8def",
            "glow": "#5b8def2e",
            "text": "#e6eaf2",
            "muted": "#8b95a8"
        }
    }"##;
    assert!(matches!(
        parse_manifest_str(bad_slot, true),
        Err(PackError::SchemaViolation { ref field, .. }) if field == "biome.slot_mode"
    ));

    Ok(())
}

#[test]
fn validate_pack_enforces_single_file_buddy_isolation_rules() -> TestResult {
    let pincer_src = repo_root().join("spec/buddies/pincer");
    let pincer_json = fs::read_to_string(pincer_src.join("buddy.json"))?;
    let pincer_png = fs::read(pincer_src.join("sheet.png"))?;

    let stage = |parent: &Path, dir_name: &str, json: &str| -> Result<PathBuf, std::io::Error> {
        let dir = parent.join(dir_name);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("buddy.json"), json)?;
        fs::write(dir.join("sheet.png"), &pincer_png)?;
        Ok(dir)
    };

    // (a) Extra .json file alongside buddy.json (case-insensitive on APFS).
    let t_extra = TempDir::new("buddy-extra-json")?;
    let d_extra = stage(t_extra.path(), "pincer", &pincer_json)?;
    fs::write(d_extra.join("notes.JSON"), "{}")?;
    assert!(matches!(
        validate_pack(&d_extra, false),
        Err(PackError::SchemaViolation { ref field, .. }) if field == "buddy.dir"
    ));

    // (b) Nested overlay subdirectory.
    let t_sub = TempDir::new("buddy-overlay-subdir")?;
    let d_sub = stage(t_sub.path(), "pincer", &pincer_json)?;
    fs::create_dir_all(d_sub.join("overlay"))?;
    assert!(matches!(
        validate_pack(&d_sub, false),
        Err(PackError::SchemaViolation { ref field, .. }) if field == "buddy.dir"
    ));

    // (c) buddy.id mismatching directory name.
    let t_mis = TempDir::new("buddy-id-mismatch")?;
    let d_mis = stage(t_mis.path(), "not_pincer", &pincer_json)?;
    assert!(matches!(
        validate_pack(&d_mis, false),
        Err(PackError::SchemaViolation { ref field, .. }) if field == "buddy.id"
    ));

    // (d) sprite.sheet_path containing subdirectory slash.
    let t_slash = TempDir::new("buddy-slash-sheet")?;
    let d_slash = t_slash.path().join("pincer");
    fs::create_dir_all(d_slash.join("sub"))?;
    fs::write(
        d_slash.join("buddy.json"),
        pincer_json.replace("\"sheet.png\"", "\"sub/sheet.png\""),
    )?;
    fs::write(d_slash.join("sub/sheet.png"), &pincer_png)?;
    assert!(matches!(
        validate_pack(&d_slash, false),
        Err(PackError::PathTraversal { ref path }) if path == "sub/sheet.png"
    ));

    // (e) Relative `.` path against a valid buddy directory resolves its canonical basename cleanly.
    let dot_path = pincer_src.join(".");
    let validated_dot = validate_pack(&dot_path, true)?;
    assert_eq!(validated_dot.kind, PackKind::Buddy);

    Ok(())
}
