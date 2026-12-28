//! Terminal link recognition is passive. Only the Control owner resolves a file or launches an app.
use crate::pty_pool::SessionSlot;
use crate::terminal_vt::HyperlinkTarget;
use crate::terminal_vt::{parse_osc7_cwd, validate_hyperlink_uri};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Activation {
    pub row: u16,
    pub col: u16,
    pub session: String,
    pub text: String,
}

/// Visible highlight segments for the terminal link currently under the pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoveredLinkSpan {
    pub target: String,
    /// Visible `(vis_row, start_col, end_col)` inclusive segments spanning the hovered link.
    pub segments: Vec<(u16, u16, u16)>,
}

impl HoveredLinkSpan {
    /// Returns `true` when visible cell `(vis_row, col)` falls inside this hovered link span.
    #[must_use]
    pub fn contains_cell(&self, vis_row: u16, col: u16) -> bool {
        self.segments
            .iter()
            .any(|&(r, c0, c1)| r == vis_row && col >= c0 && col <= c1)
    }
}

fn trim_delimiters(s: &str) -> &str {
    let mut s = s.trim_start_matches(['<', '(', '[', '{']);
    loop {
        s = s.trim_end_matches(['>', '.', ',', ';', ':', '!', '?']);
        let Some(last) = s.chars().last() else {
            return s;
        };
        let first = match last {
            ')' => '(',
            ']' => '[',
            '}' => '{',
            _ => return s,
        };
        if s.matches(first).count() >= s.matches(last).count() {
            return s;
        }
        s = &s[..s.len() - 1];
    }
}

fn token_span(line: &str, offset: usize) -> Option<(usize, usize, String)> {
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    for (i, c) in line.char_indices().chain([(line.len(), ' ')]) {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c != q {
                continue;
            }
            quote = None;
        } else if matches!(c, '\'' | '"' | '`')
            && (i == start || line[start..i].ends_with(['(', '[', '<']))
        {
            start = i + 1;
            quote = Some(c);
            continue;
        } else if !c.is_whitespace() {
            continue;
        }
        if (start..i).contains(&offset) {
            let slice = &line[start..i];
            let trimmed_lead = slice.trim_start_matches(['<', '(', '[', '{']);
            let lead_len = slice.len() - trimmed_lead.len();
            let raw = trim_delimiters(slice);
            let span_start = start + lead_len;
            let span_end = span_start + raw.len();
            if raw.contains("://") {
                return validate_hyperlink_uri(raw).map(|uri| (span_start, span_end, uri));
            }
            let path = raw.replace("\\ ", " ");
            if path.is_empty()
                || path.starts_with("//")
                || path.contains(['\\', '|', '`'])
                || path.contains(":/") && !path.starts_with('/')
            {
                return None;
            }
            return (path.contains('/')
                || path.contains('.')
                || matches!(raw, "README" | "LICENSE" | "Makefile"))
            .then_some((span_start, span_end, path));
        }
        start = i + c.len_utf8();
    }
    None
}

#[cfg(test)]
fn token(line: &str, offset: usize) -> Option<String> {
    token_span(line, offset).map(|(_, _, text)| text)
}

#[derive(Debug, PartialEq, Eq)]
enum LinkSpan {
    Osc8(HyperlinkTarget),
    Token {
        first_abs_row: usize,
        start: usize,
        end: usize,
        text: String,
    },
}

impl LinkSpan {
    fn into_text(self) -> String {
        match self {
            Self::Osc8(link) => link.uri,
            Self::Token { text, .. } => text,
        }
    }
}

pub(crate) fn vt_row_soft_wraps(slot: &SessionSlot, abs_row: usize) -> bool {
    let mut last_soft_wrap = false;
    if !slot.visit_abs_row(abs_row, &mut |cell| {
        last_soft_wrap = cell.attrs.soft_wrap;
    }) {
        return false;
    }
    last_soft_wrap
}

