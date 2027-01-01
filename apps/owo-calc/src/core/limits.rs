//! Single source of truth for OwO Calc resource, evaluation, and protocol caps (`PROG-051`).

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum UTF-8 byte length of a single `.mmd` tab (`64 KiB`).
///
/// Fits comfortably inside `owo-ctl`'s `256 KiB` `MAX_FRAME_BYTES` after JSON escaping and
/// evaluated line metadata.
pub const MAX_TAB_BYTES: usize = 65_536;

/// Maximum number of lines permitted in a single `.mmd` tab.
///
/// Aligned with `[u64; 8]` 512-bit line dirty/dependency masks (`CALC-INV-05`).
pub const MAX_TAB_LINES: usize = 512;

/// Maximum number of tabs permitted inside one workbook.
pub const MAX_TABS_PER_WORKBOOK: usize = 32;

/// Maximum length of a single vector value (Wave 3 compute seam).
pub const MAX_VECTOR_LEN: usize = 10_000;

/// Maximum aggregate vector elements allowed across one tab (Wave 3 compute seam).
pub const MAX_TAB_TOTAL_ELEMENTS: usize = 100_000;

/// Maximum aggregate vector elements allowed across one workbook (Wave 3/4 seam).
pub const MAX_WORKBOOK_TOTAL_ELEMENTS: usize = 500_000;

/// Maximum evaluation steps allowed per tab evaluation (`CALC-INV-06`).
pub const MAX_EVAL_STEPS_PER_TAB: usize = 50_000;

/// Maximum retained historical revisions per managed tab.
pub const MAX_TAB_REVISIONS: usize = 25;

/// Maximum aggregate bytes retained in `tab_revisions` (`4 MiB`).
pub const MAX_TAB_REVISIONS_BYTES: usize = 4 * 1024 * 1024;

/// Maximum serialized byte size of a `calc.status` `StateTable` payload (`4 KiB`).
pub const MAX_STATE_PAYLOAD_BYTES: usize = 4_096;

/// Maximum expression nesting depth to prevent stack exhaustion (`CALC-INV-06`).
pub const MAX_EXPR_DEPTH: usize = 64;

/// Maximum identifier length (bytes) accepted in `mathmd/1` variable names.
pub const MAX_IDENT_LEN: usize = 64;

/// Number of `u64` words in a 512-bit line bitset (`8 * 64 == MAX_TAB_LINES`).
pub const TAB_LINE_BITSET_WORDS: usize = 8;

const _: () = assert!(TAB_LINE_BITSET_WORDS * 64 == MAX_TAB_LINES);

/// Typed fail-closed errors raised when input exceeds `limits.rs` caps.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LimitError {
    #[error("tab payload size {bytes} bytes exceeds MAX_TAB_BYTES ({max_bytes})")]
    PayloadTooLarge { bytes: usize, max_bytes: usize },

    #[error("tab line count {lines} exceeds MAX_TAB_LINES ({max_lines})")]
    LineLimitExceeded { lines: usize, max_lines: usize },
}

/// Snapshot of compile-time caps exposed by `calc.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalcCaps {
    pub max_tab_bytes: usize,
    pub max_tab_lines: usize,
    pub max_tabs_per_workbook: usize,
    pub max_vector_len: usize,
    pub max_tab_total_elements: usize,
    pub max_workbook_total_elements: usize,
    pub max_eval_steps_per_tab: usize,
    pub max_tab_revisions: usize,
    pub max_tab_revisions_bytes: usize,
    pub max_state_payload_bytes: usize,
}

impl Default for CalcCaps {
    fn default() -> Self {
        Self {
            max_tab_bytes: MAX_TAB_BYTES,
            max_tab_lines: MAX_TAB_LINES,
            max_tabs_per_workbook: MAX_TABS_PER_WORKBOOK,
            max_vector_len: MAX_VECTOR_LEN,
            max_tab_total_elements: MAX_TAB_TOTAL_ELEMENTS,
            max_workbook_total_elements: MAX_WORKBOOK_TOTAL_ELEMENTS,
            max_eval_steps_per_tab: MAX_EVAL_STEPS_PER_TAB,
            max_tab_revisions: MAX_TAB_REVISIONS,
            max_tab_revisions_bytes: MAX_TAB_REVISIONS_BYTES,
            max_state_payload_bytes: MAX_STATE_PAYLOAD_BYTES,
        }
    }
}

/// Counts logical lines in `text` (matching Rust `str::lines()` semantics for `\n` and `\r\n`).
#[must_use]
pub fn count_tab_lines(text: &str) -> usize {
    text.lines().count()
}

/// Validates `text` against [`MAX_TAB_BYTES`] and [`MAX_TAB_LINES`], returning line count on success.
pub fn validate_tab_source(text: &str) -> Result<usize, LimitError> {
    let bytes = text.len();
    if bytes > MAX_TAB_BYTES {
        return Err(LimitError::PayloadTooLarge {
            bytes,
            max_bytes: MAX_TAB_BYTES,
        });
    }
    let lines = count_tab_lines(text);
    if lines > MAX_TAB_LINES {
        return Err(LimitError::LineLimitExceeded {
            lines,
            max_lines: MAX_TAB_LINES,
        });
    }
    Ok(lines)
}
