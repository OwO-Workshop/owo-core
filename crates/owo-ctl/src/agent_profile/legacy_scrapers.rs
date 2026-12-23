// FROZEN: fallback-only for closed-source legacy CLIs; new agents MUST use OSC 7501/7577 + ptyd.session_telemetry

//! Quarantined Layer A screen/TUI heuristics and Layer B bounded read-only local transcript
//! scrapers for legacy closed-source coding-agent CLIs.
//!
//! Zero HTTP/network dependencies (Gate 7 Zone B1 compliant) and strict Pillar 6 truthfulness.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    canonical_profile_id, compute_pace_delta_pct, format_reset_countdown,
    model_context_window_tokens, parse_rfc3339_unix_ms, profile_by_id, AgentActivitySignal,
    ProviderQuotaReading,
};


/// Hard upper bound (`64 KiB`) on small Layer B local header/cache reads and `read_tail_bounded_nofollow`.
pub const MAX_LOCAL_TELEMETRY_READ_BYTES: usize = 64 * 1024;

/// Bounded tail cap (`512 KiB`) when scanning a single matched session transcript so large tool
/// outputs or pretty-printed JSON tails never force cross-file fallback.
pub const MAX_MATCHED_TRANSCRIPT_TAIL_BYTES: usize = 512 * 1024;

/// Upper bound on directory entries inspected before sorting candidate session transcripts by mtime.
const MAX_TRANSCRIPT_SCAN_ENTRIES: usize = 4_096;


/// Inputs for bounded read-only Layer B local session telemetry discovery.
#[derive(Debug, Clone)]
pub struct LocalSessionProbe<'a> {
    /// Active working directory of the agent process (preferring live `PROC_PIDVNODEPATHINFO`).
    pub cwd: Option<&'a Path>,
    /// Launch arguments of the shallowest matching agent process (for `--resume` / `--conversation`).
    pub fg_args: &'a [String],
    /// User home directory override for deterministic testing.
    pub home_dir: Option<&'a Path>,
    /// Optional `CODEX_HOME` override.
    pub codex_home: Option<&'a Path>,
    /// Optional `CLAUDE_CONFIG_DIR` override.
    pub claude_config_dir: Option<&'a Path>,
    /// Current wall-clock timestamp in Unix milliseconds.
    pub now_unix_ms: u64,
    /// Process start timestamp (`PROC_PIDTBSDINFO`); non-resumed transcripts must have `mtime >= start`.
    pub agent_start_time: Option<SystemTime>,
    /// Open `.json`/`.jsonl` file paths held by the agent process (`PROC_PIDLISTFDS`), if any.
    pub open_paths: &'a [PathBuf],
    /// True when multiple live sessions share `(profile, canonical_cwd)` without distinct disambiguation.
    pub shared_cwd_ambiguous: bool,
}


/// Context-window reading extracted from Layer B local non-secret session transcripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCtxReading {
    pub ctx_pct: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<ProviderQuotaReading>,
}


/// Strips ANSI CSI/OSC/DCS/ESC sequences and normalizes carriage returns for text parsing.
#[must_use]
pub fn strip_ansi_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => skip_ansi_escape(&mut chars),
            '\r' => out.push('\n'),
            '\t' => out.push(' '),
            c if c < ' ' && c != '\n' => {}
            c => out.push(c),
        }
    }
    out
}

fn strip_ansi_single_line(input: &str) -> String {
    let mut best = String::new();
    let mut current = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => skip_ansi_escape(&mut chars),
            '\r' => {
                if !current.trim().is_empty() {
                    best = std::mem::take(&mut current);
                } else {
                    current.clear();
                }
            }
            '\t' => current.push(' '),
            c if c < ' ' => {}
            c => current.push(c),
        }
    }
    if !current.trim().is_empty() || best.is_empty() {
        current
    } else {
        best
    }
}

fn skip_ansi_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let Some(&next) = chars.peek() else {
        return;
    };
    match next {
        '[' => {
            let _ = chars.next();
            for c in chars.by_ref() {
                if ('\x40'..='\x7e').contains(&c) {
                    break;
                }
            }
        }
        ']' => {
            let _ = chars.next();
            while let Some(c) = chars.next() {
                if c == '\x07' {
                    break;
                }
                if c == '\x1b' && chars.peek() == Some(&'\\') {
                    let _ = chars.next();
                    break;
                }
            }
        }
        'P' | 'X' | '^' | '_' => {
            let _ = chars.next();
            while let Some(c) = chars.next() {
                if c == '\x1b' && chars.peek() == Some(&'\\') {
                    let _ = chars.next();
                    break;
                }
            }
        }
        '(' | ')' | '*' | '+' => {
            let _ = chars.next();
            let _ = chars.next();
        }
        _ => {
            let _ = chars.next();
        }
    }
}

/// Parses a live context-window usage percentage (`0..=100`) from raw or ANSI-stripped
/// agent TUI status/footer/output text for `profile_id`.
///
/// Strictly Pillar 6 truthful: returns `None` whenever no real context reading is present.
#[must_use]
pub fn parse_ctx_pct_for_profile(profile_id: &str, text: &str) -> Option<u8> {
    let canonical = canonical_profile_id(profile_id);
    if !profile_by_id(canonical).is_some_and(|p| p.capabilities().supports_ctx) {
        return None;
    }
    let clean = strip_ansi_text(text);
    let non_empty: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if non_empty.is_empty() {
        return None;
    }

    // Profile-specific multi-line patterns checked newest-first:
    // 1. Aider `/tokens` multi-line output (`<used> tokens total` + `<max> tokens max context window size`).
    if canonical == "aider"
        && let Some(pct) = parse_aider_multiline_tokens(&non_empty) {
            return Some(pct);
        }
    // 2. OpenCode stacked sidebar (`Context` line followed by `21% used` / `21%`).
    if canonical == "opencode"
        && let Some(pct) = parse_stacked_context_pct(&non_empty) {
            return Some(pct);
        }

    for &line in non_empty.iter().rev() {
        if let Some(pct) = parse_ctx_pct_from_line(canonical, line) {
            return Some(pct);
        }
    }
    None
}

fn parse_aider_multiline_tokens(lines: &[&str]) -> Option<u8> {
    let mut total_tokens: Option<f64> = None;
    let mut max_tokens: Option<f64> = None;
    for &line in lines.iter().rev() {
        let lower = line.to_ascii_lowercase();
        if max_tokens.is_none()
            && (lower.contains("max context window") || lower.contains("context window size"))
        {
            max_tokens = extract_leading_token_count(&lower);
        } else if total_tokens.is_none() && lower.contains("tokens total") {
            total_tokens = extract_leading_token_count(&lower);
        }
        if let (Some(used), Some(max)) = (total_tokens, max_tokens) {
            if max > 0.0 && used >= 0.0 {
                return Some(((used / max) * 100.0).round().clamp(0.0, 100.0) as u8);
            }
            return None;
        }
    }
    None
}

fn extract_leading_token_count(lower_line: &str) -> Option<f64> {
    let tok_idx = lower_line.find("token")?;
    let before = lower_line.get(..tok_idx)?.trim_end();
    let num_token = before.split_whitespace().next_back()?;
    parse_scaled_number(num_token)
}

fn parse_scaled_number(raw: &str) -> Option<f64> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ':' | ','));
    if trimmed.is_empty() {
        return None;
    }
    let (body, scale) = match trimmed.chars().next_back() {
        Some('k' | 'K') => (trimmed.get(..trimmed.len() - 1)?, 1_000.0_f64),
        Some('m' | 'M') => (trimmed.get(..trimmed.len() - 1)?, 1_000_000.0_f64),
        _ => (trimmed, 1.0_f64),
    };
    if !body.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: f64 = body.replace(',', "").parse().ok()?;
    let scaled = val * scale;
    if scaled.is_finite() && scaled >= 0.0 {
        Some(scaled)
    } else {
        None
    }
}

fn parse_stacked_context_pct(lines: &[&str]) -> Option<u8> {
    for pair in lines.windows(2).rev() {
        let header = pair[0].trim().to_ascii_lowercase();
        let body = pair[1].trim();
        if matches!(header.as_str(), "context" | "ctx" | "context:")
            && let Some(pct) = parse_standalone_used_pct(body) {
                return Some(pct);
            }
    }
    None
}

fn parse_standalone_used_pct(line: &str) -> Option<u8> {
    let pct_idx = line.find('%')?;
    let before = line.get(..pct_idx)?.trim();
    let after = line.get(pct_idx + 1..)?.trim().to_ascii_lowercase();
    if !after.is_empty() && !after.starts_with("used") {
        return None;
    }
    let num_token = before.split_whitespace().next_back()?;
    let val: f64 = num_token.parse().ok()?;
    if val.is_finite() && (0.0..=100.0).contains(&val) {
        Some(val.round().clamp(0.0, 100.0) as u8)
    } else {
        None
    }
}

/// Parses a single line for context-window usage percentage (`0..=100`).
#[must_use]
pub fn parse_ctx_pct_from_line(canonical_profile: &str, line: &str) -> Option<u8> {
    for (pct_idx, _) in line.rmatch_indices('%') {
        if let Some(v) = parse_pct_at(canonical_profile, line, pct_idx) {
            return Some(v);
        }
    }
    for (slash_idx, _) in line.rmatch_indices('/') {
        if let Some(v) = parse_token_ratio_at(line, slash_idx) {
            return Some(v);
        }
    }
    None
}

fn parse_pct_at(canonical_profile: &str, line: &str, pct_idx: usize) -> Option<u8> {
    let before = line.get(..pct_idx)?;
    let after = line.get(pct_idx.checked_add(1)?..)?;
    let bytes = before.as_bytes();
    let mut num_start = bytes.len();
    let mut dot_count = 0usize;
    while num_start > 0 {
        let b = bytes[num_start - 1];
        if b.is_ascii_digit() {
            num_start -= 1;
        } else if b == b'.' && dot_count == 0 {
            dot_count += 1;
            num_start -= 1;
        } else {
            break;
        }
    }
    if num_start == bytes.len() {
        return None;
    }
    let prefix = before.get(..num_start)?;
    if let Some(prev) = prefix.chars().next_back()
        && (prev.is_alphanumeric() || matches!(prev, '_' | '.' | '/')) {
            return None;
        }
    let num_str = before.get(num_start..)?;
    if !num_str.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() || !(0.0..=100.0).contains(&val) {
        return None;
    }
    let rounded = val.round().clamp(0.0, 100.0) as u8;

    let before_words = segment_words_before(prefix);
    let after_words = segment_words_after(after);

    let a0 = after_words.first().map(String::as_str);
    let a1 = after_words.get(1).map(String::as_str);
    let a2 = after_words.get(2).map(String::as_str);

    // 0. OpenCode inline `42,100 tokens (21%)` pattern where `tokens` immediately precedes `(`.
    if prefix.trim_end().ends_with('(') {
        let pre_paren = prefix.trim_end().trim_end_matches('(').trim_end();
        let pre_words = extract_words(pre_paren);
        if pre_words
            .last()
            .is_some_and(|w| matches!(w.as_str(), "token" | "tokens" | "tok"))
            && !pre_words.iter().any(|w| is_excluded_metric_word(w.as_str()))
        {
            return Some(rounded);
        }
    }

    // 1. Explicit `<n>% [of] context/ctx [window] left/remaining` -> invert (100 - left).
    let after_explicit_ctx_left = matches!(
        (a0, a1, a2),
        (Some("context" | "ctx"), Some("left" | "remaining"), _)
            | (
                Some("of"),
                Some("context" | "ctx"),
                Some("left" | "remaining")
            )
            | (
                Some("context" | "ctx"),
                Some("window"),
                Some("left" | "remaining")
            )
    );
    if after_explicit_ctx_left {
        return Some(100u8.saturating_sub(rounded));
    }

    // 2. `<n>% left` / `<n>% remaining` -> require explicit `ctx`/`context`/`token` marker
    //    and reject excluded non-context metrics.
    if matches!(a0, Some("left" | "remaining")) {
        let mentions_ctx = before_words
            .iter()
            .any(|w| matches!(w.as_str(), "ctx" | "context" | "token" | "tokens" | "tok"))
            || after_words
                .iter()
                .skip(1)
                .any(|w| matches!(w.as_str(), "ctx" | "context" | "token" | "tokens" | "tok"));
        if mentions_ctx && !before_words.iter().any(|w| is_excluded_metric_word(w)) {
            return Some(100u8.saturating_sub(rounded));
        }
        return None;
    }

    // 3. Direct `<n>% ctx` / `<n>% context` / `<n>% context used` / `<n>% of context`.
    let after_explicit_ctx_used = matches!(
        (a0, a1),
        (Some("ctx" | "context"), _) | (Some("of"), Some("ctx" | "context"))
    );
    if after_explicit_ctx_used {
        return Some(rounded);
    }

    // 4. Prefixed label (`ctx: 42%`, `context window: 42%`, `context left until auto-compact: 18%`).
    if let Some(last_ctx_idx) = before_words
        .iter()
        .rposition(|w| matches!(w.as_str(), "ctx" | "context"))
    {
        let tail = &before_words[last_ctx_idx..];
        if tail.len() <= 5
            && !tail
                .iter()
                .skip(1)
                .any(|w| is_excluded_metric_word(w.as_str()))
        {
            if tail
                .iter()
                .any(|w| matches!(w.as_str(), "left" | "remaining"))
            {
                return Some(100u8.saturating_sub(rounded));
            }
            if is_ctx_used_tail(tail) {
                return Some(rounded);
            }
        }
    }

    // 5. Claude Code auto-compact countdown (`auto-compact: 18%`).
    if before_words
        .iter()
        .any(|w| matches!(w.as_str(), "auto-compact" | "autocompact"))
        || (canonical_profile == "claude"
            && before_words.len() >= 2
            && before_words[before_words.len() - 2] == "auto"
            && before_words[before_words.len() - 1] == "compact")
    {
        return Some(100u8.saturating_sub(rounded));
    }

    None
}

