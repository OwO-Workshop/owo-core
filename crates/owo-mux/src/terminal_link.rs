//! Terminal link recognition is passive. Only the Control owner resolves a file or launches an app.
use crate::shell::BoringShell;
use crate::terminal_pane::{parse_osc7_cwd, validate_hyperlink_uri, Vt100Screen};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Activation {
    pub row: u16,
    pub col: u16,
    pub session: String,
    pub text: String,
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

fn token(line: &str, offset: usize) -> Option<String> {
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
            let raw = trim_delimiters(&line[start..i]);
            if raw.contains("://") {
                return validate_hyperlink_uri(raw);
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
            .then_some(path);
        }
        start = i + c.len_utf8();
    }
    None
}

impl Vt100Screen {
    /// Reassemble only actual soft wraps, including adjacent off-screen scrollback rows.
    pub(crate) fn link_at(&self, row: u16, col: u16) -> Option<String> {
        let row = self.visible_row_to_abs(usize::from(row))?;
        let col = usize::from(col);
        if let Some(uri) = self.cell_hyperlink_at_abs(row, col) {
            return Some(uri);
        }
        let row_cells = self.row_cells_at_abs(row)?;
        let cell = row_cells.get(col)?;
        if let Some(id) = cell.hyperlink_id {
            return self.hyperlink_uri(id).map(str::to_owned);
        }
        let mut first = row;
        let wraps = |r| {
            self.row_cells_at_abs(r)
                .and_then(|line| line.last().copied())
                .is_some_and(|c| c.soft_wrap)
        };
        while first > 0 && wraps(first - 1) {
            first -= 1;
            if row - first > 256 {
                return None;
            }
        }
        let mut line = String::new();
        let mut offset = None;
        for r in first..=first + 256 {
            for (i, c) in self.row_cells_at_abs(r)?.iter().enumerate() {
                if r == row && i == col {
                    offset = Some(line.len())
                }
                if !c.wide_continuation {
                    line.push(c.ch)
                }
            }
            if line.len() > 16384 {
                return None;
            }
            if !wraps(r) {
                return token(&line, offset?);
            }
        }
        None
    }
}

impl BoringShell {
    pub(crate) fn link_at(&self, row: u16, col: u16) -> Option<Activation> {
        let text = self.terminal().screen().link_at(row, col)?;
        Some(Activation {
            row,
            col,
            session: self.left_rail().active_session_id().into(),
            text,
        })
    }

    pub(crate) fn resolve_link(&self, text: &str) -> Option<String> {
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
                || host.eq_ignore_ascii_case(self.local_hostname())
        };
        let screen = self.terminal().screen();
        if !local(&self.left_rail().active_session()?.host) || !local(screen.cwd_host()) {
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
        let cwd = screen
            .cwd()
            .map(Path::new)
            .unwrap_or_else(|| self.active_session_cwd());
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
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrapped_text_and_scrollback() -> Result<(), Box<dyn std::error::Error>> {
        let mut screen = Vt100Screen::new(12, 3)?;
        screen.feed_bytes(b"(https://abc.org/docs(a)).\r\nrow\r\nend");
        screen.scroll_lines(1);
        assert_eq!(
            screen.link_at(0, 2).as_deref(),
            Some("https://abc.org/docs(a)")
        );
        assert_eq!(
            screen.link_at(1, 0).as_deref(),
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
                shell.terminal_mut().screen_mut().feed_bytes(cwd.as_bytes());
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
            let mut screen = Vt100Screen::new(12 + n % 30, 8)?;
            let url = format!("https://example.org/doc/{}", n);
            screen.feed_bytes(format!("🐾 ({url}).\r\nnext").as_bytes());
            assert_eq!(screen.link_at(0, 5).as_deref(), Some(url.as_str()));
        }
        let mut screen = Vt100Screen::new(12, 3)?;
        screen.feed_bytes(b"https://host\r\n/foo");
        assert_eq!(screen.link_at(0, 1).as_deref(), Some("https://host"));
        assert_eq!(screen.link_at(1, 1).as_deref(), Some("/foo"));
        Ok(())
    }
}
