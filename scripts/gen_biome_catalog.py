#!/usr/bin/env python3
"""Deterministic Swift BiomeCatalog codegen & drift checker from spec/packs/biomes/*/biome.json.

Single source of truth: spec/packs/biomes/*/biome.json (excluding test fixture starter-temple).
Outputs:
  1. swift/owo-sdk/Sources/OwoKit/BiomeCatalog.swift
  2. Generated allowlist block in swift/owo-speak/Sources/OwoSpeakCameraExtension/main.swift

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
BIOMES_DIR = REPO_ROOT / "spec" / "packs" / "biomes"
OWOKIT_CATALOG_PATH = REPO_ROOT / "swift" / "owo-sdk" / "Sources" / "OwoKit" / "BiomeCatalog.swift"
CMIO_EXT_PATH = (
    REPO_ROOT / "swift" / "owo-speak" / "Sources" / "OwoSpeakCameraExtension" / "main.swift"
)
EXCLUDED_FIXTURE_IDS = {"starter-temple"}
MINIMAL_ORDER = ("slate-dark", "graphite", "paper-light", "nord-clean", "high-contrast")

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


def parse_u8(raw: str, field: str, full: str) -> int:
    if len(raw) > 1 and raw.startswith("0") and raw != "00":
        raise CodegenError(f"invalid channel in {field}: {full!r}")
    val = int(raw, 10)
    if val < 0 or val > 255:
        raise CodegenError(f"out-of-range channel in {field}: {full!r}")
    return val


def parse_color(field: str, raw: str) -> tuple[int, int, int, int]:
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
        af = float(m.group(4))
        if not math.isfinite(af) or af < 0.0 or af > 1.0:
            raise CodegenError(f"invalid alpha in {field}: {raw!r}")
        a = max(0, min(255, round(af * 255.0)))
        return (
            parse_u8(m.group(1), field, raw),
            parse_u8(m.group(2), field, raw),
            parse_u8(m.group(3), field, raw),
            a,
        )
    raise CodegenError(f"invalid color in {field}: {raw!r}")


def srgb_to_linear(channel: int) -> float:
    v = channel / 255.0
    return v / 12.92 if v <= 0.04045 else ((v + 0.055) / 1.055) ** 2.4


def rel_luminance(rgb: tuple[int, int, int]) -> float:
    return (
        0.2126 * srgb_to_linear(rgb[0])
        + 0.7152 * srgb_to_linear(rgb[1])
        + 0.0722 * srgb_to_linear(rgb[2])
    )


def composite_over(
    fg: tuple[int, int, int, int], bg: tuple[int, int, int]
) -> tuple[int, int, int]:
    if fg[3] >= 255:
        return (fg[0], fg[1], fg[2])
    a = fg[3] / 255.0
    inv = 1.0 - a
    return (
        max(0, min(255, round(fg[0] * a + bg[0] * inv))),
        max(0, min(255, round(fg[1] * a + bg[1] * inv))),
        max(0, min(255, round(fg[2] * a + bg[2] * inv))),
    )


def wcag_contrast(fg: tuple[int, int, int, int], bg: tuple[int, int, int]) -> float:
    eff = composite_over(fg, bg)
    l1 = rel_luminance(eff)
    l2 = rel_luminance(bg)
    hi, lo = (l1, l2) if l1 >= l2 else (l2, l1)
    return (hi + 0.05) / (lo + 0.05)


def is_light(rgba: tuple[int, int, int, int]) -> bool:
    return (rgba[0] * 299 + rgba[1] * 587 + rgba[2] * 114) >= 128_000


def swift_str(value: str) -> str:
    escaped = (
        value.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )
    return f'"{escaped}"'


def swift_rgba(rgba: tuple[int, int, int, int]) -> str:
    r, g, b, a = rgba
    if a == 255:
        return f"BiomeRGBA8(r: 0x{r:02X}, g: 0x{g:02X}, b: 0x{b:02X})"
    return f"BiomeRGBA8(r: 0x{r:02X}, g: 0x{g:02X}, b: 0x{b:02X}, a: {a})"


def load_biomes(biomes_dir: Path) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    if not biomes_dir.is_dir():
        raise CodegenError(f"missing biomes directory: {biomes_dir}")

    minimal: list[dict[str, Any]] = []
    pixel: list[dict[str, Any]] = []

    for manifest_path in sorted(biomes_dir.glob("*/biome.json")):
        dir_id = manifest_path.parent.name
        if dir_id in EXCLUDED_FIXTURE_IDS:
            continue
        raw = json.loads(manifest_path.read_text(encoding="utf-8"))
        biome_id = raw["id"]
        if biome_id != dir_id:
            raise CodegenError(f"{manifest_path}: id {biome_id!r} != dir {dir_id!r}")

        mode = raw["mode"]
        chrome_style = raw.get("chrome_style") or ("minimal" if mode == "boring" else "pixel")
        show_habitat = (
            raw["show_habitat"] if "show_habitat" in raw else (chrome_style == "pixel")
        )
        pal = raw["palette"]

        bg = parse_color(f"{biome_id}.palette.bg", pal["bg"])
        surface = parse_color(f"{biome_id}.palette.surface", pal["surface"])
        panel = (
            parse_color(f"{biome_id}.palette.panel", pal["panel"])
            if "panel" in pal
            else surface
        )
        chrome = parse_color(f"{biome_id}.palette.chrome", pal["chrome"])
        panel2 = (
            parse_color(f"{biome_id}.palette.panel2", pal["panel2"])
            if "panel2" in pal
            else chrome
        )
        term_bg = (
            parse_color(f"{biome_id}.palette.term_bg", pal["term_bg"])
            if "term_bg" in pal
            else bg
        )
        border = parse_color(f"{biome_id}.palette.border", pal["border"])
        accent = parse_color(f"{biome_id}.palette.accent", pal["accent"])
        border_hi = (
            parse_color(f"{biome_id}.palette.border_hi", pal["border_hi"])
            if "border_hi" in pal
            else accent
        )
        text = parse_color(f"{biome_id}.palette.text", pal["text"])
        muted = parse_color(f"{biome_id}.palette.muted", pal["muted"])
        accent2 = (
            parse_color(f"{biome_id}.palette.accent2", pal["accent2"])
            if "accent2" in pal
            else accent
        )
        ok = parse_color(f"{biome_id}.palette.ok", pal["ok"]) if "ok" in pal else FALLBACK_OK
        warn = (
            parse_color(f"{biome_id}.palette.warn", pal["warn"])
            if "warn" in pal
            else FALLBACK_WARN
        )
        err = (
            parse_color(f"{biome_id}.palette.err", pal["err"])
            if "err" in pal
            else FALLBACK_ERR
        )
        idle = parse_color(f"{biome_id}.palette.idle", pal["idle"]) if "idle" in pal else muted
        glow = parse_color(f"{biome_id}.palette.glow", pal["glow"])

        # Enforce WCAG AA (>= 4.5:1) identically to crates/owo-packs.
        eff_bg = composite_over(bg, (0, 0, 0))
        for pair_name, layer in (
            ("text/bg", eff_bg),
            ("text/surface", composite_over(surface, eff_bg)),
            ("text/panel", composite_over(panel, eff_bg)),
            ("text/chrome", composite_over(chrome, eff_bg)),
        ):
            ratio = wcag_contrast(text, layer)
            if ratio < 4.5:
                raise CodegenError(
                    f"{biome_id}: WCAG AA violation for {pair_name}: {ratio:.2f}:1 < 4.5:1"
                )

        border_width = raw.get("frame_style", {}).get("border_width")
        border_px = (
            float(max(1, min(4, int(border_width))))
            if border_width is not None
            else (2.0 if chrome_style == "pixel" else 1.0)
        )

        tag = raw.get("tag")
        if not tag:
            preset = raw.get("backdrop_fx", {}).get("preset")
            if preset:
                tag = str(preset).upper()
            else:
                tag = "CUSTOM BIOME" if chrome_style == "pixel" else "CUSTOM MINIMAL"

        entry = {
            "id": biome_id,
            "name": raw["name"],
            "short_label": raw.get("short_label") or raw["name"],
            "tag": tag,
            "chrome_style": chrome_style,
            "show_habitat": bool(show_habitat),
            "palette": {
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
                "glow": glow,
                "border_px": border_px,
                "is_light": is_light(bg),
            },
        }
        if chrome_style == "minimal":
            minimal.append(entry)
        else:
            pixel.append(entry)

    order_rank = {bid: idx for idx, bid in enumerate(MINIMAL_ORDER)}
    minimal.sort(key=lambda e: (order_rank.get(e["id"], len(MINIMAL_ORDER)), e["id"]))
    pixel.sort(key=lambda e: e["id"])
    return minimal, pixel


def render_descriptor_swift(entry: dict[str, Any]) -> str:
    p = entry["palette"]
    chrome = ".minimal" if entry["chrome_style"] == "minimal" else ".pixel"
    show_hab = "true" if entry["show_habitat"] else "false"
    light = "true" if p["is_light"] else "false"
    return "\n".join(
        [
            "        BiomeDescriptor(",
            f"            id: {swift_str(entry['id'])},",
            f"            name: {swift_str(entry['name'])},",
            f"            shortLabel: {swift_str(entry['short_label'])},",
            f"            tag: {swift_str(entry['tag'])},",
            f"            chromeStyle: {chrome},",
            f"            showHabitat: {show_hab},",
            "            palette: BiomePaletteTokens(",
            f"                bg: {swift_rgba(p['bg'])},",
            f"                surface: {swift_rgba(p['surface'])},",
            f"                panel: {swift_rgba(p['panel'])},",
            f"                panel2: {swift_rgba(p['panel2'])},",
            f"                chrome: {swift_rgba(p['chrome'])},",
            f"                termBg: {swift_rgba(p['term_bg'])},",
            f"                border: {swift_rgba(p['border'])},",
            f"                borderHi: {swift_rgba(p['border_hi'])},",
            f"                text: {swift_rgba(p['text'])},",
            f"                muted: {swift_rgba(p['muted'])},",
            f"                accent: {swift_rgba(p['accent'])},",
            f"                accent2: {swift_rgba(p['accent2'])},",
            f"                ok: {swift_rgba(p['ok'])},",
            f"                warn: {swift_rgba(p['warn'])},",
            f"                err: {swift_rgba(p['err'])},",
            f"                idle: {swift_rgba(p['idle'])},",
            f"                glow: {swift_rgba(p['glow'])},",
            f"                borderPx: {p['border_px']:.1f},",
            f"                isLight: {light}",
            "            )",
            "        ),",
        ]
    )


def render_owokit_swift(
    minimal: list[dict[str, Any]], pixel: list[dict[str, Any]]
) -> str:
    minimal_blocks = "\n".join(render_descriptor_swift(e) for e in minimal)
    pixel_blocks = "\n".join(render_descriptor_swift(e) for e in pixel)
    return f'''// GENERATED FILE — DO NOT EDIT BY HAND.
// Source of truth: spec/packs/biomes/*/biome.json
// Regenerate with: python3 -B scripts/gen_biome_catalog.py

import Darwin
import Foundation

/// 8-bit sRGBA color token shared across OwO Swift surfaces (`OwoKit.BiomeCatalog`).
public struct BiomeRGBA8: Sendable, Equatable, Hashable, Codable {{
    public let r: UInt8
    public let g: UInt8
    public let b: UInt8
    public let a: UInt8

    public init(r: UInt8, g: UInt8, b: UInt8, a: UInt8 = 255) {{
        self.r = r
        self.g = g
        self.b = b
        self.a = a
    }}

    public func withAlpha(_ alpha: UInt8) -> BiomeRGBA8 {{
        BiomeRGBA8(r: r, g: g, b: b, a: alpha)
    }}

    public func scaledAlpha(_ factor: Double) -> BiomeRGBA8 {{
        let clamped = min(max(factor, 0.0), 1.0)
        let scaled = UInt8((Double(a) * clamped).rounded())
        return BiomeRGBA8(r: r, g: g, b: b, a: scaled)
    }}

    /// WCAG 2.1 relative luminance for opaque sRGB channels.
    public var relativeLuminance: Double {{
        func linear(_ byte: UInt8) -> Double {{
            let v = Double(byte) / 255.0
            return v <= 0.04045 ? v / 12.92 : pow((v + 0.055) / 1.055, 2.4)
        }}
        return 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }}

    /// Alpha-composites `self` over opaque `background` via Porter-Duff source-over.
    public func composited(over background: BiomeRGBA8) -> BiomeRGBA8 {{
        if a == 255 {{ return self }}
        let alpha = Double(a) / 255.0
        let inv = 1.0 - alpha
        func blend(_ fg: UInt8, _ bg: UInt8) -> UInt8 {{
            UInt8(min(max((Double(fg) * alpha + Double(bg) * inv).rounded(), 0.0), 255.0))
        }}
        return BiomeRGBA8(
            r: blend(r, background.r),
            g: blend(g, background.g),
            b: blend(b, background.b),
            a: 255
        )
    }}

    /// WCAG 2.1 contrast ratio between `self` (foreground) and `other` (background).
    public func wcagContrast(with other: BiomeRGBA8) -> Double {{
        let effFg = composited(over: other)
        let l1 = effFg.relativeLuminance
        let l2 = other.relativeLuminance
        return (max(l1, l2) + 0.05) / (min(l1, l2) + 0.05)
    }}

    /// High-contrast ink (`#000000` or `#FFFFFF`) maximizing contrast against `self`.
    public var contrastingInk: BiomeRGBA8 {{
        let black = BiomeRGBA8(r: 0, g: 0, b: 0)
        let white = BiomeRGBA8(r: 255, g: 255, b: 255)
        return wcagContrast(with: black) > wcagContrast(with: white) ? black : white
    }}

    /// Perceptual BT.601 brightness (`0...255`).
    public var perceptualLuma: Double {{
        0.299 * Double(r) + 0.587 * Double(g) + 0.114 * Double(b)
    }}

    /// Returns `true` when perceptual BT.601 luminance is light (`>= 128`).
    public var isLight: Bool {{
        (UInt32(r) * 299 + UInt32(g) * 587 + UInt32(b) * 114) >= 128_000
    }}

    /// Strictly parses `#RRGGBB`, `#RRGGBBAA`, `rgb(r, g, b)`, or `rgba(r, g, b, a)` matching
    /// `biome-pack.schema.json#/$defs/colorValue` and `owo-packs::parse_color`.
    public static func parse(_ raw: String) -> BiomeRGBA8? {{
        if raw.hasPrefix("#") {{
            let hex = String(raw.dropFirst())
            guard (hex.count == 6 || hex.count == 8),
                  hex.unicodeScalars.allSatisfy({{
                      ("0"..."9").contains($0)
                          || ("a"..."f").contains($0)
                          || ("A"..."F").contains($0)
                  }})
            else {{
                return nil
            }}
            let bytes = Array(hex)
            func byteAt(_ idx: Int) -> UInt8? {{
                UInt8(String(bytes[idx...(idx + 1)]), radix: 16)
            }}
            guard let r = byteAt(0), let g = byteAt(2), let b = byteAt(4) else {{ return nil }}
            let a: UInt8
            if bytes.count == 8 {{
                guard let parsedA = byteAt(6) else {{ return nil }}
                a = parsedA
            }} else {{
                a = 255
            }}
            return BiomeRGBA8(r: r, g: g, b: b, a: a)
        }}

        func parseStrictU8(_ token: Substring) -> UInt8? {{
            let s = token.trimmingCharacters(in: .whitespaces)
            guard !s.isEmpty, s.count <= 3,
                  s.unicodeScalars.allSatisfy({{ ("0"..."9").contains($0) }})
            else {{
                return nil
            }}
            if s.count > 1, s.hasPrefix("0"), s != "00" {{ return nil }}
            return UInt8(s)
        }}

        func parseStrictAlpha(_ token: Substring) -> UInt8? {{
            let s = token.trimmingCharacters(in: .whitespaces)
            let valid: Bool
            if s == "1" || s == "0" {{
                valid = true
            }} else if s.hasPrefix("1.") {{
                let frac = s.dropFirst(2)
                valid = !frac.isEmpty && frac.unicodeScalars.allSatisfy({{ $0 == "0" }})
            }} else if s.hasPrefix("0.") {{
                let frac = s.dropFirst(2)
                valid = !frac.isEmpty && frac.unicodeScalars.allSatisfy({{ ("0"..."9").contains($0) }})
            }} else if s.hasPrefix(".") {{
                let frac = s.dropFirst(1)
                valid = !frac.isEmpty && frac.unicodeScalars.allSatisfy({{ ("0"..."9").contains($0) }})
            }} else {{
                valid = false
            }}
            guard valid, let v = Double(s), v.isFinite, v >= 0.0, v <= 1.0 else {{ return nil }}
            return UInt8(min(max((v * 255.0).rounded(), 0.0), 255.0))
        }}

        if raw.hasPrefix("rgb("), raw.hasSuffix(")") {{
            let inner = raw.dropFirst(4).dropLast(1)
            let parts = inner.split(separator: ",", omittingEmptySubsequences: false)
            guard parts.count == 3,
                  let r = parseStrictU8(parts[0]),
                  let g = parseStrictU8(parts[1]),
                  let b = parseStrictU8(parts[2])
            else {{
                return nil
            }}
            return BiomeRGBA8(r: r, g: g, b: b, a: 255)
        }}

        if raw.hasPrefix("rgba("), raw.hasSuffix(")") {{
            let inner = raw.dropFirst(5).dropLast(1)
            let parts = inner.split(separator: ",", omittingEmptySubsequences: false)
            guard parts.count == 4,
                  let r = parseStrictU8(parts[0]),
                  let g = parseStrictU8(parts[1]),
                  let b = parseStrictU8(parts[2]),
                  let a = parseStrictAlpha(parts[3])
            else {{
                return nil
            }}
            return BiomeRGBA8(r: r, g: g, b: b, a: a)
        }}

        return nil
    }}
}}

/// Chrome style derived from `owo.biome-pack.v1/v2` (`minimal` vs `pixel`).
public enum BiomeChromeStyle: String, Sendable, Equatable, Hashable, Codable {{
    case minimal = "minimal"
    case pixel = "pixel"

    public var usesPixelChrome: Bool {{ self == .pixel }}
    public var speakSkinSlug: String {{ self == .pixel ? "pixel-biome" : "native-minimal" }}
    public var wireDisplayMode: String {{ self == .pixel ? "fun" : "boring" }}
}}

/// Complete resolved RGBA8 token set for any shipped or custom `BiomePack`.
public struct BiomePaletteTokens: Sendable, Equatable, Hashable, Codable {{
    public let bg: BiomeRGBA8
    public let surface: BiomeRGBA8
    public let panel: BiomeRGBA8
    public let panel2: BiomeRGBA8
    public let chrome: BiomeRGBA8
    public let termBg: BiomeRGBA8
    public let border: BiomeRGBA8
    public let borderHi: BiomeRGBA8
    public let text: BiomeRGBA8
    public let muted: BiomeRGBA8
    public let accent: BiomeRGBA8
    public let accent2: BiomeRGBA8
    public let ok: BiomeRGBA8
    public let warn: BiomeRGBA8
    public let err: BiomeRGBA8
    public let idle: BiomeRGBA8
    public let glow: BiomeRGBA8
    public let borderPx: Double
    public let isLight: Bool

    public init(
        bg: BiomeRGBA8,
        surface: BiomeRGBA8,
        panel: BiomeRGBA8,
        panel2: BiomeRGBA8,
        chrome: BiomeRGBA8,
        termBg: BiomeRGBA8,
        border: BiomeRGBA8,
        borderHi: BiomeRGBA8,
        text: BiomeRGBA8,
        muted: BiomeRGBA8,
        accent: BiomeRGBA8,
        accent2: BiomeRGBA8,
        ok: BiomeRGBA8,
        warn: BiomeRGBA8,
        err: BiomeRGBA8,
        idle: BiomeRGBA8,
        glow: BiomeRGBA8,
        borderPx: Double,
        isLight: Bool
    ) {{
        self.bg = bg
        self.surface = surface
        self.panel = panel
        self.panel2 = panel2
        self.chrome = chrome
        self.termBg = termBg
        self.border = border
        self.borderHi = borderHi
        self.text = text
        self.muted = muted
        self.accent = accent
        self.accent2 = accent2
        self.ok = ok
        self.warn = warn
        self.err = err
        self.idle = idle
        self.glow = glow
        self.borderPx = borderPx
        self.isLight = isLight
    }}

    public var accentInk: BiomeRGBA8 {{
        accent.contrastingInk
    }}

    public func labelInk(_ token: BiomeRGBA8, on fill: BiomeRGBA8) -> BiomeRGBA8 {{
        token.wcagContrast(with: fill) >= 4.5 ? token : text
    }}
}}

/// Canonical metadata and resolved palette for a single shipped or custom biome pack.
public struct BiomeDescriptor: Sendable, Equatable, Hashable, Codable {{
    public let id: String
    public let name: String
    public let shortLabel: String
    public let tag: String
    public let chromeStyle: BiomeChromeStyle
    public let showHabitat: Bool
    public let palette: BiomePaletteTokens

    public init(
        id: String,
        name: String,
        shortLabel: String,
        tag: String,
        chromeStyle: BiomeChromeStyle,
        showHabitat: Bool,
        palette: BiomePaletteTokens
    ) {{
        self.id = id
        self.name = name
        self.shortLabel = shortLabel
        self.tag = tag
        self.chromeStyle = chromeStyle
        self.showHabitat = showHabitat
        self.palette = palette
    }}

    public var isMinimal: Bool {{ chromeStyle == .minimal }}
    public var isPixel: Bool {{ chromeStyle == .pixel }}
    public var isLight: Bool {{ palette.isLight }}
}}

/// Single authoritative Swift biome catalog generated from `spec/packs/biomes/*/biome.json`
/// plus fail-closed disk loader for custom `$OWO_HOME/packs/biomes/*/biome.json` packs.
public struct BiomeCatalog: Sendable, Equatable {{
    public static let defaultBiomeID = "slate-dark"
    public static let defaultPixelBiomeID = "ancient-temple"
    public static let minWcagAAContrast: Double = 4.5
    public static let maxManifestBytes: Int = 1_048_576

    public static let canonicalMinimal: [BiomeDescriptor] = [
{minimal_blocks}
    ]

    public static let canonicalPixel: [BiomeDescriptor] = [
{pixel_blocks}
    ]

    public static let canonicalAll: [BiomeDescriptor] = canonicalMinimal + canonicalPixel
    public static let canonicalMinimalIDs: [String] = canonicalMinimal.map(\\.id)
    public static let canonicalPixelIDs: [String] = canonicalPixel.map(\\.id)
    public static let canonicalIDs: [String] = canonicalAll.map(\\.id)
    public static let canonicalMinimalIDSet: Set<String> = Set(canonicalMinimalIDs)
    public static let canonicalPixelIDSet: Set<String> = Set(canonicalPixelIDs)
    public static let canonicalIDSet: Set<String> = Set(canonicalIDs)

    /// Immutable built-in canonical catalog (all shipped minimal + pixel packs).
    public static let shared = BiomeCatalog(customDescriptors: [])

    public let descriptors: [BiomeDescriptor]
    private let byID: [String: BiomeDescriptor]

    public init(customDescriptors: [BiomeDescriptor] = []) {{
        var mergedByID: [String: BiomeDescriptor] = [:]
        var ordered: [BiomeDescriptor] = []

        for desc in Self.canonicalAll {{
            mergedByID[desc.id] = desc
            ordered.append(desc)
        }}

        var extraMinimal: [BiomeDescriptor] = []
        var extraPixel: [BiomeDescriptor] = []
        for custom in customDescriptors {{
            let key = custom.id.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            guard Self.isValidBiomeSlug(key) else {{ continue }}
            if let existingIdx = ordered.firstIndex(where: {{ $0.id == key }}) {{
                ordered[existingIdx] = custom
                mergedByID[key] = custom
            }} else if mergedByID[key] == nil {{
                mergedByID[key] = custom
                if custom.isMinimal {{
                    extraMinimal.append(custom)
                }} else {{
                    extraPixel.append(custom)
                }}
            }}
        }}
        extraMinimal.sort {{ $0.id < $1.id }}
        extraPixel.sort {{ $0.id < $1.id }}

        let minimalPart = ordered.filter(\\.isMinimal) + extraMinimal
        let pixelPart = ordered.filter(\\.isPixel) + extraPixel
        self.descriptors = minimalPart + pixelPart
        self.byID = mergedByID
    }}

    public var minimalDescriptors: [BiomeDescriptor] {{ descriptors.filter(\\.isMinimal) }}
    public var pixelDescriptors: [BiomeDescriptor] {{ descriptors.filter(\\.isPixel) }}
    public var minimalIDs: [String] {{ minimalDescriptors.map(\\.id) }}
    public var pixelIDs: [String] {{ pixelDescriptors.map(\\.id) }}
    public var allIDs: [String] {{ descriptors.map(\\.id) }}

    /// Validates a biome slug strictly against `^[a-z0-9][a-z0-9_-]{{1,31}}$`.
    public static func isValidBiomeSlug(_ raw: String) -> Bool {{
        let scalars = Array(raw.unicodeScalars)
        guard scalars.count >= 2, scalars.count <= 32 else {{ return false }}
        let first = scalars[0]
        guard ("a"..."z").contains(first) || ("0"..."9").contains(first) else {{ return false }}
        return scalars.allSatisfy {{
            ("a"..."z").contains($0) || ("0"..."9").contains($0) || $0 == "_" || $0 == "-"
        }}
    }}

    /// Maps ergonomic aliases (e.g. `"hc"`, `"default"`, `"temple"`) to canonical biome IDs.
    public static func resolveAlias(_ raw: String?) -> String? {{
        guard let raw else {{ return nil }}
        let normalized = raw
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
            .replacingOccurrences(of: "_", with: "-")
        if canonicalIDSet.contains(normalized) {{
            return normalized
        }}
        switch normalized {{
        case "default", "slate", "slate-enterprise": return "slate-dark"
        case "paper", "light": return "paper-light"
        case "nord", "arctic": return "nord-clean"
        case "hc": return "high-contrast"
        case "temple", "desert": return "ancient-temple"
        case "studio": return "cozy-studio"
        case "underwater", "ocean", "sea", "reef": return "deep-ocean"
        case "cherry-blossom", "sakura": return "sakura-shrine"
        case "cyberpunk", "retro-arcade", "arcade", "neon", "synthwave": return "cyber-arcade"
        case "forest": return "enchanted-forest"
        case "july-4", "4th-of-july", "july4": return "fourth-of-july"
        case "xmas": return "christmas"
        case "spooky": return "halloween"
        default: return nil
        }}
    }}

    /// Exact normalized lookup against canonical + loaded custom biome packs.
    public func descriptor(for rawID: String?) -> BiomeDescriptor? {{
        guard let rawID else {{ return nil }}
        let normalized = rawID.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !normalized.isEmpty else {{ return nil }}
        return byID[normalized]
    }}

    /// Resolves `rawID` (custom packs first, then canonical packs, then optional aliases,
    /// falling back to `slate-dark`).
    public func resolve(_ rawID: String?, allowAliases: Bool = false) -> BiomeDescriptor {{
        if let direct = descriptor(for: rawID) {{
            return direct
        }}
        if allowAliases, let aliased = Self.resolveAlias(rawID), let found = byID[aliased] {{
            return found
        }}
        return byID[Self.defaultBiomeID] ?? Self.canonicalMinimal[0]
    }}

    public func contains(_ rawID: String) -> Bool {{
        descriptor(for: rawID) != nil
    }}

    public func isMinimal(_ rawID: String) -> Bool {{
        descriptor(for: rawID)?.isMinimal ?? false
    }}

    public func isPixel(_ rawID: String) -> Bool {{
        descriptor(for: rawID)?.isPixel ?? false
    }}

    public func displayName(for rawID: String) -> String {{
        descriptor(for: rawID)?.name ?? rawID
    }}

    public func skinSlug(for rawID: String) -> String {{
        (descriptor(for: rawID)?.chromeStyle ?? .minimal).speakSkinSlug
    }}

    /// Resolves `$OWO_HOME` or `~/.owo` without hardcoding machine-specific paths.
    public static func defaultOwoHome(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {{
        if let raw = environment["OWO_HOME"]?.trimmingCharacters(in: .whitespacesAndNewlines),
           !raw.isEmpty
        {{
            return URL(fileURLWithPath: raw, isDirectory: true)
        }}
        return FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".owo", isDirectory: true)
    }}

    /// Loads canonical shipped biomes plus validated custom user biome packs from
    /// `<owoHome>/packs/biomes/*/biome.json` and `<owoHome>/buddy/products/mux/*/biome.json`.
    public static func load(
        owoHome: URL? = nil,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> BiomeCatalog {{
        let home = owoHome ?? defaultOwoHome(environment: environment)
        let scanRoots = [
            home.appendingPathComponent("buddy/products/mux", isDirectory: true),
            home.appendingPathComponent("packs/biomes", isDirectory: true),
        ]
        var custom: [BiomeDescriptor] = []
        let fm = FileManager.default
        for root in scanRoots {{
            guard (try? SafePathPolicy.refuseSymlinksOnAncestors(root.path)) != nil else {{
                continue
            }}
            var isDir: ObjCBool = false
            guard fm.fileExists(atPath: root.path, isDirectory: &isDir), isDir.boolValue else {{
                continue
            }}
            guard let children = try? fm.contentsOfDirectory(
                at: root,
                includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey],
                options: [.skipsHiddenFiles]
            ) else {{
                continue
            }}
            for dir in children.sorted(by: {{ $0.lastPathComponent < $1.lastPathComponent }}) {{
                if let desc = loadCustomBiomePack(at: dir), !Self.canonicalIDSet.contains(desc.id) {{
                    custom.append(desc)
                }}
            }}
        }}
        return BiomeCatalog(customDescriptors: custom)
    }}

    /// Fail-closed loader for a single `<dir>/biome.json` pack (`O_NOFOLLOW`, zero symlinks,
    /// strict color grammar, WCAG AA `>= 4.5:1` contrast, and schema check).
    public static func loadCustomBiomePack(at directory: URL) -> BiomeDescriptor? {{
        guard (try? SafePathPolicy.refuseSymlinksOnAncestors(directory.path)) != nil else {{
            return nil
        }}
        let manifestURL = directory.appendingPathComponent("biome.json", isDirectory: false)
        guard (try? SafePathPolicy.refuseSymlinksOnAncestors(manifestURL.path)) != nil else {{
            return nil
        }}
        let fd = Darwin.open(manifestURL.path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else {{ return nil }}
        defer {{ Darwin.close(fd) }}

        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0,
              (st.st_mode & S_IFMT) == S_IFREG,
              st.st_size > 0,
              st.st_size <= maxManifestBytes
        else {{
            return nil
        }}

        var data = Data(count: Int(st.st_size))
        let readCount = data.withUnsafeMutableBytes {{ buf -> Int in
            guard let base = buf.baseAddress else {{ return -1 }}
            var total = 0
            while total < buf.count {{
                let n = Darwin.read(fd, base.advanced(by: total), buf.count - total)
                if n < 0 {{
                    if errno == EINTR {{ continue }}
                    return -1
                }}
                if n == 0 {{ break }}
                total += n
            }}
            return total
        }}
        guard readCount == Int(st.st_size) else {{ return nil }}
        return parseBiomeManifestData(data)
    }}

    /// Parses and validates a `owo.biome-pack.v1/v2` JSON payload into a `BiomeDescriptor`.
    public static func parseBiomeManifestData(_ data: Data) -> BiomeDescriptor? {{
        guard !data.isEmpty, data.count <= maxManifestBytes else {{ return nil }}
        guard let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else {{
            return nil
        }}
        guard let schema = obj["schema"] as? String,
              schema == "owo.biome-pack.v1" || schema == "owo.biome-pack.v2",
              let rawID = obj["id"] as? String,
              isValidBiomeSlug(rawID),
              let name = obj["name"] as? String,
              !name.isEmpty, name.count <= 48,
              let mode = obj["mode"] as? String,
              mode == "boring" || mode == "pixel",
              let pal = obj["palette"] as? [String: Any]
        else {{
            return nil
        }}

        let chromeStyle: BiomeChromeStyle
        if let rawChrome = obj["chrome_style"] as? String {{
            guard let parsed = BiomeChromeStyle(rawValue: rawChrome) else {{ return nil }}
            if (mode == "boring" && parsed != .minimal) || (mode == "pixel" && parsed != .pixel) {{
                return nil
            }}
            chromeStyle = parsed
        }} else {{
            chromeStyle = mode == "boring" ? .minimal : .pixel
        }}

        let showHabitat: Bool
        if let explicitShow = obj["show_habitat"] as? Bool {{
            showHabitat = explicitShow
        }} else {{
            showHabitat = chromeStyle == .pixel
        }}

        func reqColor(_ key: String) -> BiomeRGBA8? {{
            guard let s = pal[key] as? String else {{ return nil }}
            return BiomeRGBA8.parse(s)
        }}
        func optColor(_ key: String, fallback: BiomeRGBA8) -> BiomeRGBA8? {{
            guard let raw = pal[key] else {{ return fallback }}
            guard let s = raw as? String else {{ return nil }}
            return BiomeRGBA8.parse(s)
        }}

        guard let bg = reqColor("bg"),
              let surface = reqColor("surface"),
              let panel = optColor("panel", fallback: surface),
              let chrome = reqColor("chrome"),
              let panel2 = optColor("panel2", fallback: chrome),
              let termBg = optColor("term_bg", fallback: bg),
              let border = reqColor("border"),
              let accent = reqColor("accent"),
              let borderHi = optColor("border_hi", fallback: accent),
              let text = reqColor("text"),
              let muted = reqColor("muted"),
              let accent2 = optColor("accent2", fallback: accent),
              let ok = optColor("ok", fallback: BiomeRGBA8(r: 0x34, g: 0xD3, b: 0x99)),
              let warn = optColor("warn", fallback: BiomeRGBA8(r: 0xF5, g: 0x9E, b: 0x0B)),
              let err = optColor("err", fallback: BiomeRGBA8(r: 0xF8, g: 0x71, b: 0x71)),
              let idle = optColor("idle", fallback: muted),
              let glow = reqColor("glow")
        else {{
            return nil
        }}

        // WCAG AA (>= 4.5:1) fail-closed check matching owo-packs.
        let black = BiomeRGBA8(r: 0, g: 0, b: 0)
        let white = BiomeRGBA8(r: 255, g: 255, b: 255)
        let underlays = bg.a < 255 ? [black, white] : [black]
        for underlay in underlays {{
            let effBg = bg.composited(over: underlay)
            let layers = [
                effBg,
                surface.composited(over: effBg),
                panel.composited(over: effBg),
                chrome.composited(over: effBg),
            ]
            for layer in layers where text.wcagContrast(with: layer) < minWcagAAContrast {{
                return nil
            }}
        }}

        var borderPx: Double = chromeStyle == .pixel ? 2.0 : 1.0
        if let frameStyle = obj["frame_style"] as? [String: Any],
           let bwNum = frameStyle["border_width"] as? NSNumber
        {{
            let bw = bwNum.intValue
            guard bw >= 1, bw <= 4 else {{ return nil }}
            borderPx = Double(bw)
        }}

        let shortLabel = (obj["short_label"] as? String).flatMap {{ $0.isEmpty ? nil : $0 }} ?? name
        let tag: String
        if let explicitTag = obj["tag"] as? String, !explicitTag.isEmpty {{
            tag = explicitTag
        }} else if let fx = obj["backdrop_fx"] as? [String: Any],
                  let preset = fx["preset"] as? String, !preset.isEmpty
        {{
            tag = preset.uppercased()
        }} else {{
            tag = chromeStyle == .pixel ? "CUSTOM BIOME" : "CUSTOM MINIMAL"
        }}

        return BiomeDescriptor(
            id: rawID,
            name: name,
            shortLabel: shortLabel,
            tag: tag,
            chromeStyle: chromeStyle,
            showHabitat: showHabitat,
            palette: BiomePaletteTokens(
                bg: bg,
                surface: surface,
                panel: panel,
                panel2: panel2,
                chrome: chrome,
                termBg: termBg,
                border: border,
                borderHi: borderHi,
                text: text,
                muted: muted,
                accent: accent,
                accent2: accent2,
                ok: ok,
                warn: warn,
                err: err,
                idle: idle,
                glow: glow,
                borderPx: borderPx,
                isLight: bg.isLight
            )
        )
    }}
}}
'''


def render_cmio_block(
    minimal: list[dict[str, Any]], pixel: list[dict[str, Any]]
) -> str:
    min_ids = ", ".join(swift_str(e["id"]) for e in minimal)
    pix_ids = [swift_str(e["id"]) for e in pixel]
    pix_lines: list[str] = []
    for i in range(0, len(pix_ids), 5):
        pix_lines.append("        " + ", ".join(pix_ids[i : i + 5]) + ",")
    return "\n".join(
        [
            CMIO_BEGIN,
            "    static let allowedBiomes: Set<String> = [",
            f"        {min_ids},",
            *pix_lines,
            "    ]",
            "    static let allowedPalettes: Set<String> = [",
            f"        {min_ids},",
            "    ]",
            CMIO_END,
        ]
    )


def splice_cmio_file(existing: str, block: str) -> str:
    start_idx = existing.find(CMIO_BEGIN)
    end_idx = existing.find(CMIO_END)
    if start_idx == -1 or end_idx == -1 or end_idx < start_idx:
        raise CodegenError(
            f"{CMIO_EXT_PATH}: missing generated block markers '{CMIO_BEGIN}' .. '{CMIO_END}'"
        )
    end_after = end_idx + len(CMIO_END)
    return existing[:start_idx] + block + existing[end_after:]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Generate and verify OwoKit BiomeCatalog.swift from spec/packs/biomes/*/biome.json."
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
    owokit_path = repo_root / "swift" / "owo-sdk" / "Sources" / "OwoKit" / "BiomeCatalog.swift"
    cmio_path = (
        repo_root / "swift" / "owo-speak" / "Sources" / "OwoSpeakCameraExtension" / "main.swift"
    )

    try:
        minimal, pixel = load_biomes(biomes_dir)
        expected_owokit = render_owokit_swift(minimal, pixel)
        cmio_existing = cmio_path.read_text(encoding="utf-8")
        expected_cmio = splice_cmio_file(cmio_existing, render_cmio_block(minimal, pixel))
    except (OSError, KeyError, ValueError, CodegenError) as exc:
        print(f"ERROR: biome catalog codegen failed: {exc}", file=sys.stderr)
        return 1

    if args.check:
        drifted: list[str] = []
        if not owokit_path.is_file() or owokit_path.read_text(encoding="utf-8") != expected_owokit:
            drifted.append(str(owokit_path.relative_to(repo_root)))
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
            f"{len(minimal) + len(pixel)} canonical biomes)"
        )
        return 0

    owokit_path.parent.mkdir(parents=True, exist_ok=True)
    owokit_path.write_text(expected_owokit, encoding="utf-8")
    cmio_path.write_text(expected_cmio, encoding="utf-8")
    print(
        f"generated {owokit_path.relative_to(repo_root)} and synced "
        f"{cmio_path.relative_to(repo_root)} ({len(minimal)} minimal + {len(pixel)} pixel)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
