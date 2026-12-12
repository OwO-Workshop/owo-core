//! Fail-closed secret-boundary validator ensuring zero raw tokens or credentials ever enter
//! `authd.db`, `StateTable` projections, Agent Handoff Markdown, or logs (`CHARTER.md` §2, §10.6).

use owo_ctl::validate_secret_config_write;
use serde_json::Value;

use crate::error::AuthError;

/// Case-insensitive raw credential prefix markers forbidden in metadata stores.
const FORBIDDEN_CI_PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "sk-ant-",
    "sk-proj-",
    "sk-live-",
    "sk-test-",
    "sk-",
    "xai-",
    "tskey-",
    "-----begin ",
];

/// Case-sensitive raw credential prefix markers (AWS access key IDs, Google API keys, JWTs).
const FORBIDDEN_CS_PREFIXES: &[&str] = &["AKIA", "ASIA", "AIza", "eyJ"];

/// Validates that `text` contains no raw credential material before persistence or logging.
pub fn reject_raw_credentials(field: &str, text: &str) -> Result<(), AuthError> {
    if text.bytes().any(|b| b == 0) {
        return Err(AuthError::InvalidParams(format!(
            "{field} must not contain NUL bytes"
        )));
    }
    let lower = text.to_ascii_lowercase();
    for marker in FORBIDDEN_CI_PREFIXES {
        if contains_ci_marker(&lower, marker) {
            return Err(secret_rejected(field));
        }
    }
    if contains_auth_header_scheme(&lower, "bearer") || contains_auth_header_scheme(&lower, "basic")
    {
        return Err(secret_rejected(field));
    }
    for marker in FORBIDDEN_CS_PREFIXES {
        if contains_cs_marker(text, marker) {
            return Err(secret_rejected(field));
        }
    }
    Ok(())
}

/// Validates that `keychain_ref` is a safe Keychain reference URI (`keychain://<service>/<account>`)
/// and passes `owo_ctl::validate_secret_config_write`.
pub fn validate_keychain_uri(field: &str, uri: &str) -> Result<(), AuthError> {
    reject_raw_credentials(field, uri)?;
    let Some(rest) = uri.strip_prefix("keychain://") else {
        return Err(AuthError::SecretRejected {
            field: field.to_owned(),
            reason: "keychain reference must use 'keychain://<service>/<account>' format"
                .to_owned(),
        });
    };
    let mut parts = rest.split('/');
    let (Some(svc), Some(acct), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(AuthError::SecretRejected {
            field: field.to_owned(),
            reason: "keychain reference must contain exactly '<service>/<account>'".to_owned(),
        });
    };
    if !is_safe_keychain_segment(svc) || !is_safe_keychain_segment(acct) {
        return Err(AuthError::SecretRejected {
            field: field.to_owned(),
            reason: "keychain service/account segment contains invalid characters".to_owned(),
        });
    }
    validate_secret_config_write(true, &Value::String(uri.to_owned())).map_err(|_| {
        AuthError::SecretRejected {
            field: field.to_owned(),
            reason: "keychain reference rejected by owo-ctl secret boundary".to_owned(),
        }
    })?;
    Ok(())
}

/// Validates a Keychain service or account segment (rejecting whitespace, quotes, leading `'-'`,
/// shell/stdin control chars, and path traversal).
#[must_use]
pub fn is_safe_keychain_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 || bytes[0] == b'-' {
        return false;
    }
    if seg == "." || seg == ".." || seg.contains("..") {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'@'))
}

fn secret_rejected(field: &str) -> AuthError {
    AuthError::SecretRejected {
        field: field.to_owned(),
        reason: "raw credential material is forbidden in metadata, state, or logs; store credentials exclusively in macOS Keychain".to_owned(),
    }
}

fn contains_ci_marker(haystack_lower: &str, marker: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = haystack_lower[start..].find(marker) {
        let abs = start + rel;
        let boundary_ok =
            abs == 0 || !haystack_lower.as_bytes()[abs - 1].is_ascii_alphanumeric();
        let after = abs + marker.len();
        let has_payload = match marker {
            "-----begin " => haystack_lower[after..].trim_start().len() >= 4,
            "sk-" => {
                haystack_lower[after..]
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    .count()
                    >= 8
            }
            _ => {
                haystack_lower[after..]
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    .count()
                    >= 4
            }
        };
        if boundary_ok && has_payload {
            return true;
        }
        start = abs.saturating_add(1);
    }
    false
}