fn is_ctx_used_tail(tail: &[String]) -> bool {
    let words: Vec<&str> = tail.iter().map(String::as_str).collect();
    matches!(
        words.as_slice(),
        ["ctx" | "context"]
            | ["ctx" | "context", "used" | "usage" | "window"]
            | ["ctx" | "context", "window", "used" | "usage"]
    )
}

fn is_excluded_metric_word(word: &str) -> bool {
    matches!(
        word,
        "battery"
            | "disk"
            | "ssd"
            | "cpu"
            | "ram"
            | "mem"
            | "memory"
            | "download"
            | "downloading"
            | "upload"
            | "uploading"
            | "progress"
            | "storage"
            | "quota"
            | "5h"
            | "7d"
            | "weekly"
            | "session"
            | "rate"
            | "limit"
            | "credits"
            | "budget"
            | "time"
            | "charge"
            | "transfer"
    )
}

fn segment_words_before(prefix: &str) -> Vec<String> {
    let seg = prefix
        .rsplit(['|', '·', '•', ';', ',', '(', '['])
        .next()
        .unwrap_or(prefix);
    let mut words = extract_words(seg);
    if words.len() > 6 {
        let start = words.len() - 6;
        words.drain(..start);
    }
    words
}

fn segment_words_after(suffix: &str) -> Vec<String> {
    let seg = suffix
        .split(['|', '·', '•', ';', ',', ')', ']'])
        .next()
        .unwrap_or(suffix);
    let mut words = extract_words(seg);
    words.truncate(4);
    words
}

fn extract_words(segment: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in segment.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            let trimmed = cur.trim_matches('-');
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        let trimmed = cur.trim_matches('-');
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn parse_token_ratio_at(line: &str, slash_idx: usize) -> Option<u8> {
    let before = line.get(..slash_idx)?;
    let after = line.get(slash_idx.checked_add(1)?..)?;
    if before.ends_with('/') || after.starts_with('/') {
        return None;
    }

    let left = before.trim_end_matches(' ');
    let (num_body, num_scale) = match left.chars().next_back() {
        Some('k' | 'K') => (left.get(..left.len() - 1)?, 1_000.0_f64),
        Some('m' | 'M') => (left.get(..left.len() - 1)?, 1_000_000.0_f64),
        Some(_) => (left, 1.0_f64),
        None => return None,
    };

    let num_bytes = num_body.as_bytes();
    let mut num_start = num_bytes.len();
    let mut num_dots = 0usize;
    while num_start > 0 {
        let b = num_bytes[num_start - 1];
        if b.is_ascii_digit() || b == b',' {
            num_start -= 1;
        } else if b == b'.' && num_dots == 0 {
            num_dots += 1;
            num_start -= 1;
        } else {
            break;
        }
    }
    let num_str = num_body.get(num_start..)?;
    if !num_str.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let num_prefix = num_body.get(..num_start)?;
    if let Some(prev) = num_prefix.chars().next_back()
        && !(prev.is_whitespace() || matches!(prev, '(' | '[' | ':' | '=' | '·' | '•' | '|' | ','))
        {
            return None;
        }

    let right = after.trim_start_matches(' ');
    let right_bytes = right.as_bytes();
    let mut den_num_end = 0usize;
    let mut den_dots = 0usize;
    while den_num_end < right_bytes.len() {
        let b = right_bytes[den_num_end];
        if b.is_ascii_digit() || b == b',' {
            den_num_end += 1;
        } else if b == b'.' && den_dots == 0 {
            den_dots += 1;
            den_num_end += 1;
        } else {
            break;
        }
    }
    let den_str = right.get(..den_num_end)?;
    if !den_str.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let rem = right.get(den_num_end..)?;
    let (den_scale, after_den) = match rem.chars().next() {
        Some('k' | 'K') => (1_000.0_f64, rem.get(1..)?),
        Some('m' | 'M') => (1_000_000.0_f64, rem.get(1..)?),
        _ => (1.0_f64, rem),
    };
    if let Some(next_ch) = after_den.chars().next() {
        let ok_boundary = next_ch.is_whitespace()
            || matches!(next_ch, ')' | ']' | ',' | ';' | '|' | '·' | '•')
            || (next_ch == '.'
                && after_den
                    .get(1..)
                    .is_none_or(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace)));
        if !ok_boundary {
            return None;
        }
    }

    let num_val: f64 = num_str.replace(',', "").parse().ok()?;
    let den_val: f64 = den_str.replace(',', "").parse().ok()?;
    let num_scaled = num_val * num_scale;
    let den_scaled = den_val * den_scale;
    if !num_scaled.is_finite()
        || !den_scaled.is_finite()
        || num_scaled < 0.0
        || den_scaled <= 0.0
    {
        return None;
    }

    if den_scaled < 1_000.0 {
        return None;
    }
    if !line_has_token_or_ctx_hint(line) {
        return None;
    }
    let before_words = segment_words_before(num_prefix);
    if before_words
        .iter()
        .any(|w| is_excluded_metric_word(w.as_str()))
    {
        return None;
    }

    let pct = ((num_scaled / den_scaled) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8;
    Some(pct)
}

fn line_has_token_or_ctx_hint(line: &str) -> bool {
    extract_words(line)
        .iter()
        .any(|w| matches!(w.as_str(), "token" | "tokens" | "tok" | "ctx" | "context"))
}

/// Opportunistically extracts `5H` / `7D` usage percentages from visible screen text for
/// profiles that surface them in `/usage` (`claude`) or `/status` (`codex`).
#[must_use]
pub fn parse_screen_quota_for_profile(
    profile_id: &str,
    text: &str,
    now_unix_ms: u64,
) -> Option<ProviderQuotaReading> {
    let canonical = canonical_profile_id(profile_id);
    if !matches!(canonical, "claude" | "codex") {
        return None;
    }
    let clean = strip_ansi_text(text);
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }

    let mut five_h_pct: Option<u8> = None;
    let mut seven_d_pct: Option<u8> = None;

    if canonical == "claude" {
        for (idx, &line) in lines.iter().enumerate() {
            let lower = line.to_ascii_lowercase();
            if lower.contains("current session") {
                if let Some(pct) = extract_used_pct_in_line(&lower)
                    .or_else(|| lines.get(idx + 1).and_then(|n| extract_used_pct_in_line(&n.to_ascii_lowercase())))
                {
                    five_h_pct = Some(pct);
                }
            } else if lower.contains("current week")
                && let Some(pct) = extract_used_pct_in_line(&lower)
                    .or_else(|| lines.get(idx + 1).and_then(|n| extract_used_pct_in_line(&n.to_ascii_lowercase())))
                {
                    seven_d_pct = Some(pct);
                }
        }
    } else if canonical == "codex" {
        for &line in &lines {
            let lower = line.to_ascii_lowercase();
            let words = extract_words(&lower);
            if words.iter().any(|w| w == "5h") {
                if let Some(left) = extract_left_pct_in_line(&lower) {
                    five_h_pct = Some(100u8.saturating_sub(left));
                } else if let Some(used) = extract_used_pct_in_line(&lower) {
                    five_h_pct = Some(used);
                }
            }
            if words.iter().any(|w| matches!(w.as_str(), "weekly" | "7d")) {
                if let Some(left) = extract_left_pct_in_line(&lower) {
                    seven_d_pct = Some(100u8.saturating_sub(left));
                } else if let Some(used) = extract_used_pct_in_line(&lower) {
                    seven_d_pct = Some(used);
                }
            }
        }
    }

    if five_h_pct.is_none() && seven_d_pct.is_none() {
        return None;
    }

    Some(ProviderQuotaReading {
        provider: canonical.to_owned(),
        five_h_pct,
        seven_d_pct,
        pace_delta_pct: None,
        five_h_resets_at_unix_ms: None,
        seven_d_resets_at_unix_ms: None,
        five_h_reset_label: None,
        seven_d_reset_label: None,
        updated_unix_ms: now_unix_ms,
    })
}

fn extract_used_pct_in_line(lower: &str) -> Option<u8> {
    for (pct_idx, _) in lower.match_indices('%') {
        let after = lower.get(pct_idx + 1..)?.trim_start();
        if after.starts_with("used")
            && let Some(v) = parse_pct_number_before(lower, pct_idx) {
                return Some(v);
            }
    }
    None
}

fn extract_left_pct_in_line(lower: &str) -> Option<u8> {
    for (pct_idx, _) in lower.match_indices('%') {
        let after = lower.get(pct_idx + 1..)?.trim_start();
        if (after.starts_with("left") || after.starts_with("remaining"))
            && let Some(v) = parse_pct_number_before(lower, pct_idx) {
                return Some(v);
            }
    }
    None
}

fn parse_pct_number_before(s: &str, pct_idx: usize) -> Option<u8> {
    let before = s.get(..pct_idx)?;
    let bytes = before.as_bytes();
    let mut start = bytes.len();
    let mut dots = 0usize;
    while start > 0 {
        let b = bytes[start - 1];
        if b.is_ascii_digit() {
            start -= 1;
        } else if b == b'.' && dots == 0 {
            dots += 1;
            start -= 1;
        } else {
            break;
        }
    }
    let num_str = before.get(start..)?;
    if !num_str.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: f64 = num_str.parse().ok()?;
    if val.is_finite() && (0.0..=100.0).contains(&val) {
        Some(val.round().clamp(0.0, 100.0) as u8)
    } else {
        None
    }
}

/// Classifies visible terminal lines into [`AgentActivitySignal`] (`NeedsAttention`, `Busy`,
/// `IdlePrompt`, or `Neutral`) for `profile_id`.
///
/// Precedence:
/// 1. Approval / permission prompts (`NeedsAttention`) checked BEFORE `Busy`.
/// 2. Active Braille spinners, interrupt hints (`esc to interrupt` — NOT standalone
///    `esc to cancel`), or profile-specific busy cues (`Busy`).
/// 3. Shell prompts on the bottom line (`IdlePrompt`).
/// 4. Busy status verbs / Claude whimsical spinners (`✻ Percolating…`) in bottom lines (`Busy`).
/// 5. Idle agent prompts including placeholder text (`❯ <placeholder>`, `› <placeholder>`,
///    `> Type your message`, `Ask anything...`, `ask>`/`architect>`).
#[must_use]
pub fn detect_busy_state_for_profile(profile_id: &str, lines: &[&str]) -> AgentActivitySignal {
    let canonical = canonical_profile_id(profile_id);
    let cleaned: Vec<String> = lines
        .iter()
        .map(|l| strip_ansi_single_line(l))
        .filter(|l| !l.trim().is_empty())
        .collect();
    if cleaned.is_empty() {
        return AgentActivitySignal::Neutral;
    }

    let bottom_start = cleaned.len().saturating_sub(12);
    let active_window = &cleaned[bottom_start..];

    // 1. Permission / approval prompts MUST win BEFORE `Busy` (e.g. dialogs with `Esc to cancel`).
    if has_needs_attention_prompt(canonical, active_window) {
        return AgentActivitySignal::NeedsAttention;
    }

    // 2. Unambiguous active Braille spinners or interrupt footer hints win over everything else.
    for line in active_window {
        if has_braille_spinner(line) || has_interrupt_hint(canonical, line) {
            return AgentActivitySignal::Busy;
        }
    }

    // 3. If the very last non-empty line is a shell prompt, prior printed lines are completed output.
    let last_line = &cleaned[cleaned.len() - 1];
    if is_shell_prompt_line(last_line) {
        return AgentActivitySignal::IdlePrompt;
    }

    // 4. Active status-line verbs & profile-specific busy lines in the bottom 6 non-empty lines.
    let status_start = cleaned.len().saturating_sub(6);
    for line in &cleaned[status_start..] {
        if is_busy_status_line(canonical, line) {
            return AgentActivitySignal::Busy;
        }
    }

    // 5. Idle agent prompt on the bottom line or immediately above TUI footer/divider lines.
    if is_idle_prompt_for_profile(canonical, last_line) {
        return AgentActivitySignal::IdlePrompt;
    }
    if cleaned.len() >= 2 && is_tui_footer_or_divider(last_line) {
        let above = &cleaned[cleaned.len() - 2];
        if is_idle_prompt_for_profile(canonical, above)
            || (cleaned.len() >= 3
                && is_tui_footer_or_divider(above)
                && is_idle_prompt_for_profile(canonical, &cleaned[cleaned.len() - 3]))
        {
            return AgentActivitySignal::IdlePrompt;
        }
    }

    AgentActivitySignal::Neutral
}