fn link_span_in_vt(slot: &SessionSlot, row: u16, col: u16) -> Option<LinkSpan> {
    let col = usize::from(col);
    let (row, osc8) = slot.with_vt(|vt| {
        let abs = vt.visible_row_to_abs(usize::from(row))?;
        Some((abs, vt.hyperlink_at_abs(abs, col)))
    })?;
    if let Some(link) = osc8 {
        return Some(LinkSpan::Osc8(link));
    }
    let mut first = row;
    while first > 0 && vt_row_soft_wraps(slot, first - 1) {
        first -= 1;
        if row - first > 256 {
            return None;
        }
    }
    let mut line = String::new();
    let mut offset = None;
    let mut last_char_offset = 0usize;
    for r in first..=first + 256 {
        let mut soft_wrapped = false;
        let mut prev_was_wide = false;
        let found = slot.visit_abs_row(r, &mut |cell| {
            let i = usize::from(cell.col);
            let is_spacer = cell.width == 0;
            if r == row && i == col {
                offset = Some(if is_spacer && prev_was_wide {
                    last_char_offset
                } else {
                    line.len()
                });
            }
            if !is_spacer {
                last_char_offset = line.len();
                line.push(cell.ch);
                for &zch in cell.zerowidth {
                    line.push(zch);
                }
            }
            prev_was_wide = cell.width == 2;
            soft_wrapped = cell.attrs.soft_wrap;
        });
        if !found {
            return None;
        }
        if line.len() > 16384 {
            return None;
        }
        if !soft_wrapped {
            let (start, end, text) = token_span(&line, offset?)?;
            return Some(LinkSpan::Token {
                first_abs_row: first,
                start,
                end,
                text,
            });
        }
    }
    None
}

/// Resolves visible `(vis_row, start_col, end_col)` underline segments for the link under `(row, col)`.
pub(crate) fn hovered_link_span_in_vt(
    slot: &SessionSlot,
    row: u16,
    col: u16,
) -> Option<HoveredLinkSpan> {
    let span = link_span_in_vt(slot, row, col)?;
    let vis_rows = usize::from(slot.with_vt(|vt| vt.rows()));
    let mut segments = Vec::new();
    match span {
        LinkSpan::Osc8(target) => {
            for vr in 0..vis_rows {
                let Some(abs_r) = slot.with_vt(|vt| vt.visible_row_to_abs(vr)) else {
                    continue;
                };
                let mut seg_start: Option<u16> = None;
                let mut seg_end: u16 = 0;
                slot.visit_visible_row(vr, &mut |cell| {
                    let matches = cell.hyperlink_uri == Some(target.uri.as_str())
                        && slot
                            .with_vt(|vt| vt.hyperlink_at_abs(abs_r, usize::from(cell.col)))
                            .is_some_and(|h| h == target);
                    if matches {
                        let cell_end = cell
                            .col
                            .saturating_add(u16::from(cell.width.saturating_sub(1)));
                        if seg_start.is_none() {
                            seg_start = Some(cell.col);
                        }
                        seg_end = seg_end.max(cell_end);
                    } else if let Some(s) = seg_start.take() {
                        segments.push((vr as u16, s, seg_end));
                    }
                });
                if let Some(s) = seg_start.take() {
                    segments.push((vr as u16, s, seg_end));
                }
            }
            (!segments.is_empty()).then_some(HoveredLinkSpan {
                target: target.uri,
                segments,
            })
        }
        LinkSpan::Token {
            first_abs_row,
            start,
            end,
            text,
        } => {
            let vis_top = slot.with_vt(|vt| vt.visible_row_to_abs(0))?;
            let vis_bottom = vis_top.saturating_add(vis_rows.saturating_sub(1));
            let mut byte_pos = 0usize;
            for r in first_abs_row..=first_abs_row + 256 {
                let mut soft_wrapped = false;
                let mut row_c0: Option<u16> = None;
                let mut row_c1: u16 = 0;
                let found = slot.visit_abs_row(r, &mut |cell| {
                    if cell.width > 0 {
                        let c_start = byte_pos;
                        byte_pos += cell.ch.len_utf8();
                        for &zch in cell.zerowidth {
                            byte_pos += zch.len_utf8();
                        }
                        if r >= vis_top && r <= vis_bottom && byte_pos > start && c_start < end {
                            let cell_end = cell
                                .col
                                .saturating_add(u16::from(cell.width.saturating_sub(1)));
                            if row_c0.is_none() {
                                row_c0 = Some(cell.col);
                            }
                            row_c1 = cell_end;
                        }
                    }
                    soft_wrapped = cell.attrs.soft_wrap;
                });
                if !found {
                    break;
                }
                if let Some(c0) = row_c0 {
                    segments.push(((r - vis_top) as u16, c0, row_c1));
                }
                if !soft_wrapped || byte_pos >= end {
                    break;
                }
            }
            let hovered = HoveredLinkSpan {
                target: text,
                segments,
            };
            (!hovered.segments.is_empty() && hovered.contains_cell(row, col)).then_some(hovered)
        }
    }
}

