use crate::error::PackError;
use crate::MIN_WCAG_AA_CONTRAST;

const BLACK: Rgba = Rgba {
    r: 0,
    g: 0,
    b: 0,
    a: 1.0,
};
const WHITE: Rgba = Rgba {
    r: 255,
    g: 255,
    b: 255,
    a: 1.0,
};

/// Parsed sRGBA color with channels in `0..=255` and alpha in `0.0..=1.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: f64,
}

impl Rgba {
    /// Converts floating-point alpha (`0.0..=1.0`) to rounded 8-bit alpha (`0..=255`).
    #[must_use]
    pub fn alpha_u8(self) -> u8 {
        (self.a * 255.0).round().clamp(0.0, 255.0) as u8
    }

    /// Returns packed `[r, g, b, a]` 8-bit sRGBA channels.
    #[must_use]
    pub fn to_rgba8(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.alpha_u8()]
    }
}

/// Parses `#RRGGBB`, `#RRGGBBAA`, `rgb(r, g, b)`, or `rgba(r, g, b, a)` matching
/// `biome-pack.schema.json#/$defs/colorValue` strictly (no outer whitespace or exponent syntax).
pub fn parse_color(field: &str, raw: &str) -> Result<Rgba, PackError> {
    if let Some(hex) = raw.strip_prefix('#') {
        if (hex.len() != 6 && hex.len() != 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid_color(field, raw));
        }
        let r = parse_hex_byte(&hex[0..2], field, raw)?;
        let g = parse_hex_byte(&hex[2..4], field, raw)?;
        let b = parse_hex_byte(&hex[4..6], field, raw)?;
        let a = if hex.len() == 8 {
            f64::from(parse_hex_byte(&hex[6..8], field, raw)?) / 255.0
        } else {
            1.0
        };
        return Ok(Rgba { r, g, b, a });
    }

    if let Some(inner) = raw
        .strip_prefix("rgb(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 3 {
            return Err(invalid_color(field, raw));
        }
        let r = parse_u8_strict(parts[0], field, raw)?;
        let g = parse_u8_strict(parts[1], field, raw)?;
        let b = parse_u8_strict(parts[2], field, raw)?;
        return Ok(Rgba { r, g, b, a: 1.0 });
    }

    if let Some(inner) = raw
        .strip_prefix("rgba(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return Err(invalid_color(field, raw));
        }
        let r = parse_u8_strict(parts[0], field, raw)?;
        let g = parse_u8_strict(parts[1], field, raw)?;
        let b = parse_u8_strict(parts[2], field, raw)?;
        let a = parse_alpha_strict(parts[3], field, raw)?;
        return Ok(Rgba { r, g, b, a });
    }

    Err(invalid_color(field, raw))
}

/// Validates a `palette.shadow` value (`"none"` or `<dx>px <dy>px <blur>[px] <color>`).
pub fn validate_shadow(field: &str, raw: &str) -> Result<(), PackError> {
    if raw == "none" {
        return Ok(());
    }
    let mut tokens = raw.split_ascii_whitespace();
    let dx = tokens.next().ok_or_else(|| invalid_color(field, raw))?;
    let dy = tokens.next().ok_or_else(|| invalid_color(field, raw))?;
    let blur = tokens.next().ok_or_else(|| invalid_color(field, raw))?;
    if !is_signed_px(dx) || !is_signed_px(dy) || !is_unsigned_blur(blur) {
        return Err(invalid_color(field, raw));
    }
    let rest: String = tokens.collect::<Vec<_>>().join(" ");
    if rest.is_empty() {
        return Err(invalid_color(field, raw));
    }
    parse_color(field, &rest)?;
    Ok(())
}

/// Computes the WCAG 2.1 contrast ratio between a foreground and background CSS color.
///
/// If the foreground color has `alpha < 1.0`, it is composited over the background color
/// using standard Porter-Duff source-over blending before luminance calculation.
/// If the background color itself has `alpha < 1.0`, returns the minimum (worst-case) contrast
/// ratio across `#000000` and `#ffffff` underlays.
pub fn wcag_contrast_ratio(fg: &str, bg: &str) -> Result<f64, PackError> {
    let fg_c = parse_color("foreground", fg)?;
    let bg_c = parse_color("background", bg)?;
    if bg_c.a < 1.0 {
        let on_black = contrast_ratio_rgba(fg_c, composite_over(bg_c, BLACK));
        let on_white = contrast_ratio_rgba(fg_c, composite_over(bg_c, WHITE));
        return Ok(on_black.min(on_white));
    }
    Ok(contrast_ratio_rgba(fg_c, bg_c))
}