fn has_needs_attention_prompt(canonical: &str, window: &[String]) -> bool {
    let mut saw_allow_once = false;
    let mut saw_reject = false;

    for line in window {
        let lower = line.to_ascii_lowercase();
        if lower.contains("allow once") {
            saw_allow_once = true;
        }
        if lower.contains("reject") || lower.contains("deny") {
            saw_reject = true;
        }
        // Cross-profile unambiguous permission prompts:
        if lower.contains("do you want to ")
            || lower.contains("yes, allow")
            || lower.contains("enter to confirm")
            || lower.contains("would you like to run")
            || lower.contains("yes, proceed")
            || lower.contains("approval needed")
            || lower.contains("waiting for confirmation")
            || lower.contains("permission required")
            || lower.contains("(y)es/(n)o")
        {
            return true;
        }
        if matches!(canonical, "claude" | "gemini") && lower.contains("allow once") {
            return true;
        }
    }

    saw_allow_once && saw_reject
}

fn has_braille_spinner(line: &str) -> bool {
    line.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
}

fn has_interrupt_hint(canonical: &str, line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains("esc to interrupt")
        || lower.contains("ctrl+c to interrupt")
        || lower.contains("ctrl+c to cancel")
    {
        return true;
    }
    if canonical == "opencode" && lower.contains("esc interrupt") {
        return true;
    }
    false
}

fn is_busy_status_line(canonical: &str, line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower_full = trimmed.to_ascii_lowercase();
    if canonical == "aider" && lower_full.contains("waiting for ") {
        return true;
    }

    let mut had_glyph = false;
    let mut had_claude_spinner_glyph = false;
    let mut rest = trimmed;
    while let Some(first) = rest.chars().next() {
        if matches!(
            first,
            '●' | '•'
                | '◦'
                | '▸'
                | '▹'
                | '⚡'
                | '✦'
                | '✧'
                | '✳'
                | '✻'
                | '✽'
                | '✢'
                | '✶'
                | '◐'
                | '◓'
                | '◑'
                | '◒'
                | '⏳'
                | '🔄'
        ) {
            had_glyph = true;
            if matches!(first, '✻' | '✽' | '✳' | '✢' | '✶') {
                had_claude_spinner_glyph = true;
            }
            rest = rest[first.len_utf8()..].trim_start();
        } else {
            break;
        }
    }

    // Claude whimsical spinner verbs (`✻ Percolating…`, `✽ Frolicking…`, `✳ Clauding...`).
    if had_claude_spinner_glyph && (canonical == "claude" || canonical == "generic_shell")
        && let Some(first_word) = rest.split_whitespace().next() {
            let ends_ellipsis = first_word.ends_with('…') || first_word.ends_with("...");
            let stem = first_word
                .trim_end_matches('…')
                .trim_end_matches('.');
            if ends_ellipsis
                && stem.len() >= 3
                && stem.chars().all(|c| c.is_ascii_alphabetic() || c == '-')
            {
                return true;
            }
        }

    let lower = rest.to_ascii_lowercase();
    for verb in [
        "thinking",
        "working",
        "streaming",
        "searching",
        "editing",
        "executing",
        "generating",
        "compacting",
        "reasoning",
        "analyzing",
    ] {
        if let Some(after) = lower.strip_prefix(verb)
            && (after.is_empty()
                || after.starts_with([' ', '.', '…', ':', '(', '·', '-', '!']))
            {
                return true;
            }
    }
    if let Some(after) = lower.strip_prefix("running")
        && (had_glyph
            || after.is_empty()
            || after.starts_with("...")
            || after.starts_with(['…', ':', '('])
            || after.starts_with(" tool")
            || after.starts_with(" command")
            || after.starts_with(" bash")
            || after.starts_with(" shell")
            || after.starts_with(" agent"))
        {
            return true;
        }
    false
}

fn is_shell_prompt_line(line: &str) -> bool {
    let trimmed_end = line.trim_end();
    let trimmed = trimmed_end.trim_start();
    if trimmed.is_empty() || trimmed.len() > 120 {
        return false;
    }
    if matches!(trimmed, "$" | "%" | "#" | "➜" | "λ") {
        return true;
    }
    if trimmed_end.ends_with(" $")
        || trimmed_end.ends_with(" ➜")
        || trimmed_end.ends_with(" λ")
        || trimmed_end.ends_with(":~$")
        || trimmed_end.ends_with(":/$")
        || trimmed_end.ends_with(")$")
        || trimmed_end.ends_with("]$")
    {
        return true;
    }
    if let Some(before_pct) = trimmed_end.strip_suffix('%') {
        if before_pct.ends_with(' ') {
            return true;
        }
        if line.ends_with("% ")
            && let Some(prev) = before_pct.chars().next_back()
                && !prev.is_ascii_digit() {
                    return true;
                }
    }
    false
}

fn is_idle_prompt_for_profile(canonical: &str, line: &str) -> bool {
    if is_bare_idle_prompt(line) {
        return true;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.len() > 160 {
        return false;
    }
    let inner = trimmed
        .trim_matches(|c| matches!(c, '│' | '┃'))
        .trim();
    let lower = inner.to_ascii_lowercase();

    match canonical {
        "claude" => {
            // Claude Code idle input line with dim placeholder (`❯ Try "fix typecheck errors"`).
            inner.starts_with("❯ ")
        }
        "codex" => {
            // Codex idle prompt with placeholder (`› Ask Codex to do anything`).
            inner.starts_with("› ")
        }
        "gemini" => lower.starts_with("> type your message"),
        "opencode" => lower.contains("ask anything..."),
        "aider" => matches!(
            lower.as_str(),
            "ask>" | "architect>" | "help>" | "context>" | "multi>" | "code>"
        ) || lower.ends_with(" ask>")
            || lower.ends_with(" architect>")
            || lower.ends_with(" help>")
            || lower.ends_with(" context>")
            || lower.ends_with(" multi>")
            || lower.ends_with(" code>"),
        _ => false,
    }
}

fn is_bare_idle_prompt(line: &str) -> bool {
    if is_shell_prompt_line(line) {
        return true;
    }
    let trimmed_end = line.trim_end();
    let trimmed = trimmed_end.trim_start();
    if trimmed.is_empty() || trimmed.len() > 120 {
        return false;
    }
    let inner = trimmed.trim_matches(|c| matches!(c, '│' | '┃')).trim();
    matches!(inner, ">" | "❯" | "›")
        || trimmed_end.ends_with(" ❯")
        || trimmed_end.ends_with(" ›")
}

fn is_tui_footer_or_divider(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed
        .chars()
        .all(|c| matches!(c, '─' | '━' | '═' | '-' | '_' | ' ' | '╭' | '╮' | '╰' | '╯' | '│'))
    {
        return true;
    }
    parse_ctx_pct_from_line("generic_shell", trimmed).is_some()
}


/// Parses read-only `agy usage --json` stdout into a canonical [`ProviderQuotaReading`] for `"agy"`.
///
/// Prefers `gemini-5h` / `gemini-weekly` buckets (or the lowest remaining fraction if multiple
/// active buckets exist for the same window). Computes `used_pct = ((1.0 - remaining) * 100).round()`
/// and derives `pace_delta_pct` from `reset_time` RFC3339 UTC.
#[must_use]
pub fn parse_agy_usage_json(stdout: &str, now_unix_ms: u64) -> Option<ProviderQuotaReading> {
    let root: Value = serde_json::from_str(stdout.trim()).ok()?;
    let groups = root
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(Value::as_array)?;

    #[derive(Clone)]
    struct BucketPick {
        preferred: bool,
        remaining: f64,
        used_pct: u8,
        resets_at_ms: Option<u64>,
    }

    let mut pick_5h: Option<BucketPick> = None;
    let mut pick_7d: Option<BucketPick> = None;

    for group in groups {
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            let Some(obj) = bucket.as_object() else {
                continue;
            };
            let window = obj
                .get("window")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let Some(rem) = obj.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            if !rem.is_finite() || !(0.0..=1.0).contains(&rem) {
                continue;
            }
            let used_pct = ((1.0 - rem) * 100.0).round().clamp(0.0, 100.0) as u8;
            let resets_at_ms = obj
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_unix_ms);

            let (slot, preferred) = match window.as_str() {
                "5h" => (&mut pick_5h, id == "gemini-5h" || id.starts_with("gemini-")),
                "weekly" | "7d" => (&mut pick_7d, id == "gemini-weekly" || id.starts_with("gemini-")),
                _ => continue,
            };
            let cand = BucketPick {
                preferred,
                remaining: rem,
                used_pct,
                resets_at_ms,
            };
            let replace = match slot {
                None => true,
                Some(cur) => {
                    if cand.preferred != cur.preferred {
                        cand.preferred
                    } else {
                        cand.remaining < cur.remaining
                    }
                }
            };
            if replace {
                *slot = Some(cand);
            }
        }
    }

    if pick_5h.is_none() && pick_7d.is_none() {
        return None;
    }

    let five_h_pct = pick_5h.as_ref().map(|b| b.used_pct);
    let five_h_resets_at_unix_ms = pick_5h.as_ref().and_then(|b| b.resets_at_ms);
    let five_h_reset_label =
        five_h_resets_at_unix_ms.and_then(|ms| format_reset_countdown(ms, now_unix_ms));

    let seven_d_pct = pick_7d.as_ref().map(|b| b.used_pct);
    let seven_d_resets_at_unix_ms = pick_7d.as_ref().and_then(|b| b.resets_at_ms);
    let seven_d_reset_label =
        seven_d_resets_at_unix_ms.and_then(|ms| format_reset_countdown(ms, now_unix_ms));

    let pace_delta_pct =
        seven_d_pct.and_then(|used| compute_pace_delta_pct(used, seven_d_resets_at_unix_ms, now_unix_ms));

    Some(ProviderQuotaReading {
        provider: "agy".to_owned(),
        five_h_pct,
        seven_d_pct,
        pace_delta_pct,
        five_h_resets_at_unix_ms,
        seven_d_resets_at_unix_ms,
        five_h_reset_label,
        seven_d_reset_label,
        updated_unix_ms: now_unix_ms,
    })
}

