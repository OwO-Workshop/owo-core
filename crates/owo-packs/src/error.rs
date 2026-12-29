use std::fmt;

/// Typed domain errors for pack loading, fail-closed validation, and atomic installation.
#[derive(Debug, Clone, PartialEq)]
pub enum PackError {
    Io {
        path: String,
        message: String,
    },
    SymlinkForbidden {
        path: String,
    },
    PathTraversal {
        path: String,
    },
    NonRegularFile {
        path: String,
    },
    RemoteUrlForbidden {
        location: String,
        value: String,
    },
    MissingManifest {
        dir: String,
    },
    AmbiguousManifest {
        dir: String,
        found: Vec<String>,
    },
    InvalidJson {
        path: String,
        message: String,
    },
    UnsupportedSchema {
        schema: String,
    },
    UnknownField {
        path: String,
        field: String,
    },
    SchemaViolation {
        field: String,
        reason: String,
    },
    SvgSecurityViolation {
        path: String,
        reason: String,
    },
    SvgMissingCrispEdges {
        path: String,
    },
    PngInvalid {
        path: String,
        reason: String,
    },
    PngDecodedRgbaExceeded {
        path: String,
        decoded_bytes: u64,
        max_bytes: u64,
    },
    PngGridMismatch {
        path: String,
        width: u32,
        height: u32,
        frame_w: u32,
        frame_h: u32,
        reason: String,
    },
    LowContrast {
        pair: String,
        ratio: f64,
        min_ratio: f64,
    },
    InvalidColor {
        field: String,
        value: String,
    },
    DeleteHoldTooShort {
        hold_ms: u64,
        min_ms: u64,
    },
    AudioCapViolation {
        field: String,
        reason: String,
    },
    AudioAssetInvalid {
        path: String,
        reason: String,
    },
    FsmCapViolation {
        field: String,
        reason: String,
    },
    FsmReferenceInvalid {
        field: String,
        reason: String,
    },
    PackBudgetExceeded {
        reason: String,
    },
    InstallFailed {
        reason: String,
    },
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => write!(f, "I/O error on '{path}': {message}"),
            Self::SymlinkForbidden { path } => write!(f, "symlink forbidden in pack: '{path}'"),
            Self::PathTraversal { path } => {
                write!(f, "path traversal or unsafe path rejected: '{path}'")
            }
            Self::NonRegularFile { path } => {
                write!(f, "non-regular filesystem entry forbidden: '{path}'")
            }
            Self::RemoteUrlForbidden { location, value } => {
                write!(f, "remote URL forbidden at {location}: '{value}'")
            }
            Self::MissingManifest { dir } => {
                write!(f, "no supported pack manifest found in '{dir}'")
            }
            Self::AmbiguousManifest { dir, found } => {
                write!(f, "ambiguous pack manifests in '{dir}': {}", found.join(", "))
            }
            Self::InvalidJson { path, message } => {
                write!(f, "invalid JSON in '{path}': {message}")
            }
            Self::UnsupportedSchema { schema } => write!(f, "unsupported pack schema '{schema}'"),
            Self::UnknownField { path, field } => {
                write!(f, "unknown field '{field}' at {path} (strict mode)")
            }
            Self::SchemaViolation { field, reason } => {
                write!(f, "schema violation at {field}: {reason}")
            }
            Self::SvgSecurityViolation { path, reason } => {
                write!(f, "SVG security violation in '{path}': {reason}")
            }
            Self::SvgMissingCrispEdges { path } => {
                write!(
                    f,
                    "SVG '{path}' must declare shape-rendering=\"crispEdges\" on root <svg>"
                )
            }
            Self::PngInvalid { path, reason } => write!(f, "invalid PNG '{path}': {reason}"),
            Self::PngDecodedRgbaExceeded {
                path,
                decoded_bytes,
                max_bytes,
            } => write!(
                f,
                "PNG '{path}' decoded RGBA size {decoded_bytes} exceeds cap {max_bytes}"
            ),
            Self::PngGridMismatch {
                path,
                width,
                height,
                frame_w,
                frame_h,
                reason,
            } => write!(
                f,
                "PNG '{path}' ({width}x{height}) violates {frame_w}x{frame_h} sprite grid: {reason}"
            ),
            Self::LowContrast {
                pair,
                ratio,
                min_ratio,
            } => write!(
                f,
                "WCAG AA contrast violation for {pair}: {ratio:.2}:1 < {min_ratio:.1}:1"
            ),
            Self::InvalidColor { field, value } => {
                write!(f, "invalid color at {field}: '{value}'")
            }
            Self::DeleteHoldTooShort { hold_ms, min_ms } => {
                write!(f, "delete_fx.hold_ms {hold_ms} is below floor {min_ms}")
            }
            Self::AudioCapViolation { field, reason } => {
                write!(f, "audio cap violation at {field}: {reason}")
            }
            Self::AudioAssetInvalid { path, reason } => {
                write!(f, "invalid audio asset '{path}': {reason}")
            }
            Self::FsmCapViolation { field, reason } => {
                write!(f, "prop FSM cap violation at {field}: {reason}")
            }
            Self::FsmReferenceInvalid { field, reason } => {
                write!(f, "prop FSM invalid reference at {field}: {reason}")
            }
            Self::PackBudgetExceeded { reason } => write!(f, "pack budget exceeded: {reason}"),
            Self::InstallFailed { reason } => write!(f, "atomic pack install failed: {reason}"),
        }
    }
}

