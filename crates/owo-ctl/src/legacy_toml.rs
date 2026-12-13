//! Pure, zero-dependency parser for legacy v1 `~/.config/owo/owo.toml` migration
//! into `owod` `config_kv` (`config.import_batch`, `tag: "legacy-owo-toml"`).

use serde_json::{Map, Value};

use crate::logging::is_sensitive_value;
use crate::model::{is_valid_config_key, ConfigSetEntry};

/// Canonical `config_history` tag stamped on legacy `owo.toml` migrations.
pub const LEGACY_TOML_IMPORT_TAG: &str = "legacy-owo-toml";

/// Normalized sensitive key segments matching `owod::config_store::SECRET_KEY_SEGMENTS`.
const SECRET_KEY_SEGMENTS: &[&str] = &[
    "secret",
    "token",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "private_key",
    "credential",
    "access_code",
    "signing_key",
    "authorization",
    "cookie",
];

/// Metadata recorded when a legacy `owo.toml` key is rejected/redacted as secret material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedSecretKey {
    pub key: String,
    pub reason: String,
}

/// Outcome of parsing a legacy v1 `owo.toml` document into an atomic `config.import_batch` set.
#[derive(Debug, Clone, PartialEq)]
pub struct LegacyTomlParseResult {
    pub entries: Vec<ConfigSetEntry>,
    pub rejected_secrets: Vec<RejectedSecretKey>,
}

/// Returns `true` when `key` matches secret-key naming conventions (`ADR-0002`).
#[must_use]
pub fn is_legacy_secret_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace('-', "_");
    normalized.split('.').any(|seg| {
        SECRET_KEY_SEGMENTS
            .iter()
            .any(|needle| seg.contains(needle))
    })
}

fn is_valid_keychain_ref(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("keychain://") else {
        return false;
    };
    if rest.is_empty() || rest.len() > 240 || rest.contains("..") {
        return false;
    }
    let Some((service, account)) = rest.split_once('/') else {
        return false;
    };
    if service.is_empty() || account.is_empty() || account.contains('/') {
        return false;
    }
    let seg_ok = |s: &str| {
        s != "."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    seg_ok(service) && seg_ok(account) && !is_sensitive_value(raw)
}

fn value_has_raw_secret(value: &Value) -> bool {
    match value {
        Value::String(s) => is_sensitive_value(s),
        Value::Array(items) => items.iter().any(value_has_raw_secret),
        Value::Object(map) => map.iter().any(|(k, v)| {
            is_sensitive_value(k)
                || (is_legacy_secret_key(k) && !is_allowed_secret_value(v))
                || value_has_raw_secret(v)
        }),
        _ => false,
    }
}

fn is_allowed_secret_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => is_valid_keychain_ref(s),
        _ => false,
    }
}

/// Parses a flat or sectioned legacy v1 `owo.toml` string into validated non-secret
/// [`ConfigSetEntry`] items while separating secret-typed keys / raw credentials for
/// actionable macOS Keychain guidance.
pub fn parse_legacy_owo_toml(input: &str) -> Result<LegacyTomlParseResult, String> {
    let mut section: Option<String> = None;
    let mut entries = Vec::new();
    let mut rejected_secrets = Vec::new();

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[") {
            return Err(format!(
                "line {line_no}: array-of-tables syntax is not supported in legacy owo.toml migration"
            ));
        }
        if let Some(rest) = line.strip_prefix('[') {
            let Some(header) = rest.strip_suffix(']') else {
                return Err(format!("line {line_no}: unterminated section header"));
            };
            let normalized = normalize_toml_key_path(header.trim(), line_no)?;
            section = Some(normalized);
            continue;
        }

        let Some((lhs, rhs)) = split_key_value(line) else {
            return Err(format!("line {line_no}: expected 'key = value' assignment"));
        };
        let local_key = normalize_toml_key_path(lhs.trim(), line_no)?;
        let full_key = match &section {
            Some(sec) => format!("{sec}.{local_key}"),
            None => local_key,
        };
        if !is_valid_config_key(&full_key) {
            return Err(format!(
                "line {line_no}: key '{full_key}' is not a valid owo.db config key"
            ));
        }

        let value = parse_toml_value(rhs.trim(), line_no)?;
        if is_legacy_secret_key(&full_key) {
            if is_allowed_secret_value(&value) {
                entries.push(ConfigSetEntry {
                    key: full_key,
                    value,
                    extra: Map::new(),
                });
            } else {
                rejected_secrets.push(RejectedSecretKey {
                    key: full_key,
                    reason: "secret-typed key cannot be stored plaintext in owo.db; store it in macOS Keychain and reference via 'keychain://<service>/<account>'".to_owned(),
                });
            }
            continue;
        }
        if value_has_raw_secret(&value) {
            rejected_secrets.push(RejectedSecretKey {
                key: full_key,
                reason: "value contains raw credential material; move it to macOS Keychain and reference via 'keychain://<service>/<account>'".to_owned(),
            });
            continue;
        }

        entries.push(ConfigSetEntry {
            key: full_key,
            value,
            extra: Map::new(),
        });
    }

    Ok(LegacyTomlParseResult {
        entries,
        rejected_secrets,
    })
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (byte_idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..byte_idx],
                _ => {}
            }
        }
    }
    line
}

fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (byte_idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '=' => return Some((&line[..byte_idx], &line[byte_idx + 1..])),
                _ => {}
            }
        }
    }
    None
}