/// Parses optional `$OWO_HOME/cache/usage.txt` lines (`key=value` or JSON) into a
/// [`ProviderQuotaReading`] (defaults provider to `"claude"` unless `provider=` is set).
#[must_use]
pub fn parse_usage_txt(content: &str, now_unix_ms: u64) -> Option<ProviderQuotaReading> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        let obj: Value = serde_json::from_str(trimmed).ok()?;
        let map = obj.as_object()?;
        let provider = map
            .get("provider")
            .and_then(Value::as_str)
            .map(canonical_profile_id)
            .filter(|p| *p != "generic_shell")
            .unwrap_or("claude")
            .to_owned();
        let five_h_pct = map
            .get("five_h_pct")
            .or_else(|| map.get("window_5h_pct"))
            .or_else(|| map.get("5h_pct"))
            .or_else(|| map.get("5h"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
            .map(|v| v.round() as u8);
        let seven_d_pct = map
            .get("seven_d_pct")
            .or_else(|| map.get("window_7d_pct"))
            .or_else(|| map.get("7d_pct"))
            .or_else(|| map.get("7d"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
            .map(|v| v.round() as u8);
        let five_h_resets = map
            .get("five_h_resets_at_unix_ms")
            .and_then(Value::as_u64)
            .or_else(|| {
                map.get("five_h_reset_time")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_unix_ms)
            });
        let seven_d_resets = map
            .get("seven_d_resets_at_unix_ms")
            .and_then(Value::as_u64)
            .or_else(|| {
                map.get("seven_d_reset_time")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_unix_ms)
            });
        if five_h_pct.is_none() && seven_d_pct.is_none() {
            return None;
        }
        let pace_delta_pct = seven_d_pct
            .and_then(|used| compute_pace_delta_pct(used, seven_d_resets, now_unix_ms));
        return Some(ProviderQuotaReading {
            provider,
            five_h_pct,
            seven_d_pct,
            pace_delta_pct,
            five_h_resets_at_unix_ms: five_h_resets,
            seven_d_resets_at_unix_ms: seven_d_resets,
            five_h_reset_label: five_h_resets.and_then(|ms| format_reset_countdown(ms, now_unix_ms)),
            seven_d_reset_label: seven_d_resets.and_then(|ms| format_reset_countdown(ms, now_unix_ms)),
            updated_unix_ms: now_unix_ms,
        });
    }

    let mut provider = "claude".to_owned();
    let mut five_h_pct: Option<u8> = None;
    let mut seven_d_pct: Option<u8> = None;
    let mut five_h_resets: Option<u64> = None;
    let mut seven_d_resets: Option<u64> = None;

    for raw_line in trimmed.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=').or_else(|| line.split_once(':')) else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        match key.as_str() {
            "provider" => {
                let c = canonical_profile_id(val);
                if c != "generic_shell" {
                    provider = c.to_owned();
                }
            }
            "5h" | "5h_pct" | "five_h_pct" | "window_5h_pct" => {
                if let Ok(n) = val.trim_end_matches('%').trim().parse::<f64>()
                    && n.is_finite() && (0.0..=100.0).contains(&n) {
                        five_h_pct = Some(n.round() as u8);
                    }
            }
            "7d" | "7d_pct" | "seven_d_pct" | "window_7d_pct" => {
                if let Ok(n) = val.trim_end_matches('%').trim().parse::<f64>()
                    && n.is_finite() && (0.0..=100.0).contains(&n) {
                        seven_d_pct = Some(n.round() as u8);
                    }
            }
            "5h_reset" | "five_h_reset_time" => {
                five_h_resets = parse_rfc3339_unix_ms(val);
            }
            "7d_reset" | "seven_d_reset_time" => {
                seven_d_resets = parse_rfc3339_unix_ms(val);
            }
            _ => {}
        }
    }

    if five_h_pct.is_none() && seven_d_pct.is_none() {
        return None;
    }
    let pace_delta_pct =
        seven_d_pct.and_then(|used| compute_pace_delta_pct(used, seven_d_resets, now_unix_ms));
    Some(ProviderQuotaReading {
        provider,
        five_h_pct,
        seven_d_pct,
        pace_delta_pct,
        five_h_resets_at_unix_ms: five_h_resets,
        seven_d_resets_at_unix_ms: seven_d_resets,
        five_h_reset_label: five_h_resets.and_then(|ms| format_reset_countdown(ms, now_unix_ms)),
        seven_d_reset_label: seven_d_resets.and_then(|ms| format_reset_countdown(ms, now_unix_ms)),
        updated_unix_ms: now_unix_ms,
    })
}

/// Checks whether a path looks like a credential/secret file that Layer B MUST NEVER open.
fn is_forbidden_credential_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if name.is_empty() {
        return true;
    }
    const FORBIDDEN: &[&str] = &[
        "auth.json",
        "credentials",
        "oauth",
        "token",
        "secret",
        "keychain",
        ".env",
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
    ];
    FORBIDDEN.iter().any(|marker| name.contains(marker))
}

/// Safely opens a regular, non-symlink file with `O_NOFOLLOW` and reads at most the last
/// `max_bytes` (capped at [`MAX_LOCAL_TELEMETRY_READ_BYTES`] = `64 KiB`).
///
/// Refuses symlinks, non-regular files, and any credential/token filenames.
#[must_use]
pub fn read_tail_bounded_nofollow(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    read_tail_nofollow(path, max_bytes.clamp(1, MAX_LOCAL_TELEMETRY_READ_BYTES))
}

fn read_tail_nofollow(path: &Path, cap_bytes: usize) -> Option<Vec<u8>> {
    if is_forbidden_credential_path(path) {
        return None;
    }
    let cap = cap_bytes.max(1) as u64;
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    if len == 0 {
        return Some(Vec::new());
    }
    if len > cap {
        file.seek(SeekFrom::Start(len - cap)).ok()?;
    }
    let mut buf = Vec::with_capacity(len.min(cap) as usize);
    file.take(cap).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn read_head_bounded_nofollow(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    if is_forbidden_credential_path(path) {
        return None;
    }
    let cap = max_bytes.clamp(1, MAX_LOCAL_TELEMETRY_READ_BYTES) as u64;
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut buf = Vec::with_capacity((meta.len().min(cap)) as usize);
    file.take(cap).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Dispatches bounded Layer B read-only local transcript telemetry probing for `profile_id`.
#[must_use]
pub fn probe_local_ctx_for_profile(
    profile_id: &str,
    probe: &LocalSessionProbe<'_>,
) -> Option<AgentCtxReading> {
    match canonical_profile_id(profile_id) {
        "agy" => probe_agy_local_ctx(probe),
        "claude" => probe_claude_local_ctx(probe),
        "codex" => probe_codex_local_ctx(probe),
        "gemini" => probe_gemini_local_ctx(probe),
        _ => None,
    }
}

fn sanitize_safe_id(raw: &str) -> Option<&str> {
    let t = raw.trim();
    if t.is_empty()
        || t.len() > 128
        || t.starts_with('.')
        || t.contains("..")
        || !t
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    Some(t)
}

fn extract_flag_value<'a>(args: &'a [String], flags: &[&str]) -> Option<&'a str> {
    for (idx, arg) in args.iter().enumerate() {
        for &flag in flags {
            if arg == flag {
                if let Some(val) = args
                    .get(idx + 1)
                    .map(String::as_str)
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                {
                    return Some(val);
                }
                continue;
            }
            if let Some(rest) = arg.strip_prefix(flag).and_then(|r| r.strip_prefix('='))
                && !rest.is_empty()
                && !rest.starts_with('-')
            {
                return Some(rest);
            }
        }
    }
    None
}

fn has_resume_flag(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--resume" | "-r" | "--continue" | "-c" | "--conversation" | "--session-id" | "resume" | "--last"
        ) || arg.starts_with("--resume=")
            || arg.starts_with("--conversation=")
            || arg.starts_with("--session-id=")
    })
}

fn file_mtime_regular(path: &Path) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    meta.modified().ok()
}

fn mtime_meets_agent_start(
    mtime: SystemTime,
    agent_start_time: Option<SystemTime>,
    is_resuming: bool,
) -> bool {
    if is_resuming {
        return true;
    }
    match agent_start_time {
        Some(start) => mtime >= start,
        None => true,
    }
}

fn path_is_under_root(path: &Path, root: &Path, root_canon: Option<&Path>) -> bool {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    if path.starts_with(root) {
        return true;
    }
    if let Some(rc) = root_canon {
        if path.starts_with(rc) {
            return true;
        }
        if let Ok(pc) = fs::canonicalize(path)
            && pc.starts_with(rc)
        {
            return true;
        }
    }
    false
}

fn find_matching_open_path<'a>(
    open_paths: &'a [PathBuf],
    root: &Path,
    predicate: impl Fn(&Path) -> bool,
) -> Option<&'a Path> {
    if open_paths.is_empty() {
        return None;
    }
    let root_canon = fs::canonicalize(root).ok();
    open_paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|p| path_is_under_root(p, root, root_canon.as_deref()) && predicate(p))
        .filter_map(|p| file_mtime_regular(p).map(|mtime| (mtime, p)))
        .max_by_key(|(mtime, _)| *mtime)
        .map(|(_, p)| p)
}

