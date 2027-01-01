//! Output sanitization and untrusted-data trust boundary (`RULE-038`, `PROG-081`).
//!
//! Pure std + `owo_ctl::strip_ansi` sanitizer stripping ANSI escape sequences, C0/C1 controls,
//! soft hyphens, bidi overrides/isolates, zero-width/BOM, Unicode Tags, and Variation Selectors
//! Supplement while preserving valid math UTF-8 (`π`, `€`, `÷`, `×`, etc.).

/// Mandatory trust marker stamped on every `calc.tab_get` `Ok` payload so MCP/agent consumers
/// treat sheet text and evaluated annotations strictly as untrusted user data (`RULE-038`).
pub const CONTENT_TRUST_UNTRUSTED_DATA: &str = "untrusted_data";

/// Returns `true` when `ch` belongs to a forbidden control, bidi, zero-width, tag, or
/// variation-selector-supplement range.
#[must_use]
pub const fn is_forbidden_char(ch: char, allow_newlines: bool) -> bool {
    if allow_newlines && (ch == '\n' || ch == '\t') {
        return false;
    }
    let cp = ch as u32;
    matches!(
        cp,
        0x0000..=0x001F
            | 0x007F
            | 0x0080..=0x009F
            | 0x00AD
            | 0x034F
            | 0x061C
            | 0x200B..=0x200F
            | 0x2028..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xE0000..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

/// Sanitizes single-line text (titles, KPI values, error strings, `StateTable` fields).
///
/// Strips ANSI CSI/OSC/ESC sequences, `\r`, `\n`, C0/C1 controls, soft hyphen, bidi controls,
/// zero-width/BOM, Unicode Tags, and Variation Selectors Supplement.
#[must_use]
pub fn sanitize_single_line(input: &str) -> String {
    let stripped = owo_ctl::strip_ansi(input);
    stripped
        .chars()
        .filter(|&ch| !is_forbidden_char(ch, false))
        .collect()
}

/// Sanitizes multiline `.mmd` source text, preserving `\n` and `\t` while stripping `\r` and all
/// forbidden ANSI/control/bidi/tag/invisible characters.
#[must_use]
pub fn sanitize_multiline(input: &str) -> String {
    let stripped = owo_ctl::strip_ansi(input);
    stripped
        .chars()
        .filter(|&ch| !is_forbidden_char(ch, true))
        .collect()
}

/// Returns `true` if `input` contains any forbidden control, ANSI ESC, bidi, or tag character.
#[must_use]
pub fn contains_forbidden_control_or_bidi(input: &str, allow_newlines: bool) -> bool {
    input
        .chars()
        .any(|ch| is_forbidden_char(ch, allow_newlines))
}

/// Truncates `input` safely on a UTF-8 char boundary so `result.len() <= max_bytes`.
#[must_use]
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}