fn normalize_toml_key_path(raw: &str, line_no: usize) -> Result<String, String> {
    if raw.is_empty() {
        return Err(format!("line {line_no}: empty TOML key or section name"));
    }
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for ch in raw.chars() {
        if in_double {
            if escaped {
                current.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '.' => {
                    let seg = current.trim().to_ascii_lowercase();
                    if seg.is_empty() {
                        return Err(format!("line {line_no}: empty key segment in '{raw}'"));
                    }
                    segments.push(seg);
                    current.clear();
                }
                _ => current.push(ch),
            }
        }
    }
    if in_double || in_single {
        return Err(format!("line {line_no}: unterminated quoted key '{raw}'"));
    }
    let seg = current.trim().to_ascii_lowercase();
    if seg.is_empty() {
        return Err(format!(
            "line {line_no}: empty trailing key segment in '{raw}'"
        ));
    }
    segments.push(seg);
    Ok(segments.join("."))
}

fn parse_toml_value(raw: &str, line_no: usize) -> Result<Value, String> {
    if raw.is_empty() {
        return Err(format!("line {line_no}: missing value"));
    }
    if raw == "true" {
        return Ok(Value::Bool(true));
    }
    if raw == "false" {
        return Ok(Value::Bool(false));
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return parse_double_quoted(inner, line_no).map(Value::String);
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        if inner.contains('\'') {
            return Err(format!("line {line_no}: invalid literal string"));
        }
        return Ok(Value::String(inner.to_owned()));
    }
    if let Some(inner) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return parse_toml_array(inner, line_no);
    }

    let cleaned = raw.replace('_', "");
    if let Ok(n) = cleaned.parse::<i64>() {
        return Ok(Value::from(n));
    }
    match cleaned.parse::<f64>() {
        Ok(f) if f.is_finite() => {
            return serde_json::Number::from_f64(f)
                .map(Value::Number)
                .ok_or_else(|| format!("line {line_no}: non-finite float '{raw}'"));
        }
        _ => {}
    }

    Err(format!("line {line_no}: unsupported TOML value '{raw}'"))
}

fn parse_double_quoted(inner: &str, line_no: usize) -> Result<String, String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    return Err(format!("line {line_no}: unsupported escape '\\{other}'"));
                }
                None => return Err(format!("line {line_no}: trailing backslash in string")),
            }
        } else if ch == '"' {
            return Err(format!("line {line_no}: unescaped quote in string"));
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn parse_toml_array(inner: &str, line_no: usize) -> Result<Value, String> {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let mut items = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for (idx, ch) in trimmed.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '[' => depth += 1,
                ']' => {
                    depth = depth
                        .checked_sub(1)
                        .ok_or_else(|| format!("line {line_no}: unmatched ']' in array"))?;
                }
                ',' if depth == 0 => {
                    let elem = trimmed[start..idx].trim();
                    if elem.is_empty() {
                        return Err(format!("line {line_no}: empty array element"));
                    }
                    items.push(parse_toml_value(elem, line_no)?);
                    start = idx + 1;
                }
                _ => {}
            }
        }
    }
    if in_double || in_single || depth != 0 {
        return Err(format!("line {line_no}: unterminated array value"));
    }
    let tail = trimmed[start..].trim();
    if !tail.is_empty() {
        items.push(parse_toml_value(tail, line_no)?);
    }
    Ok(Value::Array(items))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flat_and_sectioned_toml_and_separates_secrets() -> Result<(), String> {
        let toml = r#"
# Legacy v1 owo.toml
version = 1

[display]
mode = "fun" # inline comment
audio = true

[logging]
level = 'debug'

[auth]
enabled_providers = ["github", "claude"]
api_key = "sk-ant-raw-plaintext-secret"
oauth_token = "keychain://owo.auth/github"
notes = "ghp_1234567890abcdef1234567890"
"#;

        let parsed = parse_legacy_owo_toml(toml)?;
        assert_eq!(parsed.entries.len(), 6);
        assert_eq!(parsed.entries[0].key, "version");
        assert_eq!(parsed.entries[0].value, Value::from(1));
        assert_eq!(parsed.entries[1].key, "display.mode");
        assert_eq!(parsed.entries[1].value, Value::String("fun".to_owned()));
        assert_eq!(parsed.entries[2].key, "display.audio");
        assert_eq!(parsed.entries[2].value, Value::Bool(true));
        assert_eq!(parsed.entries[3].key, "logging.level");
        assert_eq!(parsed.entries[3].value, Value::String("debug".to_owned()));
        assert_eq!(parsed.entries[4].key, "auth.enabled_providers");
        assert_eq!(
            parsed.entries[4].value,
            serde_json::json!(["github", "claude"])
        );
        assert_eq!(parsed.entries[5].key, "auth.oauth_token");
        assert_eq!(
            parsed.entries[5].value,
            Value::String("keychain://owo.auth/github".to_owned())
        );

        assert_eq!(parsed.rejected_secrets.len(), 2);
        assert_eq!(parsed.rejected_secrets[0].key, "auth.api_key");
        assert_eq!(parsed.rejected_secrets[1].key, "auth.notes");
        // Verify neither reason leaks raw secret values.
        for rej in &parsed.rejected_secrets {
            assert!(!rej.reason.contains("sk-ant-"));
            assert!(!rej.reason.contains("ghp_"));
        }
        Ok(())
    }

    #[test]
    fn rejects_malformed_toml_fail_closed() {
        assert!(parse_legacy_owo_toml("[unterminated").is_err());
        assert!(parse_legacy_owo_toml("not_an_assignment").is_err());
        assert!(parse_legacy_owo_toml("[[array_table]]").is_err());
        assert!(parse_legacy_owo_toml("key = [\"unterminated\"").is_err());
    }
}
