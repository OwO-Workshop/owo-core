//! Per-session bounded scrollback ring buffer (`4 MiB` byte cap & `5,000`-line cap,
//! `CHARTER.md` §10.6) and edge secret redaction for `owo-log` emission.

use std::collections::VecDeque;

/// Default maximum scrollback size per session (`4 MiB`).
pub const DEFAULT_MAX_RING_BYTES: usize = 4 * 1024 * 1024;

/// Default maximum scrollback line count per session (`5,000` lines).
pub const DEFAULT_MAX_RING_LINES: usize = 5_000;

/// Bounded per-session VT100 scrollback ring enforcing both a hard byte cap (`4 MiB`) and
/// a hard line cap (`5,000` lines), cleanly evicting the oldest entries when either cap hits.
#[derive(Debug, Clone)]
pub struct ScrollbackRing {
    max_bytes: usize,
    max_lines: usize,
    lines: VecDeque<Vec<u8>>,
    total_bytes: usize,
    evicted_bytes: u64,
    evicted_lines: u64,
}

impl Default for ScrollbackRing {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_RING_BYTES, DEFAULT_MAX_RING_LINES)
    }
}

impl ScrollbackRing {
    /// Creates a new [`ScrollbackRing`] enforcing `max_bytes >= 1` and `max_lines >= 1`.
    #[must_use]
    pub fn new(max_bytes: usize, max_lines: usize) -> Self {
        Self {
            max_bytes: max_bytes.max(1),
            max_lines: max_lines.max(1),
            lines: VecDeque::new(),
            total_bytes: 0,
            evicted_bytes: 0,
            evicted_lines: 0,
        }
    }

    /// Configured maximum byte capacity.
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Configured maximum line capacity.
    #[must_use]
    pub const fn max_lines(&self) -> usize {
        self.max_lines
    }

    /// Current retained byte count (`<= max_bytes`).
    #[must_use]
    pub const fn len_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Current retained logical line count (`<= max_lines`).
    #[must_use]
    pub fn len_lines(&self) -> usize {
        self.lines.len()
    }

    /// Returns `true` when zero bytes are retained.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    /// Total bytes evicted since creation or last [`Self::clear`].
    #[must_use]
    pub const fn evicted_bytes(&self) -> u64 {
        self.evicted_bytes
    }

    /// Total whole lines evicted since creation or last [`Self::clear`].
    #[must_use]
    pub const fn evicted_lines(&self) -> u64 {
        self.evicted_lines
    }

    /// Clears all retained scrollback and resets eviction counters.
    pub fn clear(&mut self) {
        self.lines.clear();
        self.total_bytes = 0;
        self.evicted_bytes = 0;
        self.evicted_lines = 0;
    }

    /// Appends raw VT100 bytes to the ring, splitting on `\n`, coalescing partial trailing
    /// lines, and evicting the oldest entries until both `max_bytes` and `max_lines` hold.
    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        // Fast-path: if incoming chunk alone exceeds `max_bytes`, all previously buffered
        // data will be evicted anyway; keep only the trailing `max_bytes` slice.
        let slice = if data.len() > self.max_bytes {
            let overflow = data.len() - self.max_bytes;
            self.evicted_bytes = self
                .evicted_bytes
                .saturating_add(self.total_bytes as u64)
                .saturating_add(overflow as u64);
            let dropped_incoming_lines =
                data[..overflow].iter().filter(|&&b| b == b'\n').count() as u64;
            self.evicted_lines = self
                .evicted_lines
                .saturating_add(self.lines.len() as u64)
                .saturating_add(dropped_incoming_lines);
            self.lines.clear();
            self.total_bytes = 0;
            &data[overflow..]
        } else {
            data
        };

        let mut start = 0usize;
        while start < slice.len() {
            let next_nl = slice[start..].iter().position(|&b| b == b'\n');
            let end = match next_nl {
                Some(rel) => start + rel + 1,
                None => slice.len(),
            };
            let segment = &slice[start..end];
            self.append_segment(segment);
            start = end;
        }