fn probe_agy_local_ctx(probe: &LocalSessionProbe<'_>) -> Option<AgentCtxReading> {
    let home = probe.home_dir?;
    let agy_root = home.join(".gemini").join("antigravity-cli");
    let brain_root = agy_root.join("brain");

    // 1. Direct UUID from `--resume` / `--conversation` / `-r` (never falls through on miss).
    if let Some(raw_id) = extract_flag_value(probe.fg_args, &["--resume", "--conversation", "-r"]) {
        let safe_id = sanitize_safe_id(raw_id)?;
        let path = brain_root
            .join(safe_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        return parse_agy_transcript_tail(&path);
    }

    // 2. Open-FD disambiguator directly pointing to this process's transcript.
    if let Some(open_transcript) = find_matching_open_path(probe.open_paths, &brain_root, |p| {
        p.file_name().and_then(|n| n.to_str()) == Some("transcript.jsonl")
    }) {
        return parse_agy_transcript_tail(open_transcript);
    }

    // 3. CWD-scoped lookup via `cache/last_conversations.json` (never falls back globally).
    if probe.shared_cwd_ambiguous {
        return None;
    }
    let cwd = probe.cwd?;
    let cache_path = agy_root.join("cache").join("last_conversations.json");
    let bytes = read_head_bounded_nofollow(&cache_path, MAX_LOCAL_TELEMETRY_READ_BYTES)?;
    let Value::Object(map) = serde_json::from_slice::<Value>(&bytes).ok()? else {
        return None;
    };
    let cwd_str = cwd.to_string_lossy();
    let canon_cwd = fs::canonicalize(cwd)
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let matched_id = map
        .get(cwd_str.as_ref())
        .and_then(Value::as_str)
        .or_else(|| {
            canon_cwd
                .as_deref()
                .and_then(|c| map.get(c))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            let target_canon = canon_cwd.as_deref()?;
            map.iter().find_map(|(k, v)| {
                let val = v.as_str()?;
                let canon_k = fs::canonicalize(k).ok()?;
                (canon_k.to_string_lossy().as_ref() == target_canon).then_some(val)
            })
        });
    let safe_id = matched_id.and_then(sanitize_safe_id)?;
    let path = brain_root
        .join(safe_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let mtime = file_mtime_regular(&path)?;
    if !mtime_meets_agent_start(mtime, probe.agent_start_time, has_resume_flag(probe.fg_args)) {
        return None;
    }
    parse_agy_transcript_tail(&path)
}

fn parse_agy_transcript_tail(path: &Path) -> Option<AgentCtxReading> {
    let bytes = read_tail_nofollow(path, MAX_MATCHED_TRANSCRIPT_TAIL_BYTES)?;
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || !trimmed.contains("PLANNER_RESPONSE") {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
            continue;
        }
        let usage_obj = obj.get("usage").and_then(Value::as_object).unwrap_or(&obj);
        let input_tokens = usage_obj.get("input_tokens").and_then(Value::as_u64);
        let cache_read = usage_obj
            .get("cache_read_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let Some(input) = input_tokens else {
            continue;
        };
        let used = input.saturating_add(cache_read);
        let model = obj
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let window = model
            .as_deref()
            .and_then(model_context_window_tokens)
            .unwrap_or(1_048_576);
        let ctx_pct = ((used as f64 / window as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        return Some(AgentCtxReading {
            ctx_pct,
            model,
            quota: None,
        });
    }
    None
}

fn encode_claude_slug_variants(path: &Path, out: &mut Vec<String>) {
    let raw = path.to_string_lossy();
    let slug_strict: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    let slug_slash = raw.replace(['/', '\\'], "-");
    if !out.contains(&slug_strict) {
        out.push(slug_strict);
    }
    if !out.contains(&slug_slash) {
        out.push(slug_slash);
    }
}

fn encode_claude_project_slug(cwd: &Path) -> Vec<String> {
    let mut out = Vec::with_capacity(4);
    if let Ok(canon) = fs::canonicalize(cwd) {
        encode_claude_slug_variants(&canon, &mut out);
    }
    encode_claude_slug_variants(cwd, &mut out);
    out
}

fn lookup_claude_catalog_window(claude_dir: &Path, model: &str) -> Option<u64> {
    let catalog_dir = claude_dir.join("cache").join("model-catalog");
    let rd = fs::read_dir(catalog_dir).ok()?;
    for entry in rd.flatten().take(16) {
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if !name.ends_with("-cc.json") {
            continue;
        }
        let Some(bytes) = read_head_bounded_nofollow(&path, MAX_LOCAL_TELEMETRY_READ_BYTES) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if let Some(found) = find_model_max_input_tokens(&val, model) {
            return Some(found);
        }
    }
    None
}

fn find_model_max_input_tokens(val: &Value, model: &str) -> Option<u64> {
    match val {
        Value::Object(map) => {
            if let Some(entry) = map.get(model).and_then(Value::as_object)
                && let Some(max) = entry
                    .get("max_input_tokens")
                    .or_else(|| entry.get("context_window"))
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                {
                    return Some(max);
                }
            if (map.get("id").and_then(Value::as_str) == Some(model)
                || map.get("model").and_then(Value::as_str) == Some(model))
                && let Some(max) = map
                    .get("max_input_tokens")
                    .or_else(|| map.get("context_window"))
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                {
                    return Some(max);
                }
            for child in map.values() {
                if let Some(found) = find_model_max_input_tokens(child, model) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|item| find_model_max_input_tokens(item, model)),
        _ => None,
    }
}

fn probe_claude_local_ctx(probe: &LocalSessionProbe<'_>) -> Option<AgentCtxReading> {
    let claude_dir = probe
        .claude_config_dir
        .map(Path::to_path_buf)
        .or_else(|| probe.home_dir.map(|h| h.join(".claude")))?;
    let projects_root = claude_dir.join("projects");
    let project_dir = probe.cwd.and_then(|cwd| {
        encode_claude_project_slug(cwd)
            .into_iter()
            .map(|slug| projects_root.join(slug))
            .find(|candidate| candidate.is_dir())
    });

    // 1. Direct `--resume` / `-r` / `--session-id` (never falls through on miss).
    if let Some(raw_id) = extract_flag_value(probe.fg_args, &["--resume", "-r", "--session-id"]) {
        let safe_id = sanitize_safe_id(raw_id)?;
        let fname = format!("{safe_id}.jsonl");
        if let Some(ref pdir) = project_dir {
            let direct = pdir.join(&fname);
            if file_mtime_regular(&direct).is_some() {
                return parse_claude_transcript_tail(&direct, &claude_dir);
            }
        }
        if let Ok(rd) = fs::read_dir(&projects_root) {
            for entry in rd.flatten().take(MAX_TRANSCRIPT_SCAN_ENTRIES) {
                let candidate = entry.path().join(&fname);
                if file_mtime_regular(&candidate).is_some() {
                    return parse_claude_transcript_tail(&candidate, &claude_dir);
                }
            }
        }
        return None;
    }

    // 2. Open-FD disambiguator directly pointing to this process's main transcript
    //    (excludes `subagents/agent-*.jsonl` sidechains).
    if let Some(open_jsonl) = find_matching_open_path(probe.open_paths, &projects_root, |p| {
        p.extension().and_then(|e| e.to_str()) == Some("jsonl")
            && !p
                .components()
                .any(|c| c.as_os_str().to_str() == Some("subagents"))
    }) {
        return parse_claude_transcript_tail(open_jsonl, &claude_dir);
    }

    // 3. CWD-scoped project dir scan: sort by mtime before capping, check only the single newest file.
    if probe.shared_cwd_ambiguous {
        return None;
    }
    let project_dir = project_dir?;

    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in fs::read_dir(&project_dir)
        .ok()?
        .flatten()
        .take(MAX_TRANSCRIPT_SCAN_ENTRIES)
    {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(mtime) = file_mtime_regular(&path) {
            files.push((mtime, path));
        }
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.0));

    let (mtime, path) = files.into_iter().next()?;
    if !mtime_meets_agent_start(mtime, probe.agent_start_time, has_resume_flag(probe.fg_args)) {
        return None;
    }
    parse_claude_transcript_tail(&path, &claude_dir)
}

fn parse_claude_transcript_tail(path: &Path, claude_dir: &Path) -> Option<AgentCtxReading> {
    let bytes = read_tail_nofollow(path, MAX_MATCHED_TRANSCRIPT_TAIL_BYTES)?;
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || !trimmed.contains("\"assistant\"") {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if obj.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(msg) = obj.get("message").and_then(Value::as_object) else {
            continue;
        };
        let Some(usage) = msg.get("usage").and_then(Value::as_object) else {
            continue;
        };
        let input = usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cache_create = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_read = usage
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let used = input
            .saturating_add(cache_create)
            .saturating_add(cache_read);
        if used == 0 && usage.get("input_tokens").is_none() {
            continue;
        }
        let model = msg
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let window = model
            .as_deref()
            .and_then(|m| {
                lookup_claude_catalog_window(claude_dir, m)
                    .or_else(|| model_context_window_tokens(m))
            })
            .unwrap_or(200_000);
        let ctx_pct = ((used as f64 / window as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        return Some(AgentCtxReading {
            ctx_pct,
            model,
            quota: None,
        });
    }
    None
}

fn probe_codex_local_ctx(probe: &LocalSessionProbe<'_>) -> Option<AgentCtxReading> {
    let codex_home = probe
        .codex_home
        .map(Path::to_path_buf)
        .or_else(|| probe.home_dir.map(|h| h.join(".codex")))?;
    let sessions_root = codex_home.join("sessions");
    if !sessions_root.is_dir() {
        return None;
    }

    // 1. Direct `--resume` / `-r` / `resume <id>` (never falls through on miss).
    if let Some(raw_id) = extract_flag_value(probe.fg_args, &["--resume", "-r", "resume"]) {
        let rid = sanitize_safe_id(raw_id)?;
        let mut rollouts: Vec<(SystemTime, PathBuf)> = Vec::new();
        collect_codex_rollouts(&sessions_root, 0, &mut rollouts);
        rollouts.sort_by_key(|a| std::cmp::Reverse(a.0));
        let (_, path) = rollouts.into_iter().find(|(_, p)| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|fname| fname.contains(rid))
        })?;
        return parse_codex_rollout_tail(&path, probe.now_unix_ms);
    }

    // 2. Open-FD disambiguator directly pointing to this process's rollout.
    if let Some(open_rollout) = find_matching_open_path(probe.open_paths, &sessions_root, |p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|fname| fname.starts_with("rollout-") && fname.ends_with(".jsonl"))
    }) {
        return parse_codex_rollout_tail(open_rollout, probe.now_unix_ms);
    }

    // 3. CWD-scoped rollout match (never falls back globally when `cwd` is absent or ambiguous).
    if probe.shared_cwd_ambiguous {
        return None;
    }
    let cwd = probe.cwd?;

    let mut rollouts: Vec<(SystemTime, PathBuf)> = Vec::new();
    collect_codex_rollouts(&sessions_root, 0, &mut rollouts);
    rollouts.sort_by_key(|a| std::cmp::Reverse(a.0));

    let cwd_norm = fs::canonicalize(cwd)
        .unwrap_or_else(|_| cwd.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let cwd_raw = cwd.to_string_lossy().into_owned();

    // Locate ONLY the single newest rollout for this CWD; never fall through to older rollouts.
    let (mtime, path) = rollouts
        .into_iter()
        .take(64)
        .find(|(_, p)| codex_rollout_matches_cwd(p, Some(cwd_raw.as_str()), Some(cwd_norm.as_str())))?;
    if !mtime_meets_agent_start(mtime, probe.agent_start_time, has_resume_flag(probe.fg_args)) {
        return None;
    }
    parse_codex_rollout_tail(&path, probe.now_unix_ms)
}

fn collect_codex_rollouts(dir: &Path, depth: usize, out: &mut Vec<(SystemTime, PathBuf)>) {
    if depth > 4 || out.len() >= 512 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    // Reverse lexical sort visits newest `YYYY/MM/DD` directories first.
    entries.sort_by(|a, b| b.cmp(a));
    for path in entries {
        if out.len() >= 512 {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_dir() {
            collect_codex_rollouts(&path, depth + 1, out);
        } else if meta.file_type().is_file() {
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if fname.starts_with("rollout-") && fname.ends_with(".jsonl") {
                out.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), path));
            }
        }
    }
}

fn codex_rollout_matches_cwd(path: &Path, cwd_raw: Option<&str>, cwd_canon: Option<&str>) -> bool {
    let Some(head) = read_head_bounded_nofollow(path, 8 * 1024) else {
        return false;
    };
    let text = String::from_utf8_lossy(&head);
    for line in text.lines().take(6) {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let meta_cwd = obj
            .get("payload")
            .and_then(|p| p.get("cwd"))
            .or_else(|| obj.get("cwd"))
            .and_then(Value::as_str);
        if let Some(mc) = meta_cwd {
            if cwd_raw == Some(mc) || cwd_canon == Some(mc) {
                return true;
            }
            if let Ok(canon_mc) = fs::canonicalize(mc) {
                let mc_str = canon_mc.to_string_lossy();
                if cwd_canon == Some(mc_str.as_ref()) || cwd_raw == Some(mc_str.as_ref()) {
                    return true;
                }
            }
        }
    }
    false
}