fn contains_auth_header_scheme(haystack_lower: &str, scheme: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = haystack_lower[start..].find(scheme) {
        let abs = start + rel;
        let boundary_ok =
            abs == 0 || !haystack_lower.as_bytes()[abs - 1].is_ascii_alphanumeric();
        let after = abs + scheme.len();
        let rest = &haystack_lower[after..];
        let starts_with_ws = rest
            .as_bytes()
            .first()
            .is_some_and(|b| matches!(b, b' ' | b'\t'));
        if boundary_ok && starts_with_ws {
            let token_len = rest
                .trim_start_matches([' ', '\t'])
                .bytes()
                .take_while(|b| !b.is_ascii_whitespace())
                .count();
            if token_len >= 8 {
                return true;
            }
        }
        start = abs.saturating_add(1);
    }
    false
}

fn contains_cs_marker(haystack: &str, marker: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(marker) {
        let abs = start + rel;
        let boundary_ok = abs == 0 || !haystack.as_bytes()[abs - 1].is_ascii_alphanumeric();
        let after = abs + marker.len();
        let rest = &haystack[after..];
        let matched = match marker {
            "AKIA" | "ASIA" => {
                rest.bytes()
                    .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    .count()
                    >= 16
            }
            "AIza" => {
                rest.bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    .count()
                    >= 20
            }
            "eyJ" => {
                let seg_len = rest
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    .count();
                seg_len >= 10 && rest.as_bytes().get(seg_len) == Some(&b'.')
            }
            _ => false,
        };
        if boundary_ok && matched {
            return true;
        }
        start = abs.saturating_add(1);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_raw_markers_and_accepts_clean_metadata() -> Result<(), AuthError> {
        reject_raw_credentials("account_label", "work-profile@example")?;
        reject_raw_credentials("config_dir", "~/.codex-work")?;
        // Benign lowercase `asia*` slugs must not false-positive as AWS ASIA access keys.
        reject_raw_credentials("profile", "asiapacificprod1")?;
        validate_keychain_uri(
            "keychain_ref",
            "keychain://dev.owo.authd.local.aws/asiapacificprod1",
        )?;

        let sample_ts = format!(
            "{}{}",
            ["t", "s", "k", "e", "y", "-"].concat(),
            "auth-sample1234"
        );
        assert!(matches!(
            reject_raw_credentials("account_label", &sample_ts),
            Err(AuthError::SecretRejected { .. })
        ));

        let sample_bearer_tab = format!("{}\tAbCdEfGh1234", ["B", "e", "a", "r", "e", "r"].concat());
        assert!(matches!(
            reject_raw_credentials("reason", &sample_bearer_tab),
            Err(AuthError::SecretRejected { .. })
        ));

        let sample_basic = format!("{} dXNlcjpwYXNzMTIzNA==", ["B", "a", "s", "i", "c"].concat());
        assert!(matches!(
            reject_raw_credentials("reason", &sample_basic),
            Err(AuthError::SecretRejected { .. })
        ));

        let sample_aws = format!("{}{}", ["A", "K", "I", "A"].concat(), "IOSFODNN7EXAMPLE");
        assert!(matches!(
            reject_raw_credentials("account_label", &sample_aws),
            Err(AuthError::SecretRejected { .. })
        ));

        let sample_jwt = format!(
            "{}hbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig",
            ["e", "y", "J"].concat()
        );
        assert!(matches!(
            reject_raw_credentials("account_label", &sample_jwt),
            Err(AuthError::SecretRejected { .. })
        ));

        assert!(!is_safe_keychain_segment("-A"));
        assert!(matches!(
            validate_keychain_uri("keychain_ref", "keychain://bad..svc/acct"),
            Err(AuthError::SecretRejected { .. })
        ));
        assert!(matches!(
            validate_keychain_uri("keychain_ref", "keychain://svc/acct/extra"),
            Err(AuthError::SecretRejected { .. })
        ));
        Ok(())
    }
}