impl std::error::Error for PackError {}

impl PackError {
    /// Formats a Charter §1 3-part plain-English error (`Error` / `Cause` / `Fix`) for user-facing
    /// config validation, Color Scheme Builder UI, CLI, and MCP errors.
    #[must_use]
    pub fn to_three_part_message(&self) -> String {
        match self {
            Self::LowContrast {
                pair,
                ratio,
                min_ratio,
            } => format!(
                "Error: Custom color scheme rejected for low contrast ({pair}). \
                 Cause: Measured WCAG 2.1 contrast ratio is {ratio:.2}:1, below the required {min_ratio:.1}:1 AA minimum. \
                 Fix: Increase brightness separation between foreground and background colors and retry; your previous theme was kept intact."
            ),
            Self::InvalidColor { field, value } => format!(
                "Error: Invalid color value for '{field}'. \
                 Cause: '{value}' is not a valid #RRGGBB, #RRGGBBAA, rgb(), or rgba() CSS color. \
                 Fix: Supply a valid hex or rgb()/rgba() color (for example '#5b8def') and retry."
            ),
            Self::RemoteUrlForbidden { location, value } => format!(
                "Error: Remote URL rejected in '{location}'. \
                 Cause: OwO palettes and packs are strictly offline (Zone B1) and forbid external URLs like '{value}'. \
                 Fix: Replace the URL with a plain local CSS color token and retry."
            ),
            Self::UnknownField { path, field } => format!(
                "Error: Unknown palette token '{field}' at {path}. \
                 Cause: Custom color schemes only accept recognized semantic palette tokens. \
                 Fix: Remove '{field}' or rename it to a supported token (bg, surface, panel, chrome, panel2, term_bg, border, border_hi, text, muted, accent, accent2, ok, warn, err, idle, glow)."
            ),
            Self::SchemaViolation { field, reason } => format!(
                "Error: Invalid palette configuration at '{field}'. \
                 Cause: {reason}. \
                 Fix: Correct '{field}' to match the Biome #1 color scheme contract and retry."
            ),
            Self::InvalidJson { path, message } => format!(
                "Error: Invalid JSON in '{path}'. \
                 Cause: {message}. \
                 Fix: Provide a well-formed JSON object with semantic color tokens and retry."
            ),
            other => format!(
                "Error: Pack or palette validation failed. \
                 Cause: {other}. \
                 Fix: Fix the reported field and retry; Last-Known-Good settings remain active."
            ),
        }
    }
}
