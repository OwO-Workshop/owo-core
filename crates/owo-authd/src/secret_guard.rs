//! Fail-closed secret-boundary validator ensuring zero raw tokens or credentials ever enter
//! `authd.db`, `StateTable` projections, Agent Handoff Markdown, or logs (`CHARTER.md` §2, §10.6).

use owo_ctl::validate_secret_config_write;
use serde_json::Value;

use crate::error::AuthError;

/// Canonical prefix prefixes for raw credential patterns that must never cross into metadata stores.
const FORBIDDEN_PREFIXES: &[&str] = &[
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
    "akia",
    "asia",
    "bearer ",
    "-----begin ",
];

/// Validates that `text` contains no raw credential material before persistence or logging.
pub fn reject_raw_credentials(field: &str, text: &str) -> Result<(), AuthError> {
    if text.bytes().any(|b| b == 0) {
        return Err(AuthError::InvalidParams(format!(
            "{field} must not contain NUL bytes"
        )));
    }
    let lower = text.to_ascii_lowercase();
    for marker in FORBIDDEN_PREFIXES {
        if contains_token_marker(&lower, marker) {
            return Err(AuthError::SecretRejected {
                field: field.to_owned(),
                reason: "raw credential material is forbidden in metadata, state, or logs; store credentials exclusively in macOS Keychain".to_owned(),
            });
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
            reason: "keychain reference must use 'keychain://<service>/<account>' format".to_owned(),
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

/// Validates a Keychain service or account segment (rejecting whitespace, quotes, shell/stdin
/// control chars, and path traversal).
#[must_use]
pub fn is_safe_keychain_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if seg == "." || seg == ".." || seg.contains("..") {
        return false;
    }
    bytes.iter().all(|&b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'@')
    })
}

fn contains_token_marker(haystack_lower: &str, marker: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = haystack_lower[start..].find(marker) {
        let abs = start + rel;
        let boundary_ok = abs == 0
            || !haystack_lower.as_bytes()[abs - 1].is_ascii_alphanumeric();
        let after = abs + marker.len();
        let has_payload = match marker {
            "bearer " | "-----begin " => haystack_lower[after..].trim_start().len() >= 4,
            "sk-" => haystack_lower[after..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                .count()
                >= 8,
            "akia" | "asia" => haystack_lower[after..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric())
                .count()
                >= 12,
            _ => haystack_lower[after..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                .count()
                >= 4,
        };
        if boundary_ok && has_payload {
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
        validate_keychain_uri("keychain_ref", "keychain://dev.owo.authd.local.gh/work")?;

        let sample_ts = format!("{}{}", ["t", "s", "k", "e", "y", "-"].concat(), "auth-sample1234");
        assert!(matches!(
            reject_raw_credentials("account_label", &sample_ts),
            Err(AuthError::SecretRejected { .. })
        ));

        let sample_bearer = format!("{}AbCdEfGh1234", ["B", "e", "a", "r", "e", "r", " "].concat());
        assert!(matches!(
            reject_raw_credentials("reason", &sample_bearer),
            Err(AuthError::SecretRejected { .. })
        ));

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