/// Reassemble only actual soft wraps, including adjacent off-screen scrollback rows.
#[must_use]
pub(crate) fn link_at_slot(slot: &SessionSlot, row: u16, col: u16) -> Option<String> {
    link_span_in_vt(slot, row, col).map(LinkSpan::into_text)
}

/// Returns `true` when visible cells `a` and `b` land on the same link target
/// (same OSC-8 hyperlink identity or same token span on the same soft-wrapped line),
/// enabling tolerant `Cmd+Click` hit testing without matching distinct links.
#[must_use]
pub(crate) fn same_link_target_slot(slot: &SessionSlot, a: (u16, u16), b: (u16, u16)) -> bool {
    link_span_in_vt(slot, a.0, a.1)
        .is_some_and(|left| link_span_in_vt(slot, b.0, b.1).as_ref() == Some(&left))
}

/// Explicit host/cwd context for resolving a passive link without reading [`crate::shell::BoringShell`].
#[derive(Debug, Clone)]
pub(crate) struct LinkResolveContext<'a> {
    pub cwd: Option<&'a str>,
    pub cwd_host: &'a str,
    pub session_host: &'a str,
    pub local_hostname: &'a str,
    pub fallback_cwd: &'a Path,
}

/// Resolves a passive link target using explicit session context. Fail-closed on remote hosts
/// and executable/bundle targets.
#[must_use]
pub(crate) fn resolve_link_with_context(
    text: &str,
    ctx: &LinkResolveContext<'_>,
) -> Option<String> {
    if text.chars().any(char::is_control) {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return validate_hyperlink_uri(text);
    }
    let local = |host: &str| {
        host.is_empty()
            || host.eq_ignore_ascii_case("local")
            || host.eq_ignore_ascii_case("localhost")
            || host.eq_ignore_ascii_case(ctx.local_hostname)
    };
    if !local(ctx.session_host) || !local(ctx.cwd_host) {
        return None;
    }
    let decoded;
    let mut path = if lower.starts_with("file://") {
        let host = text[7..].split_once('/')?.0;
        if !local(host) || text.contains(['?', '#']) {
            return None;
        }
        decoded = parse_osc7_cwd(text)?;
        decoded.as_str()
    } else {
        text
    };
    for _ in 0..2 {
        if let Some((base, suffix)) = path.rsplit_once(':') {
            if suffix.parse::<u32>().is_ok() {
                path = base;
            }
        }
    }
    if path.is_empty() || path.starts_with("//") || path.contains(":/") {
        return None;
    }
    let cwd = ctx.cwd.map(Path::new).unwrap_or(ctx.fallback_cwd);
    let target = if let Some(rest) = path.strip_prefix("~/") {
        std::path::PathBuf::from(std::env::var_os("HOME")?).join(rest)
    } else {
        cwd.join(path)
    };
    if !target.is_absolute() {
        return None;
    }
    let target = target.canonicalize().ok()?;
    let metadata = target.metadata().ok()?;
    use std::os::unix::fs::PermissionsExt;
    if (!metadata.is_file() && !metadata.is_dir())
        || metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
        || target
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| {
                matches!(
                    s.to_ascii_lowercase().as_str(),
                    "app" | "command" | "workflow" | "scpt" | "applescript" | "tool"
                )
            })
    {
        return None;
    }
    target.to_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::BoringShell;
    use crate::terminal_vt::{FeedMode, GhosttyVt};

    fn slot_from_bytes(
        cols: u16,
        rows: u16,
        bytes: &[u8],
    ) -> Result<std::sync::Arc<SessionSlot>, Box<dyn std::error::Error>> {
        let mut vt = GhosttyVt::new(cols, rows)?;
        let mut events = Vec::new();
        vt.feed_bytes(bytes, FeedMode::Live, &mut events);
        Ok(SessionSlot::new(vt, true))
    }

    #[test]
    fn wrapped_text_and_scrollback() -> Result<(), Box<dyn std::error::Error>> {
        let mut vt = GhosttyVt::new(12, 3)?;
        let mut events = Vec::new();
        vt.feed_bytes(
            b"(https://abc.org/docs(a)).\r\nrow\r\nend",
            FeedMode::Live,
            &mut events,
        );
        vt.scroll_lines(1);
        let slot = SessionSlot::new(vt, true);
        assert_eq!(
            link_at_slot(&slot, 0, 2).as_deref(),
            Some("https://abc.org/docs(a)")
        );
        assert_eq!(
            link_at_slot(&slot, 1, 0).as_deref(),
            Some("https://abc.org/docs(a)")
        );
        Ok(())
    }
    #[test]
    fn quote_escape_and_suffix() {
        for (s, want) in [
            ("see 'a b.rs:4:2'", "a b.rs:4:2"),
            ("see ./a\\ b.rs,", "./a b.rs"),
            ("see (src/lib.rs:42).", "src/lib.rs:42"),
        ] {
            assert_eq!(token(s, 8).as_deref(), Some(want))
        }
        for bad in [
            "//host/file",
            "ssh://host/path",
            "remote:/path",
            "javascript:alert(1)",
        ] {
            assert_eq!(token(bad, 2), None);
        }
    }

    #[test]
    fn local_cwd_and_explicit_links() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("mux-link-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let file = root.join("name with spaces.txt");
            std::fs::write(&file, b"fixture")?;
            let canonical = file.canonicalize()?;
            let mut shell =
                BoringShell::with_v16_live_workspace(Some(root.clone()), Some("local-mac".into()));
            let target = canonical.to_str().ok_or("invalid fixture path")?;
            let uri = format!("file://localhost{}", target.replace(' ', "%20"));
            assert_eq!(shell.resolve_link(&uri).as_deref(), Some(target));
            assert_eq!(
                shell.resolve_link("name with spaces.txt:22:7").as_deref(),
                Some(target)
            );
            assert_eq!(
                shell.resolve_link(&uri.replace("localhost", "another-mac")),
                None
            );
            for host in ["remote", "localhost"] {
                let cwd = format!("\x1b]7;file://{host}{}\x07", root.display());
                shell.terminal_mut().feed_bytes(cwd.as_bytes());
                let expected = (host == "localhost").then_some(target);
                assert_eq!(
                    shell.resolve_link("name with spaces.txt").as_deref(),
                    expected
                );
            }
            Ok(())
        })();
        std::fs::remove_dir_all(root)?;
        result
    }

    #[test]
    fn repeated_unicode_wrap_and_hard_break() -> Result<(), Box<dyn std::error::Error>> {
        for n in 0..1000u16 {
            let url = format!("https://example.org/doc/{}", n);
            let slot = slot_from_bytes(12 + n % 30, 8, format!("🐾 ({url}).\r\nnext").as_bytes())?;
            assert_eq!(link_at_slot(&slot, 0, 5).as_deref(), Some(url.as_str()));
        }
        let slot = slot_from_bytes(12, 3, b"https://host\r\n/foo")?;
        assert_eq!(link_at_slot(&slot, 0, 1).as_deref(), Some("https://host"));
        assert_eq!(link_at_slot(&slot, 1, 1).as_deref(), Some("/foo"));
        Ok(())
    }

    #[test]
    fn hovered_link_span_osc8_reentrant_without_deadlock() -> Result<(), Box<dyn std::error::Error>>
    {
        let slot = slot_from_bytes(
            40,
            4,
            b"go \x1b]8;;https://owo.dev/docs\x07click\x1b]8;;\x07 ok \x1b]8;;https://owo.dev/other\x07other\x1b]8;;\x07",
        )?;
        let hovered =
            hovered_link_span_in_vt(&slot, 0, 4).ok_or("expected OSC-8 hover span over 'click'")?;
        assert_eq!(hovered.target, "https://owo.dev/docs");
        assert_eq!(hovered.segments, vec![(0, 3, 7)]);
        Ok(())
    }
}