/// Checks that `text` achieves WCAG AA (`>= 4.5:1`) contrast against `bg`, `surface`, `chrome`,
/// and optional `panel`.
///
/// Translucent `bg` is evaluated conservatively against both `#000000` and `#ffffff` underlays
/// so transparent backgrounds cannot bypass WCAG AA contrast checks.
pub fn check_palette_wcag_aa(
    text: &str,
    bg: &str,
    surface: &str,
    chrome: &str,
    panel: Option<&str>,
) -> Result<(), PackError> {
    let text_c = parse_color("palette.text", text)?;
    let bg_c = parse_color("palette.bg", bg)?;
    let surface_c = parse_color("palette.surface", surface)?;
    let chrome_c = parse_color("palette.chrome", chrome)?;
    let panel_c = match panel {
        Some(raw) => Some(parse_color("palette.panel", raw)?),
        None => None,
    };
    check_rgba_wcag_aa(text_c, bg_c, surface_c, chrome_c, panel_c, None, None)
}

/// Checks WCAG 2.1 AA (`>= 4.5:1`) contrast on already-parsed [`Rgba`] tokens for `text` vs
/// `bg`/`surface`/`chrome`/`panel`/`term_bg` plus readable foreground ink (`#000000` or `#ffffff`)
/// on `accent` composited over `bg`.
pub fn check_rgba_wcag_aa(
    text_c: Rgba,
    bg_c: Rgba,
    surface_c: Rgba,
    chrome_c: Rgba,
    panel_c: Option<Rgba>,
    term_bg_c: Option<Rgba>,
    accent_c: Option<Rgba>,
) -> Result<(), PackError> {
    let underlays: &[Rgba] = if bg_c.a < 1.0 {
        &[BLACK, WHITE]
    } else {
        &[BLACK]
    };

    for &underlay in underlays {
        let eff_bg = composite_over(bg_c, underlay);
        let eff_surface = composite_over(surface_c, eff_bg);
        let eff_chrome = composite_over(chrome_c, eff_bg);

        for (pair, backdrop) in [
            ("text/bg", eff_bg),
            ("text/surface", eff_surface),
            ("text/chrome", eff_chrome),
        ] {
            let ratio = contrast_ratio_rgba(text_c, backdrop);
            if ratio < MIN_WCAG_AA_CONTRAST {
                return Err(PackError::LowContrast {
                    pair: pair.to_owned(),
                    ratio,
                    min_ratio: MIN_WCAG_AA_CONTRAST,
                });
            }
        }
        if let Some(pc) = panel_c {
            let eff_panel = composite_over(pc, eff_bg);
            let ratio = contrast_ratio_rgba(text_c, eff_panel);
            if ratio < MIN_WCAG_AA_CONTRAST {
                return Err(PackError::LowContrast {
                    pair: "text/panel".to_owned(),
                    ratio,
                    min_ratio: MIN_WCAG_AA_CONTRAST,
                });
            }
        }
        if let Some(tc) = term_bg_c {
            let eff_term = composite_over(tc, eff_bg);
            let ratio = contrast_ratio_rgba(text_c, eff_term);
            if ratio < MIN_WCAG_AA_CONTRAST {
                return Err(PackError::LowContrast {
                    pair: "text/term_bg".to_owned(),
                    ratio,
                    min_ratio: MIN_WCAG_AA_CONTRAST,
                });
            }
        }
        if let Some(ac) = accent_c {
            let eff_accent = composite_over(ac, eff_bg);
            let best_ink = contrast_ratio_rgba(BLACK, eff_accent)
                .max(contrast_ratio_rgba(WHITE, eff_accent));
            if best_ink < MIN_WCAG_AA_CONTRAST {
                return Err(PackError::LowContrast {
                    pair: "ink/accent".to_owned(),
                    ratio: best_ink,
                    min_ratio: MIN_WCAG_AA_CONTRAST,
                });
            }
        }
    }
    Ok(())
}