fn parse_codex_rollout_tail(path: &Path, now_unix_ms: u64) -> Option<AgentCtxReading> {
    let bytes = read_tail_nofollow(path, MAX_MATCHED_TRANSCRIPT_TAIL_BYTES)?;
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || !trimmed.contains("token_count") {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let payload = if obj.get("type").and_then(Value::as_str) == Some("token_count") {
            &obj
        } else if obj
            .get("payload")
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            == Some("token_count")
        {
            obj.get("payload").and_then(Value::as_object)?
        } else {
            continue;
        };

        let info = payload.get("info").and_then(Value::as_object);
        let total_tokens = info
            .and_then(|i| i.get("last_token_usage"))
            .and_then(Value::as_object)
            .and_then(|u| {
                // Codex `input_tokens` already includes `cached_input_tokens`; never double-count.
                u.get("total_tokens")
                    .and_then(Value::as_u64)
                    .or_else(|| u.get("input_tokens").and_then(Value::as_u64))
            });
        let window = info
            .and_then(|i| i.get("model_context_window"))
            .and_then(Value::as_u64)
            .filter(|&w| w > 0);
        let (Some(used), Some(win)) = (total_tokens, window) else {
            continue;
        };
        let ctx_pct = ((used as f64 / win as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;

        let rate_limits = payload
            .get("rate_limits")
            .or_else(|| info.and_then(|i| i.get("rate_limits")))
            .and_then(Value::as_object);
        let quota = rate_limits.and_then(|rl| parse_codex_rate_limits(rl, now_unix_ms));

        return Some(AgentCtxReading {
            ctx_pct,
            model: None,
            quota,
        });
    }
    None
}

fn parse_codex_rate_limits(
    rl: &serde_json::Map<String, Value>,
    now_unix_ms: u64,
) -> Option<ProviderQuotaReading> {
    let mut five_h_pct: Option<u8> = None;
    let mut seven_d_pct: Option<u8> = None;
    let mut five_h_resets: Option<u64> = None;
    let mut seven_d_resets: Option<u64> = None;

    for slot_key in ["primary", "secondary"] {
        let Some(slot) = rl.get(slot_key).and_then(Value::as_object) else {
            continue;
        };
        let window_mins = slot.get("window_minutes").and_then(Value::as_u64);
        let used_pct = slot
            .get("used_percent")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
            .map(|v| v.round() as u8);
        let resets_at_ms = slot
            .get("resets_at")
            .and_then(Value::as_u64)
            .and_then(|secs| secs.checked_mul(1_000));

        // Guard against stale/expired rate-limit snapshots (Pillar 6 truthfulness).
        if let Some(resets) = resets_at_ms
            && resets <= now_unix_ms {
                continue;
            }

        match window_mins {
            Some(300) => {
                five_h_pct = used_pct;
                five_h_resets = resets_at_ms;
            }
            Some(10_080) => {
                seven_d_pct = used_pct;
                seven_d_resets = resets_at_ms;
            }
            _ => {}
        }
    }

    if five_h_pct.is_none() && seven_d_pct.is_none() {
        return None;
    }

    let pace_delta_pct =
        seven_d_pct.and_then(|used| compute_pace_delta_pct(used, seven_d_resets, now_unix_ms));

    Some(ProviderQuotaReading {
        provider: "codex".to_owned(),
        five_h_pct,
        seven_d_pct,
        pace_delta_pct,
        five_h_resets_at_unix_ms: five_h_resets,
        seven_d_resets_at_unix_ms: seven_d_resets,
        five_h_reset_label: five_h_resets.and_then(|ms| format_reset_countdown(ms, now_unix_ms)),
        seven_d_reset_label: seven_d_resets.and_then(|ms| format_reset_countdown(ms, now_unix_ms)),
        updated_unix_ms: now_unix_ms,
    })
}

fn gemini_project_dir_matches_cwd(
    entry_dir: &Path,
    cwd_raw: &str,
    cwd_canon: Option<&str>,
    sha_raw: &str,
    sha_canon: Option<&str>,
) -> bool {
    let dir_name = entry_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if dir_name.eq_ignore_ascii_case(sha_raw)
        || sha_canon.is_some_and(|sc| dir_name.eq_ignore_ascii_case(sc))
    {
        return true;
    }
    let root_marker = entry_dir.join(".project_root");
    if let Some(bytes) = read_head_bounded_nofollow(&root_marker, 4 * 1024) {
        let text = String::from_utf8_lossy(&bytes);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            if trimmed == cwd_raw || cwd_canon == Some(trimmed) {
                return true;
            }
            if let Ok(canon_marker) = fs::canonicalize(trimmed) {
                let cm = canon_marker.to_string_lossy();
                if cm.as_ref() == cwd_raw || cwd_canon == Some(cm.as_ref()) {
                    return true;
                }
            }
        }
    }
    false
}

fn gemini_session_matches_resume_id(path: &Path, safe_id: &str) -> bool {
    // Reject short numeric indices (`--resume 1`) that could falsely match date/time digits.
    if safe_id.len() <= 4 && safe_id.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if fname.contains(safe_id) {
        return true;
    }
    // Real Gemini CLI names session files `session-YYYY-MM-DDTHH-MM-<8hex>.json` using the
    // first 8 hex characters of the 36-char UUID.
    if safe_id.len() >= 8 {
        let prefix8 = &safe_id[..8];
        if prefix8.bytes().all(|b| b.is_ascii_hexdigit())
            && fname.contains(&format!("-{prefix8}."))
        {
            return true;
        }
    }
    false
}

fn collect_gemini_chats_in_project(project_dir: &Path, out: &mut Vec<(SystemTime, PathBuf)>) {
    let chats_dir = project_dir.join("chats");
    if !chats_dir.is_dir() {
        return;
    }
    if let Ok(rd) = fs::read_dir(&chats_dir) {
        for f in rd.flatten().take(MAX_TRANSCRIPT_SCAN_ENTRIES) {
            let path = f.path();
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if fname.starts_with("session-")
                && (fname.ends_with(".json") || fname.ends_with(".jsonl"))
                && let Some(mtime) = file_mtime_regular(&path)
            {
                out.push((mtime, path));
            }
        }
    }
}

fn probe_gemini_local_ctx(probe: &LocalSessionProbe<'_>) -> Option<AgentCtxReading> {
    let home = probe.home_dir?;
    let tmp_root = home.join(".gemini").join("tmp");
    if !tmp_root.is_dir() {
        return None;
    }

    // 1. Open-FD disambiguator directly pointing to this process's session transcript.
    if let Some(open_chat) = find_matching_open_path(probe.open_paths, &tmp_root, |p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|fname| {
                fname.starts_with("session-")
                    && (fname.ends_with(".json") || fname.ends_with(".jsonl"))
            })
    }) {
        return parse_gemini_session_tail(open_chat);
    }

    let raw_resume = extract_flag_value(probe.fg_args, &["--resume", "-r"]);
    let resume_is_latest = raw_resume.is_some_and(|v| v.eq_ignore_ascii_case("latest"));
    let explicit_resume_id = raw_resume
        .filter(|v| !v.eq_ignore_ascii_case("latest"))
        .and_then(sanitize_safe_id);

    // Short-circuit before any directory scan when shared CWD is ambiguous without an explicit ID.
    if explicit_resume_id.is_none() && probe.shared_cwd_ambiguous {
        return None;
    }

    let mut chat_files: Vec<(SystemTime, PathBuf)> = Vec::new();
    if let Some(cwd) = probe.cwd {
        // 2. Scope strictly to `~/.gemini/tmp/<project>/` matching `cwd` (via sha256 or `.project_root`).
        let cwd_raw = cwd.to_string_lossy().into_owned();
        let cwd_canon = fs::canonicalize(cwd)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let sha_raw = crate::hash::sha256_hex(cwd_raw.as_bytes());
        let sha_canon = cwd_canon
            .as_deref()
            .map(|c| crate::hash::sha256_hex(c.as_bytes()));

        for entry in fs::read_dir(&tmp_root)
            .ok()?
            .flatten()
            .take(MAX_TRANSCRIPT_SCAN_ENTRIES)
        {
            let entry_path = entry.path();
            if gemini_project_dir_matches_cwd(
                &entry_path,
                &cwd_raw,
                cwd_canon.as_deref(),
                &sha_raw,
                sha_canon.as_deref(),
            ) {
                collect_gemini_chats_in_project(&entry_path, &mut chat_files);
            }
        }
    } else if explicit_resume_id.is_some() {
        // Only when an explicit `--resume <id>` is provided without a known CWD, scan projects
        // strictly for that exact ID match (never falls back to newest unrelated session).
        for entry in fs::read_dir(&tmp_root)
            .ok()?
            .flatten()
            .take(MAX_TRANSCRIPT_SCAN_ENTRIES)
        {
            collect_gemini_chats_in_project(&entry.path(), &mut chat_files);
        }
    } else {
        return None;
    }
    chat_files.sort_by_key(|a| std::cmp::Reverse(a.0));

    // Direct `--resume <id>` matching a specific session file (never falls through).
    if let Some(safe_id) = explicit_resume_id {
        let (_, path) = chat_files
            .into_iter()
            .find(|(_, p)| gemini_session_matches_resume_id(p, safe_id))?;
        return parse_gemini_session_tail(&path);
    }

    let (mtime, path) = chat_files.into_iter().next()?;
    let is_resuming = resume_is_latest || has_resume_flag(probe.fg_args);
    if !mtime_meets_agent_start(mtime, probe.agent_start_time, is_resuming) {
        return None;
    }
    parse_gemini_session_tail(&path)
}

fn parse_gemini_session_tail(path: &Path) -> Option<AgentCtxReading> {
    let bytes = read_tail_nofollow(path, MAX_MATCHED_TRANSCRIPT_TAIL_BYTES)?;
    let text = String::from_utf8_lossy(&bytes);

    // 1. Try whole JSON document (`session-*.json` with `messages[].tokens.input`).
    if let Ok(val) = serde_json::from_str::<Value>(text.trim())
        && let Some(reading) = extract_gemini_tokens_from_value(&val)
    {
        return Some(reading);
    }

    // 2. JSONL lines (reverse scan for latest `tokens.input`).
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || !trimmed.contains("\"tokens\"") {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && let Some(reading) = extract_gemini_tokens_from_value(&val)
        {
            return Some(reading);
        }
    }

    // 3. Large truncated pretty-printed `session-*.json` tail fallback: extract the last
    //    complete `"tokens": { ... }` object + nearest enclosing `"model": "..."` without
    //    ever falling through to another session's file.
    parse_truncated_gemini_pretty_tail(&text)
}

fn extract_quoted_json_field(slice: &str, key: &str, search_reverse: bool) -> Option<String> {
    let key_idx = if search_reverse {
        slice.rfind(key)?
    } else {
        slice.find(key)?
    };
    let rest = slice.get(key_idx + key.len()..)?;
    let after_colon = rest.trim_start().strip_prefix(':')?.trim_start();
    let quoted = after_colon.strip_prefix('"')?;
    let end_q = quoted.find('"')?;
    let val = quoted.get(..end_q)?.trim();
    (!val.is_empty()).then(|| val.to_owned())
}

