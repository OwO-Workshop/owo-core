# `owo-packs`

Zone B1 zero-network unified pack loader, fail-closed asset validator, and atomic `mkdtemp` + `rename(2)` installer for **The OwO Line v2**.

## Contracts Supported

- `owo.sprite.v1` (`SpriteDescriptor`)
- `owo.biome-pack.v1` (`BiomePack`)
- `owo.buddy-personality.v1` (`BuddyPersonality`)
- `owo.gear-pack.v1` (`GearPack`)
- `owo.prop-pack.v1` (`PropPack`)
- `owo.audio-pack.v1` (`AudioPack`)

## Seams

- **Pure validators (`model.rs`, `color.rs`, `png.rs`, `svg.rs`, `audio.rs`):** Deterministic, zero-I/O, zero-network parsers and checkers over JSON, CSS colors, PNG chunks, SVGs, and WAV/Opus/tone assets.
- **Confined POSIX filesystem seam (`fs_safe.rs`, `PROG-102`):** Sole module performing POSIX `O_NOFOLLOW` directory/file traversal (`open`/`openat`/`fstatat`), `0700` `mkdtemp` staging, `0600` file writes, and atomic `renameat(2)`.
- **Pack validation orchestrator (`validate.rs`):** Combines pure schema/semantic validation with `fs_safe.rs` asset reads for `load_pack`, `validate_pack`, and `parse_manifest_str`.
- **Agent check entry point (`examples/owo_pack_check.rs`, `PROG-010`/`PROG-012`):** Emits machine-readable JSON on stdout and exits nonzero on any rejected pack.

## Invariants

1. **Zero symlinks & sandbox containment:** Every pack root (including trailing-slash paths), subdirectory, referenced asset, and unreferenced file is audited via `O_NOFOLLOW` (`open`/`openat`/`fstatat`), rejecting symlinks, `..` traversal, absolute paths, and non-regular files (`tests/pack_validation.rs::rejects_symlink_escapes_in_asset_subdir_root_and_unreferenced_files`).
2. **Zero remote URLs:** No `http://`, `https://`, `ftp://`, `ws://`, `wss://`, `file://`, `javascript:`, `vbscript:`, or `data:` URLs may appear in manifests (keys or values, including forward-tolerant `extra` fields) or SVGs outside exact static `xmlns` SVG/XLink namespace URIs and local `url(#id)` references (`tests/pack_validation.rs::runtime_loader_still_rejects_remote_urls_inside_unknown_keys`, `svg_security_rules_enforce_crisp_edges_and_reject_active_content`).
3. **SVG active-content, DoS & pixel-rendering gate:** SVGs fail closed on `<!ENTITY`, `<!DOCTYPE`, non-`<?xml?>` PIs, `<foreignObject>`, `<script>`, `<audio>`, `<style>`, SMIL elements, `on*` / `svg:on*` event attributes, numeric entities `&#`, malformed `/` tag delimiters, and non-`<svg>` roots, and require `shape-rendering="crispEdges"` on root `<svg>` (`tests/pack_validation.rs::svg_security_rules_enforce_crisp_edges_and_reject_active_content`).
4. **PNG integrity, 16 MiB RGBA cap & exact grid math:** PNGs must have valid signature, ASCII chunk types, valid CRC32 on every chunk, `IHDR`, `PLTE` (indexed), non-empty contiguous `IDAT`, `IEND` with zero trailing bytes, checked `width * height * 4 <= 16 MiB`, and exact integer `frame_w`/`frame_h` grid dimensions enclosing every animation `(row, frames)` (`tests/pack_validation.rs::png_validation_checks_iend_crc_rgba_cap_and_grid_math`).
5. **Accessibility, governance & bounded FSM/audio caps:** Biomes enforce WCAG 2.1 AA contrast `>= 4.5:1` for `text` on `bg`, `surface`, and `chrome` (including worst-case translucent `bg`), `border_radius == 0` in `pixel` mode, and `delete_fx.hold_ms >= 800`. Audio enforces `default_enabled == false`, `respect_speak_mute == true`, 16-bit mono 22.05 kHz WAV `<= 128 KiB`, Opus OGG BOS/`OpusHead` `<= 512 KiB`, and `tones.json <= 2 KiB` with bounded presets. Props enforce `<= 16` states, `<= 32` triggers, `max_transitions_per_sec <= 20`, and valid references (`tests/pack_validation.rs::wcag_contrast_enforces_4_5_ratio_on_both_sides_of_boundary`, `delete_hold_ms_boundary_800_passes_and_799_fails`, `audio_and_fsm_asset_caps_fail_closed`, `rejects_all_v2_schema_invalid_pack_fixtures`).
6. **Forward tolerance vs strict validation:** `load_pack` preserves additive unknown JSON keys in `extra`, whereas `validate_pack(dir, true)` rejects all unknown fields and explicit JSON `null`s (`tests/pack_validation.rs::runtime_loader_is_forward_tolerant_while_strict_rejects_unknown_keys`).
7. **Atomic verify-before-touch installation:** `install_pack(src_dir, dst_root)` copies via `O_NOFOLLOW` into a `0700` `mkdtemp` staging directory inside `dst_root`, runs `validate_pack(&stage, true)` before touching `dst_root/<id>`, commits via `renameat(2)`, and removes staging on any failure (`tests/pack_validation.rs::atomic_install_pack_succeeds_and_cleans_up_on_failure`).