/// Computes worst-case WCAG 2.1 contrast ratio directly on packed 8-bit sRGBA colors.
#[must_use]
pub fn wcag_contrast_rgba8(fg: [u8; 4], bg: [u8; 4]) -> f64 {
    let fg_c = Rgba {
        r: fg[0],
        g: fg[1],
        b: fg[2],
        a: f64::from(fg[3]) / 255.0,
    };
    let bg_c = Rgba {
        r: bg[0],
        g: bg[1],
        b: bg[2],
        a: f64::from(bg[3]) / 255.0,
    };
    if bg_c.a < 1.0 {
        let on_black = contrast_ratio_rgba(fg_c, composite_over(bg_c, BLACK));
        let on_white = contrast_ratio_rgba(fg_c, composite_over(bg_c, WHITE));
        return on_black.min(on_white);
    }
    contrast_ratio_rgba(fg_c, bg_c)
}

fn contrast_ratio_rgba(fg: Rgba, bg: Rgba) -> f64 {
    let eff_fg = composite_over(fg, bg);
    let l1 = relative_luminance(eff_fg);
    let l2 = relative_luminance(bg);
    let (lighter, darker) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (lighter + 0.05) / (darker + 0.05)
}

fn composite_over(fg: Rgba, bg: Rgba) -> Rgba {
    if fg.a >= 1.0 {
        return fg;
    }
    let a = fg.a.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    let blend = |f: u8, b: u8| -> u8 {
        ((f64::from(f) * a + f64::from(b) * inv).round()).clamp(0.0, 255.0) as u8
    };
    Rgba {
        r: blend(fg.r, bg.r),
        g: blend(fg.g, bg.g),
        b: blend(fg.b, bg.b),
        a: 1.0,
    }
}

fn relative_luminance(c: Rgba) -> f64 {
    0.2126 * srgb_to_linear(c.r) + 0.7152 * srgb_to_linear(c.g) + 0.0722 * srgb_to_linear(c.b)
}

fn srgb_to_linear(channel: u8) -> f64 {
    let v = f64::from(channel) / 255.0;
    // WCAG 2.1 / IEC 61966-2-1 sRGB linearization threshold.
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn parse_hex_byte(s: &str, field: &str, raw: &str) -> Result<u8, PackError> {
    u8::from_str_radix(s, 16).map_err(|_| invalid_color(field, raw))
}

fn parse_u8_strict(s: &str, field: &str, raw: &str) -> Result<u8, PackError> {
    if s.is_empty() || s.len() > 3 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_color(field, raw));
    }
    // Reject leading zeros on 2-digit/3-digit numbers like "001" except "0" itself, matching schema.
    if s.len() > 1 && s.starts_with('0') && s != "00" {
        return Err(invalid_color(field, raw));
    }
    s.parse::<u8>().map_err(|_| invalid_color(field, raw))
}

/// Strictly matches `1(\.0+)?|0(\.[0-9]+)?|\.[0-9]+`.
fn parse_alpha_strict(s: &str, field: &str, raw: &str) -> Result<f64, PackError> {
    let valid_grammar = if let Some(frac) = s.strip_prefix("1.") {
        !frac.is_empty() && frac.bytes().all(|b| b == b'0')
    } else if s == "1" || s == "0" {
        true
    } else if let Some(frac) = s.strip_prefix("0.") {
        !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit())
    } else if let Some(frac) = s.strip_prefix('.') {
        !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit())
    } else {
        false
    };
    if !valid_grammar {
        return Err(invalid_color(field, raw));
    }
    let val = s.parse::<f64>().map_err(|_| invalid_color(field, raw))?;
    if !val.is_finite() || !(0.0..=1.0).contains(&val) {
        return Err(invalid_color(field, raw));
    }
    Ok(val)
}

fn is_signed_px(tok: &str) -> bool {
    let Some(num) = tok.strip_suffix("px") else {
        return false;
    };
    let digits = num.strip_prefix('-').unwrap_or(num);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn is_unsigned_blur(tok: &str) -> bool {
    let digits = tok.strip_suffix("px").unwrap_or(tok);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn invalid_color(field: &str, raw: &str) -> PackError {
    PackError::InvalidColor {
        field: field.to_owned(),
        value: raw.to_owned(),
    }
}