        self.enforce_bounds();
    }

    fn append_segment(&mut self, segment: &[u8]) {
        let can_coalesce = self
            .lines
            .back()
            .is_some_and(|last| last.last() != Some(&b'\n'));
        if can_coalesce {
            if let Some(last) = self.lines.back_mut() {
                last.extend_from_slice(segment);
                self.total_bytes = self.total_bytes.saturating_add(segment.len());
                return;
            }
        }
        self.lines.push_back(segment.to_vec());
        self.total_bytes = self.total_bytes.saturating_add(segment.len());
    }

    fn enforce_bounds(&mut self) {
        while self.lines.len() > self.max_lines {
            if let Some(removed) = self.lines.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
                self.evicted_bytes = self.evicted_bytes.saturating_add(removed.len() as u64);
                self.evicted_lines = self.evicted_lines.saturating_add(1);
            }
        }

        while self.total_bytes > self.max_bytes {
            if self.lines.len() > 1 {
                if let Some(removed) = self.lines.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.len());
                    self.evicted_bytes = self.evicted_bytes.saturating_add(removed.len() as u64);
                    self.evicted_lines = self.evicted_lines.saturating_add(1);
                }
            } else if let Some(only) = self.lines.front_mut() {
                let excess = self.total_bytes.saturating_sub(self.max_bytes);
                let drop_len = excess.min(only.len());
                only.drain(..drop_len);
                self.total_bytes = self.total_bytes.saturating_sub(drop_len);
                self.evicted_bytes = self.evicted_bytes.saturating_add(drop_len as u64);
                if only.is_empty() {
                    self.lines.pop_front();
                }
                break;
            } else {
                self.total_bytes = 0;
                break;
            }
        }
    }

    /// Returns a contiguous snapshot of all retained raw VT100 bytes.
    #[must_use]
    pub fn snapshot_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.total_bytes);
        for line in &self.lines {
            out.extend_from_slice(line);
        }
        out
    }

    /// Returns the last `max_tail_lines` logical lines as contiguous bytes.
    #[must_use]
    pub fn tail_lines(&self, max_tail_lines: usize) -> Vec<u8> {
        if max_tail_lines == 0 || self.lines.is_empty() {
            return Vec::new();
        }
        let skip = self.lines.len().saturating_sub(max_tail_lines);
        let cap: usize = self.lines.iter().skip(skip).map(Vec::len).sum();
        let mut out = Vec::with_capacity(cap);
        for line in self.lines.iter().skip(skip) {
            out.extend_from_slice(line);
        }
        out
    }
}

/// Scrubs common bearer/API tokens (`sk-...`, `ghp_...`, `gho_...`, `ghs_...`, `Bearer ...`)
/// at the PTY log edge before emitting structured `owo-log` events (`v2-master.md` §7).
#[must_use]
pub fn redact_log_chunk(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if let Some(next_i) = match_bearer_token(&text, i) {
            out.push_str("Bearer [REDACTED]");
            i = next_i;
            continue;
        }
        if let Some(next_i) = match_prefixed_token(&text, i) {
            out.push_str("[REDACTED]");
            i = next_i;
            continue;
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=')
}

fn is_boundary_before(text: &str, idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    text.as_bytes()
        .get(idx - 1)
        .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_')
}

fn match_bearer_token(text: &str, idx: usize) -> Option<usize> {
    if !is_boundary_before(text, idx) {
        return None;
    }
    let rest = &text[idx..];
    let prefix = "Bearer ";
    if rest.len() <= prefix.len() || !rest[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    let mut cursor = idx + prefix.len();
    let bytes = text.as_bytes();
    while cursor < bytes.len() && bytes[cursor] == b' ' {
        cursor += 1;
    }
    let tok_start = cursor;
    while cursor < bytes.len() && is_token_char(bytes[cursor]) {
        cursor += 1;
    }
    if cursor.saturating_sub(tok_start) >= 8 {
        Some(cursor)
    } else {
        None
    }
}

fn match_prefixed_token(text: &str, idx: usize) -> Option<usize> {
    if !is_boundary_before(text, idx) {
        return None;
    }
    let rest = &text[idx..];
    const PREFIXES: [&str; 5] = ["sk-", "ghp_", "gho_", "ghs_", "github_pat_"];
    let matched = PREFIXES.iter().find(|&&p| rest.starts_with(p))?;
    let bytes = text.as_bytes();
    let mut cursor = idx + matched.len();
    while cursor < bytes.len() && is_token_char(bytes[cursor]) {
        cursor += 1;
    }
    let body_len = cursor.saturating_sub(idx + matched.len());
    if body_len >= 8 {
        Some(cursor)
    } else {
        None
    }
}
