#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Critical-path purity and isolation guard (`PROG-099`, `CALC-INV-01`..`CALC-INV-08`).
//!
//! Lexes Rust comments, char/byte literals, and raw/normal strings before checking that
//! `apps/owo-calc/src/core/` contains ZERO filesystem, network, process, env, clock, SQLite,
//! control-plane, `regex`, `#[path]`, or `unsafe` references.

use std::fs;
use std::path::{Path, PathBuf};

const FORBIDDEN_CORE_TOKENS: &[&str] = &[
    "std::fs",
    "std::net",
    "std::process",
    "std::env",
    "std::os",
    "SystemTime",
    "Instant",
    "regex",
    "libc",
    "rusqlite",
    "owo_sqlite",
    "owo_ctl",
    "Command::new",
    "unsafe",
];

const FORBIDDEN_STD_GROUP_MEMBERS: &[&str] = &["fs", "net", "process", "env", "os"];

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), std::io::Error> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// Lexes Rust source, stripping `//` line comments, nested `/* ... */` block comments, and the
/// contents of normal/byte/C/raw string literals and char/byte literals while preserving newlines.
fn strip_rust_comments_and_literals(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;

    while i < len {
        // Line comment: `// ... \n`
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Nested block comment: `/* ... */`
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            continue;
        }

        // Raw string literal: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`
        if let Some((prefix_end, hashes)) = match_raw_string_start(bytes, i) {
            out.push_str("\"\"");
            i = prefix_end;
            while i < len {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                if bytes[i] == b'"' {
                    let mut matched = 0usize;
                    while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                        matched += 1;
                    }
                    if matched == hashes {
                        i += 1 + hashes;
                        break;
                    }
                }
                i += 1;
            }
            continue;
        }

        // Normal/byte/C string literal: `"..."`, `b"..."`, `c"..."`
        if bytes[i] == b'"'
            || ((bytes[i] == b'b' || bytes[i] == b'c')
                && bytes.get(i + 1) == Some(&b'"')
                && is_literal_prefix_boundary(bytes, i))
        {
            if bytes[i] != b'"' {
                i += 1;
            }
            i += 1; // opening `"`
            out.push_str("\"\"");
            while i < len {
                if bytes[i] == b'\\' {
                    if bytes.get(i + 1) == Some(&b'\n') {
                        out.push('\n');
                    }
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        // Char or byte literal (`'a'`, `'"'`, `'\''`, `'\u{...}'`, `b'"'`), NOT lifetimes (`'a`).
        if let Some(after_char) = match_char_or_byte_literal(source, bytes, i) {
            out.push_str("''");
            i = after_char;
            continue;
        }

        if let Some(ch) = source[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn is_literal_prefix_boundary(bytes: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    let prev = bytes[pos - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

fn match_raw_string_start(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    if !is_literal_prefix_boundary(bytes, pos) {
        return None;
    }
    let r_pos = if bytes[pos] == b'r' {
        pos
    } else if (bytes[pos] == b'b' || bytes[pos] == b'c') && bytes.get(pos + 1) == Some(&b'r') {
        pos + 1
    } else {
        return None;
    };
    let mut j = r_pos + 1;
    let mut hashes = 0usize;
    while bytes.get(j) == Some(&b'#') {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) == Some(&b'"') {
        Some((j + 1, hashes))
    } else {
        None
    }
}

fn match_char_or_byte_literal(source: &str, bytes: &[u8], pos: usize) -> Option<usize> {
    let quote_pos = if bytes[pos] == b'\'' {
        pos
    } else if bytes[pos] == b'b'
        && bytes.get(pos + 1) == Some(&b'\'')
        && is_literal_prefix_boundary(bytes, pos)
    {
        pos + 1
    } else {
        return None;
    };

    let next = quote_pos + 1;
    if next >= bytes.len() || bytes[next] == b'\n' {
        return None;
    }
    if bytes[next] == b'\\' {
        // Escaped char literal: `\'`, `\"`, `\\`, `\n`, `\x7F`, `\u{...}`.
        let mut j = next + 2;
        while j < bytes.len() && bytes[j] != b'\'' && bytes[j] != b'\n' && (j - next) <= 16 {
            j += 1;
        }
        if bytes.get(j) == Some(&b'\'') {
            return Some(j + 1);
        }
        return None;
    }
    let ch = source[next..].chars().next()?;
    let after = next + ch.len_utf8();
    if bytes.get(after) == Some(&b'\'') {
        Some(after + 1)
    } else {
        None
    }
}

fn contains_token_boundary(haystack: &str, token: &str) -> bool {
    let mut search_from = 0usize;
    while let Some(rel) = haystack[search_from..].find(token) {
        let start = search_from + rel;
        let end = start + token.len();
        let left_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        let right_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        if left_ok && right_ok {
            return true;
        }
        search_from = end;
    }
    false
}

/// Normalizes whitespace around `::` and `#` so multiline paths (`std::\n fs`) and spaced
/// attributes (`# [ path = ... ]`) cannot evade token checks.
fn collapse_path_whitespace(code: &str) -> String {
    let mut collapsed = String::with_capacity(code.len());
    let mut prev_space = false;
    for ch in code.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    collapsed
        .replace(" ::", "::")
        .replace(":: ", "::")
        .replace("# [", "#[")
        .replace("#[ ", "#[")
}

/// Scans stripped Rust code for any forbidden core token, grouped `std::{...}` import, or `#[path`.
fn scan_core_source(rel_label: &str, raw: &str) -> Vec<String> {
    let stripped = strip_rust_comments_and_literals(raw);
    let mut violations = Vec::new();

    for (idx, line) in stripped.lines().enumerate() {
        for &token in FORBIDDEN_CORE_TOKENS {
            if contains_token_boundary(line, token) {
                violations.push(format!(
                    "{}:{}: forbidden token '{}' in pure core: {}",
                    rel_label,
                    idx + 1,
                    token,
                    line.trim()
                ));
            }
        }
    }

    let collapsed = collapse_path_whitespace(&stripped);
    for &token in FORBIDDEN_CORE_TOKENS {
        if contains_token_boundary(&collapsed, token)
            && !violations.iter().any(|v| v.contains(token))
        {
            violations.push(format!(
                "{rel_label}: multiline forbidden token '{token}' in pure core"
            ));
        }
    }

    if collapsed.contains("#[path") {
        violations.push(format!(
            "{rel_label}: forbidden #[path] attribute in pure core"
        ));
    }

    // Catch grouped `std::{fs, env, ...}` imports across lines.
    let mut search = 0usize;
    while let Some(rel) = collapsed[search..].find("std::{") {
        let brace_start = search + rel + "std::{".len();
        let mut depth = 1usize;
        let mut end = brace_start;
        for (off, ch) in collapsed[brace_start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = brace_start + off;
                        break;
                    }
                }
                _ => {}
            }
        }
        let body = &collapsed[brace_start..end];
        for &member in FORBIDDEN_STD_GROUP_MEMBERS {
            if contains_token_boundary(body, member) {
                violations.push(format!(
                    "{rel_label}: forbidden grouped import 'std::{{{member}}}' in pure core"
                ));
            }
        }
        search = end.saturating_add(1).min(collapsed.len());
    }

    violations
}

#[test]
fn core_directory_has_zero_io_clock_env_net_process_or_regex_imports()
-> Result<(), Box<dyn std::error::Error>> {
    let core_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/core");
    let mut files = Vec::new();
    collect_rs_files(&core_dir, &mut files)?;
    assert!(
        files.len() >= 7,
        "expected >= 7 Rust source files under {}, found {}",
        core_dir.display(),
        files.len()
    );

    let mut violations = Vec::new();
    for path in &files {
        let raw = fs::read_to_string(path)?;
        let rel = path
            .strip_prefix(&core_dir)
            .unwrap_or(path)
            .display()
            .to_string();
        violations.extend(scan_core_source(&rel, &raw));
    }
    assert!(
        violations.is_empty(),
        "PROG-099 critical-path isolation violations:\n{}",
        violations.join("\n")
    );
    Ok(())
}

#[test]
fn core_readme_documents_calc_invariants() -> Result<(), Box<dyn std::error::Error>> {
    let readme_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/core/README.md");
    let readme = fs::read_to_string(&readme_path)?;
    assert!(
        readme.contains("## Invariants"),
        "{} must include a '## Invariants' section",
        readme_path.display()
    );
    for idx in 1..=8 {
        let id = format!("CALC-INV-0{idx}");
        assert!(
            readme.contains(&id),
            "{} missing invariant {id}",
            readme_path.display()
        );
    }
    Ok(())
}

#[test]
fn isolation_scanner_detects_planted_forbidden_import_controls() {
    // Comments and string literals mentioning forbidden names stay clean.
    assert!(
        scan_core_source(
            "clean.rs",
            "// doc mentions std::fs safely\npub const S: &str = \"std::fs /* not comment\";\n"
        )
        .is_empty()
    );

    // Char literal `'"'` followed by string `"/*"` must NOT invert comment state.
    let char_quote_trap = r#"
        pub fn f(s: &str) -> &str { s.trim_matches('"') }
        pub const A: &str = "/*";
        use std::fs;
    "#;
    assert!(
        !scan_core_source("trap.rs", char_quote_trap).is_empty(),
        "scanner must catch std::fs after char literal '\"' and string \"/*\""
    );

    // Raw string containing `/*` must NOT swallow subsequent forbidden imports.
    let raw_str_trap = "pub const R: &str = r#\"/* \"#;\nuse std::net::TcpStream;\n";
    assert!(!scan_core_source("raw.rs", raw_str_trap).is_empty());

    // Grouped `use std::{fs, env};` must be caught.
    assert!(!scan_core_source("grp.rs", "use std::{collections::BTreeMap, fs, env};\n").is_empty());

    // Multiline `std::\n    fs::read` must be caught.
    assert!(!scan_core_source("ml.rs", "fn x() { let _ = std::\n    fs::read(\"a\"); }\n").is_empty());

    // `#[path = "..."]` directive pulling out-of-tree code into `src/core/` must be caught.
    assert!(
        !scan_core_source("path.rs", "#[path = \"../store/mod.rs\"]\nmod escaped;\n").is_empty()
    );

    // Clocks and regex must be caught.
    assert!(!scan_core_source("clk.rs", "let _ = std::time::SystemTime::now();").is_empty());
    assert!(!scan_core_source("re.rs", "use regex::Regex;").is_empty());
}