fn parse_truncated_gemini_pretty_tail(text: &str) -> Option<AgentCtxReading> {
    for (idx, _) in text.rmatch_indices("\"tokens\"") {
        let Some(after_key) = text.get(idx + "\"tokens\"".len()..) else {
            continue;
        };
        let Some(after_colon) = after_key.trim_start().strip_prefix(':').map(str::trim_start)
        else {
            continue;
        };
        if !after_colon.starts_with('{') {
            continue;
        }
        let Some(close_pos) = after_colon.find('}') else {
            continue;
        };
        let Some(obj_slice) = after_colon.get(..=close_pos) else {
            continue;
        };
        let Ok(Value::Object(tokens_map)) = serde_json::from_str::<Value>(obj_slice) else {
            continue;
        };
        let Some(input) = tokens_map.get("input").and_then(Value::as_u64) else {
            continue;
        };

        // Real Gemini CLI `MessageRecord` serializes `"model"` after `"tokens"`; inspect a
        // bounded UTF-8-safe window after `}` first, then fall back to before `"tokens"`.
        let after_obj = after_colon.get(close_pos + 1..).unwrap_or_default();
        let mut after_end = after_obj.len().min(2_048);
        while after_end > 0 && !after_obj.is_char_boundary(after_end) {
            after_end -= 1;
        }
        let after_slice = after_obj.get(..after_end).unwrap_or_default();

        let mut before_start = idx.saturating_sub(2_048);
        while before_start < idx && !text.is_char_boundary(before_start) {
            before_start += 1;
        }
        let before_slice = text.get(before_start..idx).unwrap_or_default();

        let model = extract_quoted_json_field(after_slice, "\"model\"", false)
            .or_else(|| extract_quoted_json_field(before_slice, "\"model\"", true));
        let window = model
            .as_deref()
            .and_then(model_context_window_tokens)
            .unwrap_or(1_048_576);
        let ctx_pct = ((input as f64 / window as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        return Some(AgentCtxReading {
            ctx_pct,
            model,
            quota: None,
        });
    }
    None
}

fn extract_gemini_tokens_from_value(val: &Value) -> Option<AgentCtxReading> {
    if let Some(messages) = val.get("messages").and_then(Value::as_array) {
        for msg in messages.iter().rev() {
            if let Some(reading) = extract_gemini_message_tokens(msg) {
                return Some(reading);
            }
        }
    }
    extract_gemini_message_tokens(val)
}

fn extract_gemini_message_tokens(msg: &Value) -> Option<AgentCtxReading> {
    let tokens = msg.get("tokens").and_then(Value::as_object)?;
    // CRITICAL: Gemini CLI's `tokens.input` ALREADY includes cached tokens; NEVER add `tokens.cached`!
    let input = tokens.get("input").and_then(Value::as_u64)?;
    let model = msg
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let window = model
        .as_deref()
        .and_then(model_context_window_tokens)
        .unwrap_or(1_048_576);
    let ctx_pct = ((input as f64 / window as f64) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8;
    Some(AgentCtxReading {
        ctx_pct,
        model,
        quota: None,
    })
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_profile::{
        builtin_agent_profiles, AgentProfile, AiderProfile, AgyProfile, ClaudeProfile,
        CodexProfile, GeminiProfile, OpenCodeProfile, SEVEN_DAY_WINDOW_SECS,
    };

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "owo-ctl-agent-profile-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn layer_a_ctx_and_truthful_negative_cases_across_all_profiles() {
        // Claude
        assert_eq!(ClaudeProfile.parse_ctx_pct("Context left until auto-compact: 18%"), Some(82));
        assert_eq!(ClaudeProfile.parse_ctx_pct("Context: 42%"), Some(42));
        assert_eq!(ClaudeProfile.parse_ctx_pct("ctx 84k/200k"), Some(42));

        // Codex
        assert_eq!(CodexProfile.parse_ctx_pct("gpt-5 · 73% context left"), Some(27));
        assert_eq!(CodexProfile.parse_ctx_pct("Context 41% used"), Some(41));

        // Gemini (legacy left + v0.32.1+ used)
        assert_eq!(GeminiProfile.parse_ctx_pct("gemini-2.5-pro (92% context left)"), Some(8));
        assert_eq!(GeminiProfile.parse_ctx_pct("gemini-2.5-pro (8% context used)"), Some(8));

        // OpenCode (inline tokens+pct, stacked Context/used, token ratio)
        assert_eq!(OpenCodeProfile.parse_ctx_pct("42,100 tokens (21%)"), Some(21));
        assert_eq!(OpenCodeProfile.parse_ctx_pct("Context\n21% used"), Some(21));
        assert_eq!(OpenCodeProfile.parse_ctx_pct("42k / 200k tokens"), Some(21));

        // Aider (/tokens multi-line exact ratio; default single-line returns truthful None!)
        assert_eq!(
            AiderProfile.parse_ctx_pct("12,800 tokens total\n128,000 tokens max context window size"),
            Some(10)
        );
        assert_eq!(
            AiderProfile.parse_ctx_pct("Tokens: 12.4k sent, 320 received."),
            None
        );

        // Non-context percentages stay truthfully None for every profile.
        for profile in builtin_agent_profiles() {
            assert_eq!(profile.parse_ctx_pct("CPU 45% RAM 60% SSD 55%"), None);
            assert_eq!(profile.parse_ctx_pct("battery 42% left"), None);
            assert_eq!(profile.parse_ctx_pct("5h: 28% left · 7d: 46% remaining"), None);
            assert_eq!(profile.parse_ctx_pct("https://example.com/120k/200k"), None);
        }
    }

    #[test]
    fn layer_a_activity_signals_needs_attention_before_busy_and_claude_esc_fix() {
        // Claude permission prompt with `Esc to cancel` MUST be NeedsAttention, NOT Busy!
        assert_eq!(
            ClaudeProfile.detect_busy_state(&[
                "Do you want to run `cargo test`?",
                "1. Yes, allow once",
                "Esc to cancel · Enter to confirm",
            ]),
            AgentActivitySignal::NeedsAttention
        );
        // Standalone `esc to cancel` is NOT Busy!
        assert_eq!(
            ClaudeProfile.detect_busy_state(&["Esc to cancel"]),
            AgentActivitySignal::Neutral
        );
        // `esc to interrupt` IS Busy!
        assert_eq!(
            ClaudeProfile.detect_busy_state(&["esc to interrupt"]),
            AgentActivitySignal::Busy
        );
        // Claude whimsical spinner verb IS Busy!
        assert_eq!(
            ClaudeProfile.detect_busy_state(&["✻ Percolating…"]),
            AgentActivitySignal::Busy
        );
        // Claude placeholder prompt IS IdlePrompt!
        assert_eq!(
            ClaudeProfile.detect_busy_state(&["❯ Try \"fix typecheck errors\""]),
            AgentActivitySignal::IdlePrompt
        );

        // Codex approval + idle placeholder
        assert_eq!(
            CodexProfile.detect_busy_state(&["Would you like to run `git status`?", "Yes, proceed"]),
            AgentActivitySignal::NeedsAttention
        );
        assert_eq!(
            CodexProfile.detect_busy_state(&["› Ask Codex to do anything"]),
            AgentActivitySignal::IdlePrompt
        );

        // Gemini confirmation + idle prompt
        assert_eq!(
            GeminiProfile.detect_busy_state(&["Waiting for confirmation", "Allow once"]),
            AgentActivitySignal::NeedsAttention
        );
        assert_eq!(
            GeminiProfile.detect_busy_state(&["> Type your message"]),
            AgentActivitySignal::IdlePrompt
        );

        // OpenCode busy, attention, idle
        assert_eq!(
            OpenCodeProfile.detect_busy_state(&["esc interrupt"]),
            AgentActivitySignal::Busy
        );
        assert_eq!(
            OpenCodeProfile.detect_busy_state(&["Permission required", "Allow once", "Reject"]),
            AgentActivitySignal::NeedsAttention
        );
        assert_eq!(
            OpenCodeProfile.detect_busy_state(&["Ask anything..."]),
            AgentActivitySignal::IdlePrompt
        );

        // Aider busy, attention, idle
        assert_eq!(
            AiderProfile.detect_busy_state(&["Waiting for claude-3.7-sonnet..."]),
            AgentActivitySignal::Busy
        );
        assert_eq!(
            AiderProfile.detect_busy_state(&["Run shell command? (Y)es/(N)o"]),
            AgentActivitySignal::NeedsAttention
        );
        assert_eq!(
            AiderProfile.detect_busy_state(&["architect>"]),
            AgentActivitySignal::IdlePrompt
        );
    }

    #[test]
    fn parse_agy_usage_json_extracts_gemini_5h_7d_and_derived_pace() {
        let sample = r#"{
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.71,"reset_time":"2026-12-20T04:12:42Z"},
                                {"id":"gemini-5h","window":"5h","remaining_fraction":0.88,"reset_time":"2026-12-14T18:26:53Z"}
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {"id":"3p-weekly","window":"weekly","remaining_fraction":1.0},
                                {"id":"3p-5h","window":"5h","remaining_fraction":1.0}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let now_ms = parse_rfc3339_unix_ms("2026-12-16T16:12:42Z").unwrap_or(0);
        let q = parse_agy_usage_json(sample, now_ms);
        assert!(q.is_some());
        if let Some(q) = q {
            assert_eq!(q.provider, "agy");
            assert_eq!(q.five_h_pct, Some(12));
            assert_eq!(q.seven_d_pct, Some(29));
            // 3.5 days remaining = 50% elapsed, 29% used => +21% slack!
            assert_eq!(q.pace_delta_pct, Some(21));
            assert!(q.seven_d_reset_label.is_some());
        }
    }

    #[test]
    fn layer_b_agy_claude_codex_gemini_bounded_tempdir_fixtures() {
        let root = temp_test_dir("layer-b");
        let now_ms: u64 = 1_800_000_000_000;

        // 1. Agy transcript fixture (`gemini-4-neon-high` window = 524_288).
        let conv_id = "conv-1234-abcd";
        let agy_log = root
            .join(".gemini/antigravity-cli/brain")
            .join(conv_id)
            .join(".system_generated/logs/transcript.jsonl");
        let _ = fs::create_dir_all(agy_log.parent().unwrap_or(&root));
        let _ = fs::write(
            &agy_log,
            "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":52429,\"cache_read_tokens\":52429}\n",
        );
        let agy_args = vec!["--resume".to_owned(), conv_id.to_owned()];
        let agy_probe = LocalSessionProbe {
            cwd: Some(&root),
            fg_args: &agy_args,
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: None,
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        let agy_res = AgyProfile.probe_local_ctx(&agy_probe);
        assert_eq!(agy_res.as_ref().map(|r| r.ctx_pct), Some(20));
        assert_eq!(
            agy_res.as_ref().and_then(|r| r.model.as_deref()),
            Some("gemini-4-neon-high")
        );

        // 2. Claude project JSONL fixture + model-catalog override.
        let project_cwd = root.join("workspace/demo");
        let _ = fs::create_dir_all(&project_cwd);
        let slug = encode_claude_project_slug(&project_cwd)[0].clone();
        let claude_proj = root.join(".claude/projects").join(slug);
        let _ = fs::create_dir_all(&claude_proj);
        let _ = fs::write(
            claude_proj.join("turn.jsonl"),
            "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":20000,\"cache_creation_input_tokens\":10000,\"cache_read_input_tokens\":30000}}}\n\
             {\"type\":\"assistant\",\"isSidechain\":true,\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":190000}}}\n",
        );
        let claude_probe = LocalSessionProbe {
            cwd: Some(&project_cwd),
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: None,
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        let claude_res = ClaudeProfile.probe_local_ctx(&claude_probe);
        // Sidechain is ignored; 60k / 200k = 30%.
        assert_eq!(claude_res.as_ref().map(|r| r.ctx_pct), Some(30));
        assert!(claude_res.as_ref().and_then(|r| r.quota.as_ref()).is_none());

        // 3. Codex rollout JSONL fixture with `last_token_usage` + `rate_limits`.
        let codex_dir = root.join(".codex/sessions/2026/12/14");
        let _ = fs::create_dir_all(&codex_dir);
        let reset_5h = (now_ms / 1_000) + 7_200;
        let reset_7d = (now_ms / 1_000) + (SEVEN_DAY_WINDOW_SECS / 2);
        let rollout_path = codex_dir.join("rollout-2026-12-14-abc.jsonl");
        let rollout_body = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{}}}}}\n\
             {{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"total_tokens\":54400}},\"model_context_window\":272000}},\"rate_limits\":{{\"primary\":{{\"used_percent\":24,\"window_minutes\":300,\"resets_at\":{reset_5h}}},\"secondary\":{{\"used_percent\":35,\"window_minutes\":10080,\"resets_at\":{reset_7d}}}}}}}}}\n",
            serde_json::to_string(&project_cwd.to_string_lossy()).unwrap_or_default()
        );
        let _ = fs::write(&rollout_path, rollout_body);
        let codex_probe = LocalSessionProbe {
            cwd: Some(&project_cwd),
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: None,
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        let codex_res = CodexProfile.probe_local_ctx(&codex_probe);
        assert_eq!(codex_res.as_ref().map(|r| r.ctx_pct), Some(20));
        let codex_q = codex_res.as_ref().and_then(|r| r.quota.as_ref());
        assert_eq!(codex_q.and_then(|q| q.five_h_pct), Some(24));
        assert_eq!(codex_q.and_then(|q| q.seven_d_pct), Some(35));
        assert_eq!(codex_q.and_then(|q| q.pace_delta_pct), Some(15));

        // 4. Gemini session JSON fixture scoped via `.project_root`: MUST use `tokens.input` ONLY (no cached double-count!).
        let gemini_proj = root.join(".gemini/tmp/project-demo");
        let gemini_dir = gemini_proj.join("chats");
        let _ = fs::create_dir_all(&gemini_dir);
        let _ = fs::write(
            gemini_proj.join(".project_root"),
            project_cwd.to_string_lossy().as_bytes(),
        );
        let _ = fs::write(
            gemini_dir.join("session-1.json"),
            "{\"messages\":[{\"model\":\"gemini-2.5-pro\",\"tokens\":{\"input\":104858,\"cached\":90000}}]}",
        );
        let gemini_probe = LocalSessionProbe {
            cwd: Some(&project_cwd),
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: None,
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        let gemini_res = GeminiProfile.probe_local_ctx(&gemini_probe);
        // 104,858 / 1,048,576 = 10% (would be 19% if cached were wrongly added!).
        assert_eq!(gemini_res.as_ref().map(|r| r.ctx_pct), Some(10));
        assert!(gemini_res.as_ref().and_then(|r| r.quota.as_ref()).is_none());

        // 5. Security: credential files are strictly refused.
        let cred = root.join("auth.json");
        let _ = fs::write(&cred, "{\"token\":\"secret\"}");
        assert!(read_tail_bounded_nofollow(&cred, 1024).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn screen_quota_parser_extracts_claude_usage_and_codex_status() {
        let claude_q = parse_screen_quota_for_profile(
            "claude",
            "Current session: 28% used\nCurrent week (all models): 46% used",
            1_000,
        );
        assert_eq!(claude_q.as_ref().and_then(|q| q.five_h_pct), Some(28));
        assert_eq!(claude_q.as_ref().and_then(|q| q.seven_d_pct), Some(46));

        let codex_q = parse_screen_quota_for_profile(
            "codex",
            "5h limit: [====  ] 72% left\nWeekly limit: [===   ] 54% left",
            1_000,
        );
        assert_eq!(codex_q.as_ref().and_then(|q| q.five_h_pct), Some(28));
        assert_eq!(codex_q.as_ref().and_then(|q| q.seven_d_pct), Some(46));

        assert!(parse_screen_quota_for_profile("gemini", "5h: 28% used", 1_000).is_none());
    }

    #[test]
    fn issue_391_no_global_fallback_bleed_across_agy_codex_gemini() {
        let root = temp_test_dir("issue-391-no-global-bleed");
        let now_ms: u64 = 1_800_000_000_000;
        let my_cwd = root.join("workspace/my-project");
        let other_cwd = root.join("workspace/other-project");
        let _ = fs::create_dir_all(&my_cwd);
        let _ = fs::create_dir_all(&other_cwd);

        // 1. AGY: unrelated brain transcript must NOT be picked when `cwd` is absent from last_conversations.json.
        let agy_log = root
            .join(".gemini/antigravity-cli/brain/unrelated-conv/.system_generated/logs/transcript.jsonl");
        let _ = fs::create_dir_all(agy_log.parent().unwrap_or(&root));
        let _ = fs::write(
            &agy_log,
            "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":400000,\"cache_read_tokens\":0}\n",
        );
        let agy_probe = LocalSessionProbe {
            cwd: Some(&my_cwd),
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: None,
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        assert_eq!(AgyProfile.probe_local_ctx(&agy_probe), None);

        // 2. Codex: `cwd == None` must NOT fall back to globally newest rollout.
        let codex_dir = root.join(".codex/sessions/2026/12/17");
        let _ = fs::create_dir_all(&codex_dir);
        let rollout_body = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{}}}}}\n\
             {{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"total_tokens\":136000}},\"model_context_window\":272000}}}}}}\n",
            serde_json::to_string(&other_cwd.to_string_lossy()).unwrap_or_default()
        );
        let _ = fs::write(codex_dir.join("rollout-2026-12-17-other.jsonl"), rollout_body);
        let codex_probe = LocalSessionProbe {
            cwd: None,
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: None,
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        assert_eq!(CodexProfile.probe_local_ctx(&codex_probe), None);

        // 3. Gemini: unrelated `~/.gemini/tmp/other-hash/chats/session-1.json` must NOT bleed.
        let gemini_dir = root.join(".gemini/tmp/other-unrelated-hash/chats");
        let _ = fs::create_dir_all(&gemini_dir);
        let _ = fs::write(
            gemini_dir.join("session-1.json"),
            "{\"messages\":[{\"model\":\"gemini-2.5-pro\",\"tokens\":{\"input\":524288,\"cached\":0}}]}",
        );
        let gemini_probe = LocalSessionProbe {
            cwd: Some(&my_cwd),
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: None,
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        assert_eq!(GeminiProfile.probe_local_ctx(&gemini_probe), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn issue_391_no_cross_file_fallthrough_claude_resume_and_codex_cache_math() {
        let root = temp_test_dir("issue-391-fallthrough-resume-codex");
        let now_ms: u64 = 1_800_000_000_000;
        let project_cwd = root.join("workspace/demo");
        let _ = fs::create_dir_all(&project_cwd);
        let slug = encode_claude_project_slug(&project_cwd)[0].clone();
        let claude_proj = root.join(".claude/projects").join(slug);
        let _ = fs::create_dir_all(&claude_proj);

        // Older file has 80% ctx; newer active file has only 70 KiB of tool output (no usage yet).
        let old_file = claude_proj.join("sess-old.jsonl");
        let _ = fs::write(
            &old_file,
            "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":160000}}}\n",
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        let active_file = claude_proj.join("sess-active.jsonl");
        let big_tool_line = format!("{{\"type\":\"tool_result\",\"content\":\"{}\"}}\n", "x".repeat(70 * 1024));
        let _ = fs::write(&active_file, &big_tool_line);

        // Must NOT fall through from `sess-active.jsonl` to `sess-old.jsonl`!
        let probe_no_resume = LocalSessionProbe {
            cwd: Some(&project_cwd),
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: None,
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        assert_eq!(ClaudeProfile.probe_local_ctx(&probe_no_resume), None);

        // Honoring `--resume sess-old` directly resolves `sess-old.jsonl` (80%).
        let resume_args = vec!["--resume".to_owned(), "sess-old".to_owned()];
        let probe_resume = LocalSessionProbe {
            cwd: Some(&project_cwd),
            fg_args: &resume_args,
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: Some(SystemTime::now() + std::time::Duration::from_secs(60)),
            open_paths: &[],
            shared_cwd_ambiguous: true,
        };
        assert_eq!(
            ClaudeProfile.probe_local_ctx(&probe_resume).map(|r| r.ctx_pct),
            Some(80)
        );

        // Codex fallback math: `input_tokens` already includes `cached_input_tokens`.
        let codex_dir = root.join(".codex/sessions/2026/12/17");
        let _ = fs::create_dir_all(&codex_dir);
        let rollout_body = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{}}}}}\n\
             {{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":54400,\"cached_input_tokens\":40000}},\"model_context_window\":272000}}}}}}\n",
            serde_json::to_string(&project_cwd.to_string_lossy()).unwrap_or_default()
        );
        let _ = fs::write(codex_dir.join("rollout-2026-12-17-cache.jsonl"), rollout_body);
        let codex_probe = LocalSessionProbe {
            cwd: Some(&project_cwd),
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: None,
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        // 54,400 / 272,000 = 20% (NOT (54,400 + 40,000) / 272,000 = 35%!).
        assert_eq!(
            CodexProfile.probe_local_ctx(&codex_probe).map(|r| r.ctx_pct),
            Some(20)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn issue_391_mtime_start_time_canonical_cwd_ambiguity_and_large_tails() {
        let root = temp_test_dir("issue-391-mtime-canon-ambig");
        let now_ms: u64 = 1_800_000_000_000;
        let real_cwd = root.join("real/project");
        let _ = fs::create_dir_all(&real_cwd);
        let link_cwd = root.join("link-project");
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(&real_cwd, &link_cwd);
        let probe_cwd = if link_cwd.exists() {
            link_cwd.as_path()
        } else {
            real_cwd.as_path()
        };

        // 1. Canonical CWD slug matches Claude project directory stored under canonical path.
        let canon_real = fs::canonicalize(&real_cwd).unwrap_or_else(|_| real_cwd.clone());
        let canon_slug = encode_claude_project_slug(&canon_real)[0].clone();
        let claude_proj = root.join(".claude/projects").join(canon_slug);
        let _ = fs::create_dir_all(&claude_proj);

        // Write 70 older files + 1 newest file with 90 KiB of trailing tool output (> 64 KiB, < 512 KiB).
        for idx in 0..70 {
            let p = claude_proj.join(format!("old-{idx:03}.jsonl"));
            let _ = fs::write(
                &p,
                "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":180000}}}\n",
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
        let newest = claude_proj.join("newest-turn.jsonl");
        let tail_pad = format!("{{\"type\":\"tool_result\",\"content\":\"{}\"}}\n", "y".repeat(90 * 1024));
        let _ = fs::write(
            &newest,
            format!(
                "{{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{{\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":50000}}}}}}\n{tail_pad}"
            ),
        );

        // Without start-time violation, newest file #71 is picked (25%, not old 90%) even across symlink CWD and 90 KiB tail!
        let ok_probe = LocalSessionProbe {
            cwd: Some(probe_cwd),
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: Some(SystemTime::UNIX_EPOCH),
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        assert_eq!(
            ClaudeProfile.probe_local_ctx(&ok_probe).map(|r| r.ctx_pct),
            Some(25)
        );

        // Agent started AFTER transcript mtime (without --resume) MUST return None!
        let future_start = SystemTime::now() + std::time::Duration::from_secs(60);
        let stale_probe = LocalSessionProbe {
            agent_start_time: Some(future_start),
            ..ok_probe.clone()
        };
        assert_eq!(ClaudeProfile.probe_local_ctx(&stale_probe), None);

        // Shared-CWD ambiguity without --resume or open-FD MUST return None!
        let ambig_probe = LocalSessionProbe {
            shared_cwd_ambiguous: true,
            ..ok_probe.clone()
        };
        assert_eq!(ClaudeProfile.probe_local_ctx(&ambig_probe), None);

        // Open-FD disambiguator resolves exact file even when shared_cwd_ambiguous is true!
        let open_paths = vec![newest.clone()];
        let fd_probe = LocalSessionProbe {
            shared_cwd_ambiguous: true,
            open_paths: &open_paths,
            ..ok_probe
        };
        assert_eq!(
            ClaudeProfile.probe_local_ctx(&fd_probe).map(|r| r.ctx_pct),
            Some(25)
        );

        // 2. Gemini sha256(canonical_cwd) scoping + >512 KiB truncated pretty-printed JSON tail.
        let sha_dir = root
            .join(".gemini/tmp")
            .join(crate::hash::sha256_hex(canon_real.to_string_lossy().as_bytes()))
            .join("chats");
        let _ = fs::create_dir_all(&sha_dir);
        let big_prefix = "z".repeat(600 * 1024);
        let big_pretty = format!(
            "{{\n  \"messages\": [\n    {{\"text\": \"{big_prefix}\"}},\n    {{\n      \"model\": \"gemini-2.5-pro\",\n      \"tokens\": {{\n        \"input\": 314573,\n        \"cached\": 200000\n      }}\n    }}\n  ]\n}}\n"
        );
        let _ = fs::write(sha_dir.join("session-big.json"), big_pretty);
        let gemini_probe = LocalSessionProbe {
            cwd: Some(probe_cwd),
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: Some(SystemTime::UNIX_EPOCH),
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        // 314,573 / 1,048,576 = 30%
        assert_eq!(
            GeminiProfile.probe_local_ctx(&gemini_probe).map(|r| r.ctx_pct),
            Some(30)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn issue_391_review_catches_gemini_tail_resume_subagent_fd_and_flag_scan() {
        let root = temp_test_dir("issue-391-review-catches");
        let now_ms: u64 = 1_800_000_000_000;
        let project_cwd = root.join("workspace/proj");
        let _ = fs::create_dir_all(&project_cwd);
        let canon_cwd = fs::canonicalize(&project_cwd).unwrap_or_else(|_| project_cwd.clone());

        // 1. Truncated pretty-printed Gemini JSON with:
        //    - real `"tokens"` before `"model"` ordering (`gemini-4-neon-high` window = 524_288),
        //    - multi-byte UTF-8 (`·`, emoji) straddling the 2 KiB lookback boundary,
        //    - trailing assistant prose mentioning literal `"tokens"` without `:` or `}`.
        let utf8_pad = "·🚀".repeat(600);
        let truncated_gemini = format!(
            "\"truncated_prefix\": \"{utf8_pad}\",\n\
             \"tokens\": {{\n  \"input\": 262144,\n  \"cached\": 100000\n}},\n\
             \"model\": \"gemini-4-neon-high\",\n\
             \"reply\": \"We discussed \\\"tokens\\\" without braces here\"\n"
        );
        let parsed = parse_truncated_gemini_pretty_tail(&truncated_gemini);
        assert_eq!(parsed.as_ref().map(|r| r.ctx_pct), Some(50));
        assert_eq!(
            parsed.as_ref().and_then(|r| r.model.as_deref()),
            Some("gemini-4-neon-high")
        );

        // 2. Gemini `--resume latest` and `--resume <36-char-uuid>` matching 8-hex filename.
        let gemini_chats = root
            .join(".gemini/tmp")
            .join(crate::hash::sha256_hex(canon_cwd.to_string_lossy().as_bytes()))
            .join("chats");
        let _ = fs::create_dir_all(&gemini_chats);
        let _ = fs::write(
            gemini_chats.join("session-2026-12-17T18-00-a1b2c3d4.json"),
            "{\"messages\":[{\"tokens\":{\"input\":209715},\"model\":\"gemini-2.5-pro\"}]}",
        );
        let future_start = SystemTime::now() + std::time::Duration::from_secs(60);
        let latest_args = vec!["--resume".to_owned(), "latest".to_owned()];
        let gemini_latest = LocalSessionProbe {
            cwd: Some(&project_cwd),
            fg_args: &latest_args,
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: Some(future_start),
            open_paths: &[],
            shared_cwd_ambiguous: false,
        };
        assert_eq!(
            GeminiProfile.probe_local_ctx(&gemini_latest).map(|r| r.ctx_pct),
            Some(20)
        );
        let uuid_args = vec![
            "--resume".to_owned(),
            "a1b2c3d4-5678-90ab-cdef-1234567890ab".to_owned(),
        ];
        let gemini_uuid_no_cwd = LocalSessionProbe {
            cwd: None,
            fg_args: &uuid_args,
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: Some(future_start),
            open_paths: &[],
            shared_cwd_ambiguous: true,
        };
        assert_eq!(
            GeminiProfile.probe_local_ctx(&gemini_uuid_no_cwd).map(|r| r.ctx_pct),
            Some(20)
        );

        // 3. Claude open-FD skips `subagents/agent-*.jsonl` sidechain listed ahead of main `.jsonl`,
        //    and bare `--resume --session-id <id>` still extracts `<id>`.
        let slug = encode_claude_project_slug(&canon_cwd)[0].clone();
        let claude_proj = root.join(".claude/projects").join(slug);
        let subagents_dir = claude_proj.join("sess-main/subagents");
        let _ = fs::create_dir_all(&subagents_dir);
        let sub_file = subagents_dir.join("agent-sub1.jsonl");
        let main_file = claude_proj.join("sess-main.jsonl");
        let _ = fs::write(
            &sub_file,
            "{\"type\":\"assistant\",\"isSidechain\":true,\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":190000}}}\n",
        );
        let _ = fs::write(
            &main_file,
            "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":70000}}}\n",
        );
        let open_with_sub_first = vec![sub_file, main_file];
        let claude_fd_probe = LocalSessionProbe {
            cwd: Some(&project_cwd),
            fg_args: &[],
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: Some(SystemTime::UNIX_EPOCH),
            open_paths: &open_with_sub_first,
            shared_cwd_ambiguous: true,
        };
        assert_eq!(
            ClaudeProfile.probe_local_ctx(&claude_fd_probe).map(|r| r.ctx_pct),
            Some(35)
        );

        let chained_flags = vec![
            "--resume".to_owned(),
            "--session-id".to_owned(),
            "sess-main".to_owned(),
        ];
        let claude_chain_probe = LocalSessionProbe {
            cwd: Some(&project_cwd),
            fg_args: &chained_flags,
            home_dir: Some(&root),
            codex_home: None,
            claude_config_dir: None,
            now_unix_ms: now_ms,
            agent_start_time: Some(future_start),
            open_paths: &[],
            shared_cwd_ambiguous: true,
        };
        assert_eq!(
            ClaudeProfile.probe_local_ctx(&claude_chain_probe).map(|r| r.ctx_pct),
            Some(35)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn issue_391_layer_a_gating_and_explicit_markers() {
        // Plain shell must never parse ctx_pct.
        assert_eq!(parse_ctx_pct_for_profile("generic_shell", "ctx: 67%"), None);
        assert_eq!(parse_ctx_pct_for_profile("shell", "Context: 42%"), None);

        // Bare `<n>% left` / `<n>% remaining` and bare `<num>/<den>k` ratios require explicit markers.
        assert_eq!(parse_ctx_pct_for_profile("agy", "42% left"), None);
        assert_eq!(parse_ctx_pct_for_profile("agy", "42% remaining"), None);
        assert_eq!(parse_ctx_pct_for_profile("claude", "120k/200k"), None);
        assert_eq!(parse_ctx_pct_for_profile("opencode", "42k / 200k"), None);

        // Explicit markers continue to parse accurately.
        assert_eq!(parse_ctx_pct_for_profile("agy", "42% ctx left"), Some(58));
        assert_eq!(parse_ctx_pct_for_profile("kimi", "context: 42% remaining"), Some(58));
        assert_eq!(parse_ctx_pct_for_profile("claude", "ctx 84k/200k"), Some(42));
        assert_eq!(parse_ctx_pct_for_profile("opencode", "42k / 200k tokens"), Some(21));
    }
}
