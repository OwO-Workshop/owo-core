#!/usr/bin/env python3
"""Deterministic Swift BiomeCatalog data codegen & drift checker from spec/packs/biomes/*/biome.json.

Single source of truth: spec/packs/biomes/*/biome.json (excluding test fixture starter-temple).
Outputs:
  1. swift/owo-sdk/Sources/OwoKit/BiomeCatalog.generated.swift (canonical 11-biome + 5 color-scheme
     data tables only; all Swift types, color parsing, and disk loading live in hand-authored
     BiomeCatalog.swift)
  2. Generated canonical allowlist block in swift/owo-speak/Sources/OwoSpeakCameraExtension/main.swift

Usage:
  python3 -B scripts/gen_biome_catalog.py           # regenerate checked-in Swift files
  python3 -B scripts/gen_biome_catalog.py --check   # fail closed (exit 1) on any drift
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
EXCLUDED_FIXTURE_IDS = {"starter-temple"}
MINIMAL_BIOME_ID = "minimal"
COLOR_SCHEME_ORDER = ("slate-dark", "graphite", "paper-light", "nord-clean", "high-contrast")

FALLBACK_OK = (0x34, 0xD3, 0x99, 255)
FALLBACK_WARN = (0xF5, 0x9E, 0x0B, 255)
FALLBACK_ERR = (0xF8, 0x71, 0x71, 255)

CMIO_BEGIN = "    // BEGIN GENERATED BIOME CATALOG (scripts/gen_biome_catalog.py)"
CMIO_END = "    // END GENERATED BIOME CATALOG"

HEX_RE = re.compile(r"^#([0-9A-Fa-f]{6}|[0-9A-Fa-f]{8})\Z")
RGB_RE = re.compile(r"^rgb\(\s*([0-9]{1,3})\s*,\s*([0-9]{1,3})\s*,\s*([0-9]{1,3})\s*\)\Z")
RGBA_RE = re.compile(
    r"^rgba\(\s*([0-9]{1,3})\s*,\s*([0-9]{1,3})\s*,\s*([0-9]{1,3})\s*,\s*"
    r"(1(?:\.0+)?|0(?:\.[0-9]+)?|\.[0-9]+)\s*\)\Z"
)


class CodegenError(Exception):
    """Fail-closed biome catalog codegen error."""


def round_half_away(value: float) -> int:
    """Half-away-from-zero rounding matching Rust `f64::round()` and Swift `Double.rounded()`."""
    return int(math.floor(value + 0.5))


def parse_u8(raw: str, field: str, full: str) -> int:
    if len(raw) > 1 and raw.startswith("0") and raw != "00":
        raise CodegenError(f"invalid channel in {field}: {full!r}")
    val = int(raw, 10)
    if val < 0 or val > 255:
        raise CodegenError(f"out-of-range channel in {field}: {full!r}")
    return val


def parse_color(field: str, raw: Any) -> tuple[int, int, int, int]:
    if not isinstance(raw, str):
        raise CodegenError(f"{field} must be a string, got {type(raw).__name__}")
    m = HEX_RE.match(raw)
    if m:
        h = m.group(1)
        r = int(h[0:2], 16)
        g = int(h[2:4], 16)
        b = int(h[4:6], 16)
        a = int(h[6:8], 16) if len(h) == 8 else 255
        return (r, g, b, a)
    m = RGB_RE.match(raw)
    if m:
        return (
            parse_u8(m.group(1), field, raw),
            parse_u8(m.group(2), field, raw),
            parse_u8(m.group(3), field, raw),
            255,
        )
    m = RGBA_RE.match(raw)
    if m:
        a_f = float(m.group(4))
        if not math.isfinite(a_f) or a_f < 0.0 or a_f > 1.0:
            raise CodegenError(f"out-of-range alpha in {field}: {raw!r}")
        a = max(0, min(255, round_half_away(a_f * 255.0)))
        return (
            parse_u8(m.group(1), field, raw),
            parse_u8(m.group(2), field, raw),
            parse_u8(m.group(3), field, raw),
            a,
        )
    raise CodegenError(f"invalid CSS color in {field}: {raw!r}")


def srgb_channel_to_linear(channel: int) -> float:
    c = channel / 255.0
    if c <= 0.04045:
        return c / 12.92
    return ((c + 0.055) / 1.055) ** 2.4


def relative_luminance(rgb: tuple[int, int, int]) -> float:
    r, g, b = rgb
    return (
        0.2126 * srgb_channel_to_linear(r)
        + 0.7152 * srgb_channel_to_linear(g)
        + 0.0722 * srgb_channel_to_linear(b)
    )


def composite_over(fg: tuple[int, int, int, int], bg: tuple[int, int, int]) -> tuple[int, int, int]:
    alpha = fg[3] / 255.0
    inv = 1.0 - alpha
    return (
        max(0, min(255, round_half_away(fg[0] * alpha + bg[0] * inv))),
        max(0, min(255, round_half_away(fg[1] * alpha + bg[1] * inv))),
        max(0, min(255, round_half_away(fg[2] * alpha + bg[2] * inv))),
    )


def wcag_contrast(fg: tuple[int, int, int, int], bg: tuple[int, int, int, int]) -> float:
    """Worst-case WCAG 2.1 contrast ratio matching Rust `owo-packs` (black + white underlays)."""
    underlays = ((0, 0, 0), (255, 255, 255)) if bg[3] < 255 else ((bg[0], bg[1], bg[2]),)
    worst = float("inf")
    for base in underlays:
        eff_bg = composite_over(bg, base) if bg[3] < 255 else base
        eff_fg = composite_over(fg, eff_bg)
        l1 = relative_luminance(eff_fg)
        l2 = relative_luminance(eff_bg)
        hi = max(l1, l2)
        lo = min(l1, l2)
        worst = min(worst, (hi + 0.05) / (lo + 0.05))
    return worst


def is_light(rgba: tuple[int, int, int, int]) -> bool:
    return rgba[0] * 299 + rgba[1] * 587 + rgba[2] * 114 >= 128_000


def swift_str(value: str) -> str:
    return json.dumps(value, ensure_ascii=False)


def swift_rgba(rgba: tuple[int, int, int, int]) -> str:
    r, g, b, a = rgba
    if a == 255:
        return f"BiomeRGBA8(r: 0x{r:02X}, g: 0x{g:02X}, b: 0x{b:02X})"
    return f"BiomeRGBA8(r: 0x{r:02X}, g: 0x{g:02X}, b: 0x{b:02X}, a: 0x{a:02X})"


def resolve_palette_dict(p: dict[str, Any], path: Path, border_px: int) -> dict[str, Any]:
    bg = parse_color("palette.bg", p["bg"])
    surface = parse_color("palette.surface", p["surface"])
    panel = parse_color("palette.panel", p["panel"]) if p.get("panel") is not None else surface
    chrome = parse_color("palette.chrome", p["chrome"])
    panel2 = parse_color("palette.panel2", p["panel2"]) if p.get("panel2") is not None else chrome
    term_bg = parse_color("palette.term_bg", p["term_bg"]) if p.get("term_bg") is not None else bg
    border = parse_color("palette.border", p["border"])
    accent = parse_color("palette.accent", p["accent"])
    border_hi = (
        parse_color("palette.border_hi", p["border_hi"])
        if p.get("border_hi") is not None
        else accent
    )
    text = parse_color("palette.text", p["text"])
    muted = parse_color("palette.muted", p["muted"])
    accent2 = parse_color("palette.accent2", p["accent2"]) if p.get("accent2") is not None else accent
    ok = parse_color("palette.ok", p["ok"]) if p.get("ok") is not None else FALLBACK_OK
    warn = parse_color("palette.warn", p["warn"]) if p.get("warn") is not None else FALLBACK_WARN
    err = parse_color("palette.err", p["err"]) if p.get("err") is not None else FALLBACK_ERR
    idle = parse_color("palette.idle", p["idle"]) if p.get("idle") is not None else muted
    glow = parse_color("palette.glow", p["glow"])

    for bg_name, bg_val in (
        ("palette.bg", bg),
        ("palette.surface", surface),
        ("palette.panel", panel),
        ("palette.chrome", chrome),
        ("palette.term_bg", term_bg),
    ):
        ratio = wcag_contrast(text, bg_val)
        if ratio < 4.5:
            raise CodegenError(f"{path}: WCAG AA failed for text on {bg_name} ({ratio:.2f} < 4.5)")

    return {
        "bg": bg,
        "surface": surface,
        "panel": panel,
        "panel2": panel2,
        "chrome": chrome,
        "term_bg": term_bg,
        "border": border,
        "border_hi": border_hi,
        "text": text,
        "muted": muted,
        "accent": accent,
        "accent2": accent2,
        "ok": ok,
        "warn": warn,
        "err": err,
        "idle": idle,
        "swatch": accent,
        "glow": glow,
        "border_px": border_px,
        "is_light": is_light(bg),
    }


def resolve_manifest(path: Path) -> dict[str, Any]:
    raw = json.loads(path.read_text(encoding="utf-8"))
    schema = raw.get("schema")
    biome_id = raw["id"]
    if not isinstance(biome_id, str) or biome_id != path.parent.name:
        raise CodegenError(f"{path}: id {biome_id!r} must match directory {path.parent.name!r}")

    mode = raw.get("mode")
    if mode is not None and mode not in ("boring", "pixel"):
        raise CodegenError(f"{path}: invalid mode {mode!r}")
    if schema == "owo.biome-pack.v1" and mode is None:
        raise CodegenError(f"{path}: v1 manifest requires mode")

    chrome_style = raw.get("chrome_style")
    if chrome_style is None:
        chrome_style = "minimal" if mode == "boring" else "pixel"
    if chrome_style not in ("minimal", "pixel"):
        raise CodegenError(f"{path}: invalid chrome_style {chrome_style!r}")

    slot_mode = raw.get("slot_mode")
    if slot_mode is not None and slot_mode not in ("metrics", "habitat"):
        raise CodegenError(f"{path}: invalid slot_mode {slot_mode!r}")

    show_habitat = raw.get("show_habitat")
    if show_habitat is None:
        show_habitat = (slot_mode == "habitat") if slot_mode is not None else (chrome_style == "pixel")
    if not isinstance(show_habitat, bool):
        raise CodegenError(f"{path}: show_habitat must be boolean")

    if slot_mode is None:
        slot_mode = "habitat" if show_habitat else "metrics"
    if (slot_mode == "habitat") != show_habitat:
        raise CodegenError(
            f"{path}: slot_mode {slot_mode!r} contradicts show_habitat={show_habitat}"
        )

    is_pixel = chrome_style == "pixel"
    frame_style = raw.get("frame_style") or {}
    border_width = frame_style.get("border_width")
    if isinstance(border_width, bool) or (
        border_width is not None and not isinstance(border_width, int)
    ):
        raise CodegenError(f"{path}: frame_style.border_width must be integer")
    border_px = max(1, min(4, border_width)) if border_width is not None else (2 if is_pixel else 1)

    palette = resolve_palette_dict(raw["palette"], path, border_px)

    color_schemes: list[dict[str, Any]] = []
    for raw_scheme in raw.get("color_schemes") or []:
        sid = raw_scheme["id"]
        sname = raw_scheme["name"]
        sbw = raw_scheme.get("border_width")
        s_border_px = max(1, min(4, sbw)) if isinstance(sbw, int) and not isinstance(sbw, bool) else border_px
        color_schemes.append(
            {
                "id": sid,
                "name": sname,
                "short_label": raw_scheme.get("short_label") or sname,
                "tag": raw_scheme.get("tag") or "COLOR SCHEME",
                "palette": resolve_palette_dict(raw_scheme["palette"], path, s_border_px),
            }
        )

    name = raw["name"]
    short_label = raw.get("short_label") or name
    tag = raw.get("tag")
    if tag is None:
        preset = (raw.get("backdrop_fx") or {}).get("preset")
        if preset:
            tag = str(preset).upper()
        else:
            tag = "CUSTOM BIOME" if is_pixel else "CLASSIC · METRICS"

    default_color_scheme = raw.get("default_color_scheme")
    if default_color_scheme is None and color_schemes:
        default_color_scheme = color_schemes[0]["id"]

    return {
        "id": biome_id,
        "name": name,
        "short_label": short_label,
        "tag": tag,
        "chrome_style": chrome_style,
        "slot_mode": slot_mode,
        "show_habitat": show_habitat,
        "default_color_scheme": default_color_scheme,
        "color_schemes": color_schemes,
        "palette": palette,
    }


def load_biomes(
    biomes_dir: Path,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]], list[dict[str, Any]]]:
    entries: dict[str, dict[str, Any]] = {}
    for child in sorted(biomes_dir.iterdir()):
        if not child.is_dir() or child.name in EXCLUDED_FIXTURE_IDS:
            continue
        manifest_path = child / "biome.json"
        if not manifest_path.is_file():
            continue
        desc = resolve_manifest(manifest_path)
        entries[desc["id"]] = desc

    if MINIMAL_BIOME_ID not in entries:
        raise CodegenError(f"missing required Biome #1 {MINIMAL_BIOME_ID!r} in {biomes_dir}")
    minimal_primary = entries.pop(MINIMAL_BIOME_ID)
    if minimal_primary["chrome_style"] != "minimal" or minimal_primary["slot_mode"] != "metrics":
        raise CodegenError("Biome #1 'minimal' must have chrome_style='minimal' and slot_mode='metrics'")

    schemes_by_id = {s["id"]: s for s in minimal_primary["color_schemes"]}
    ordered_schemes: list[dict[str, Any]] = []
    for sid in COLOR_SCHEME_ORDER:
        if sid not in schemes_by_id:
            raise CodegenError(f"Biome #1 'minimal' missing required color scheme preset {sid!r}")
        ordered_schemes.append(schemes_by_id.pop(sid))
    ordered_schemes.extend(sorted(schemes_by_id.values(), key=lambda s: s["id"]))
    minimal_primary["color_schemes"] = ordered_schemes

    extra_minimal = sorted(
        (d for d in entries.values() if d["chrome_style"] == "minimal"),
        key=lambda d: d["id"],
    )
    minimal = [minimal_primary] + extra_minimal

    pixel = sorted(
        (d for d in entries.values() if d["chrome_style"] == "pixel"),
        key=lambda d: d["id"],
    )
    return minimal, ordered_schemes, pixel


def render_palette_swift(p: dict[str, Any], indent: str) -> str:
    light = "true" if p["is_light"] else "false"
    return (
        f"{indent}BiomePaletteTokens(\n"
        f"{indent}    bg: {swift_rgba(p['bg'])},\n"
        f"{indent}    surface: {swift_rgba(p['surface'])},\n"
        f"{indent}    panel: {swift_rgba(p['panel'])},\n"
        f"{indent}    panel2: {swift_rgba(p['panel2'])},\n"
        f"{indent}    chrome: {swift_rgba(p['chrome'])},\n"
        f"{indent}    termBg: {swift_rgba(p['term_bg'])},\n"
        f"{indent}    border: {swift_rgba(p['border'])},\n"
        f"{indent}    borderHi: {swift_rgba(p['border_hi'])},\n"
        f"{indent}    text: {swift_rgba(p['text'])},\n"
        f"{indent}    muted: {swift_rgba(p['muted'])},\n"
        f"{indent}    accent: {swift_rgba(p['accent'])},\n"
        f"{indent}    accent2: {swift_rgba(p['accent2'])},\n"
        f"{indent}    ok: {swift_rgba(p['ok'])},\n"
        f"{indent}    warn: {swift_rgba(p['warn'])},\n"
        f"{indent}    err: {swift_rgba(p['err'])},\n"
        f"{indent}    idle: {swift_rgba(p['idle'])},\n"
        f"{indent}    swatch: {swift_rgba(p['swatch'])},\n"
        f"{indent}    glow: {swift_rgba(p['glow'])},\n"
        f"{indent}    borderPx: {p['border_px']}.0,\n"
        f"{indent}    isLight: {light}\n"
        f"{indent})"
    )


def render_color_scheme_swift(scheme: dict[str, Any]) -> str:
    pal = render_palette_swift(scheme["palette"], "            ")
    return (
        "        BiomeColorSchemePreset(\n"
        f"            id: {swift_str(scheme['id'])},\n"
        f"            name: {swift_str(scheme['name'])},\n"
        f"            shortLabel: {swift_str(scheme['short_label'])},\n"
        f"            tag: {swift_str(scheme['tag'])},\n"
        f"            palette:\n{pal}\n"
        "        )"
    )


def render_descriptor_swift(desc: dict[str, Any], include_schemes_ref: bool = False) -> str:
    chrome = ".pixel" if desc["chrome_style"] == "pixel" else ".minimal"
    slot = ".habitat" if desc["slot_mode"] == "habitat" else ".metrics"
    show_hab = "true" if desc["show_habitat"] else "false"
    pal = render_palette_swift(desc["palette"], "            ")
    default_scheme = (
        swift_str(desc["default_color_scheme"])
        if desc.get("default_color_scheme") is not None
        else "nil"
    )
    schemes_expr = "canonicalColorSchemes" if include_schemes_ref else "[]"
    return (
        "        BiomeDescriptor(\n"
        f"            id: {swift_str(desc['id'])},\n"
        f"            name: {swift_str(desc['name'])},\n"
        f"            shortLabel: {swift_str(desc['short_label'])},\n"
        f"            tag: {swift_str(desc['tag'])},\n"
        f"            chromeStyle: {chrome},\n"
        f"            slotMode: {slot},\n"
        f"            showHabitat: {show_hab},\n"
        f"            colorScheme: {default_scheme},\n"
        f"            defaultColorScheme: {default_scheme},\n"
        f"            colorSchemes: {schemes_expr},\n"
        f"            palette:\n{pal}\n"
        "        )"
    )


def render_owokit_generated_swift(
    minimal: list[dict[str, Any]],
    schemes: list[dict[str, Any]],
    pixel: list[dict[str, Any]],
) -> str:
    scheme_entries = ",\n".join(render_color_scheme_swift(s) for s in schemes)
    minimal_entries = ",\n".join(
        render_descriptor_swift(d, include_schemes_ref=(d["id"] == MINIMAL_BIOME_ID))
        for d in minimal
    )
    pixel_entries = ",\n".join(render_descriptor_swift(d) for d in pixel)
    return (
        "// GENERATED FILE — DO NOT EDIT BY HAND.\n"
        "// Source of truth: spec/packs/biomes/*/biome.json\n"
        "// Regenerate with: python3 -B scripts/gen_biome_catalog.py\n"
        "\n"
        "extension BiomeCatalog {\n"
        f"    /// Canonical Biome #1 color scheme presets shipped in `spec/packs/biomes/minimal/biome.json` ({len(schemes)} presets).\n"
        "    public static let canonicalColorSchemes: [BiomeColorSchemePreset] = [\n"
        f"{scheme_entries},\n"
        "    ]\n"
        "\n"
        f"    /// Canonical minimal biome(s) shipped in `spec/packs/biomes/` ({len(minimal)} pack: Biome #1 Minimal).\n"
        "    public static let canonicalMinimal: [BiomeDescriptor] = [\n"
        f"{minimal_entries},\n"
        "    ]\n"
        "\n"
        f"    /// Canonical pixel biomes shipped in `spec/packs/biomes/` ({len(pixel)} packs).\n"
        "    public static let canonicalPixel: [BiomeDescriptor] = [\n"
        f"{pixel_entries},\n"
        "    ]\n"
        "}\n"
    )


def render_cmio_block(
    minimal: list[dict[str, Any]],
    schemes: list[dict[str, Any]],
    pixel: list[dict[str, Any]],
) -> str:
    min_and_scheme_ids = [d["id"] for d in minimal] + [s["id"] for s in schemes]
    min_quoted = ", ".join(swift_str(x) for x in min_and_scheme_ids)
    pal_quoted = ", ".join(swift_str(x) for x in (min_and_scheme_ids + ["custom"]))
    pix_rows: list[str] = []
    pix_ids = [d["id"] for d in pixel]
    for i in range(0, len(pix_ids), 5):
        pix_rows.append("        " + ", ".join(swift_str(x) for x in pix_ids[i : i + 5]) + ",")
    pix_body = "\n".join(pix_rows)
    return (
        f"{CMIO_BEGIN}\n"
        "    static let allowedBiomes: Set<String> = [\n"
        f"        {min_quoted},\n"
        f"{pix_body}\n"
        "    ]\n"
        "    static let allowedPalettes: Set<String> = [\n"
        f"        {pal_quoted},\n"
        "    ]\n"
        f"{CMIO_END}"
    )


def splice_cmio_file(existing: str, block: str) -> str:
    begin_idx = existing.find(CMIO_BEGIN)
    end_idx = existing.find(CMIO_END)
    if begin_idx < 0 or end_idx < 0 or end_idx < begin_idx:
        raise CodegenError("OwoSpeakCameraExtension/main.swift missing BEGIN/END GENERATED BIOME CATALOG markers")
    return existing[:begin_idx] + block + existing[end_idx + len(CMIO_END) :]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Generate Swift BiomeCatalog data tables from spec/packs/biomes/*/biome.json."
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify generated files are up to date without modifying them (exit 1 on drift).",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=REPO_ROOT,
        help="Repository root path (defaults to parent of scripts/).",
    )
    args = parser.parse_args(argv)

    repo_root = args.repo_root.resolve()
    biomes_dir = repo_root / "spec" / "packs" / "biomes"
    owokit_gen_path = (
        repo_root / "swift" / "owo-sdk" / "Sources" / "OwoKit" / "BiomeCatalog.generated.swift"
    )
    cmio_path = (
        repo_root / "swift" / "owo-speak" / "Sources" / "OwoSpeakCameraExtension" / "main.swift"
    )

    try:
        minimal, schemes, pixel = load_biomes(biomes_dir)
        expected_owokit = render_owokit_generated_swift(minimal, schemes, pixel)
        cmio_existing = cmio_path.read_text(encoding="utf-8")
        expected_cmio = splice_cmio_file(cmio_existing, render_cmio_block(minimal, schemes, pixel))
    except (OSError, KeyError, ValueError, CodegenError) as exc:
        print(f"ERROR: biome catalog codegen failed: {exc}", file=sys.stderr)
        return 1

    if args.check:
        drifted: list[str] = []
        if (
            not owokit_gen_path.is_file()
            or owokit_gen_path.read_text(encoding="utf-8") != expected_owokit
        ):
            drifted.append(str(owokit_gen_path.relative_to(repo_root)))
        if cmio_existing != expected_cmio:
            drifted.append(str(cmio_path.relative_to(repo_root)))
        if drifted:
            print(
                "ERROR: BiomeCatalog drift detected in: "
                + ", ".join(drifted)
                + "\nFix: run `python3 -B scripts/gen_biome_catalog.py`",
                file=sys.stderr,
            )
            return 1
        print(
            f"ok: BiomeCatalog fresh ({len(minimal)} minimal + {len(pixel)} pixel = "
            f"{len(minimal) + len(pixel)} canonical biomes; {len(schemes)} color schemes)"
        )
        return 0

    owokit_gen_path.parent.mkdir(parents=True, exist_ok=True)
    owokit_gen_path.write_text(expected_owokit, encoding="utf-8")
    cmio_path.write_text(expected_cmio, encoding="utf-8")
    print(
        f"generated {owokit_gen_path.relative_to(repo_root)} and synced "
        f"{cmio_path.relative_to(repo_root)} ({len(minimal)} minimal + {len(pixel)} pixel; {len(schemes)} color schemes)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
