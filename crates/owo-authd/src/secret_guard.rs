//! Fail-closed secret-boundary validator ensuring zero raw tokens or credentials ever enter
//! `authd.db`, `StateTable` projections, Agent Handoff Markdown, or logs (`CHARTER.md` §2, §10.6),
//! and enforcing Anthropic consumer OAuth (`sk-ant-oat*`) rejection with a 3-part remediation.

use std::collections::BTreeMap;

pub use owo_ctl::keychain::is_safe_keychain_segment;
use owo_ctl::keychain::{contains_raw_credential, KeychainRef};

use crate::error::AuthError;

/// Prefix of Anthropic consumer OAuth tokens rejected fail-closed for decoupled `anthropic` auth.
pub(crate) const ANTHROPIC_CONSUMER_OAUTH_PREFIX: &str = "sk-ant-oat";

/// 3-part fail-closed remediation for rejected `sk-ant-oat*` consumer OAuth tokens.
pub(crate) const ANTHROPIC_OAUTH_REJECTION_REASON: &str = "Anthropic consumer OAuth tokens (sk-ant-oat*) are rejected fail-closed for provider 'anthropic'. Fix: (1) use a standard Anthropic API key (sk-ant-api*) with provider 'anthropic', (2) switch to AWS Bedrock ('bedrock' with AWS_PROFILE/AWS_REGION), or (3) switch to Google Vertex AI ('vertex' with GOOGLE_CLOUD_PROJECT/GOOGLE_CLOUD_LOCATION).";

/// Hard upper bound on non-secret metadata entries stored per auth profile (`metadata_json`).
pub(crate) const MAX_METADATA_ENTRIES: usize = 32;

/// Hard upper bound on serialized `metadata_json` bytes stored per auth profile.
pub(crate) const MAX_METADATA_JSON_BYTES: usize = 4_096;

const MAX_METADATA_KEY_LEN: usize = 64;
const MAX_METADATA_VALUE_LEN: usize = 512;

/// Normalized uppercase markers forbidden inside non-secret metadata key names (checked after
/// collapsing `-` and `.` to `_`, and in separator-stripped compact form).
const FORBIDDEN_METADATA_KEY_MARKERS: &[&str] = &[
    "API_KEY",
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "PRIVATE_KEY",
    "AUTHKEY",
    "AUTH_KEY",
    "ACCESS_KEY",
    "CREDENTIAL",
    "COOKIE",
    "BEARER",
];

const FORBIDDEN_METADATA_COMPACT_MARKERS: &[&str] = &[
    "APIKEY",
    "PRIVATEKEY",
    "AUTHKEY",
    "ACCESSKEY",
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "COOKIE",
    "BEARER",
];

/// Returns `true` when `text` starts with or contains an Anthropic consumer OAuth token marker
/// (`sk-ant-oat*`, case-insensitive on token boundaries).
#[must_use]
pub(crate) fn is_anthropic_consumer_oauth_token(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(ANTHROPIC_CONSUMER_OAUTH_PREFIX) {
        let abs = start + rel;
        let boundary_ok = abs == 0 || !lower.as_bytes()[abs - 1].is_ascii_alphanumeric();
        if boundary_ok {
            return true;
        }
        start = abs.saturating_add(1);
    }
    false
}

/// Rejects Anthropic consumer OAuth tokens (`sk-ant-oat*`) fail-closed with a 3-part fix
/// pointing to standard Anthropic API keys, `bedrock`, or `vertex`. Never echoes raw input.
pub(crate) fn reject_anthropic_consumer_oauth(field: &str, text: &str) -> Result<(), AuthError> {
    if text.bytes().any(|b| b == 0) {
        return Err(AuthError::InvalidParams(format!(
            "{field} must not contain NUL bytes"
        )));
    }
    if is_anthropic_consumer_oauth_token(text) {
        return Err(AuthError::SecretRejected {
            field: field.to_owned(),
            reason: ANTHROPIC_OAUTH_REJECTION_REASON.to_owned(),
        });
    }
    Ok(())
}

/// Validates that `text` contains no raw credential material before persistence or logging.
pub fn reject_raw_credentials(field: &str, text: &str) -> Result<(), AuthError> {
    reject_anthropic_consumer_oauth(field, text)?;
    if contains_raw_credential(text) {
        return Err(secret_rejected(field));
    }
    Ok(())
}

/// Validates a single non-secret metadata key/value entry fail-closed.
pub(crate) fn validate_metadata_entry(
    field: &str,
    key: &str,
    value: &str,
) -> Result<(), AuthError> {
    let key_bytes = key.as_bytes();
    if key_bytes.is_empty() || key_bytes.len() > MAX_METADATA_KEY_LEN {
        return Err(AuthError::InvalidParams(format!(
            "{field} key length must be 1..={MAX_METADATA_KEY_LEN} bytes"
        )));
    }
    if !(key_bytes[0].is_ascii_alphabetic() || key_bytes[0] == b'_')
        || !key_bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(AuthError::InvalidParams(format!(
            "{field} key '{key}' contains forbidden characters"
        )));
    }
    reject_raw_credentials(field, key)?;
    let upper_norm: String = key
        .chars()
        .map(|c| match c {
            '-' | '.' => '_',
            other => other.to_ascii_uppercase(),
        })
        .collect();
    let upper_compact: String = upper_norm.chars().filter(|&c| c != '_').collect();
    if FORBIDDEN_METADATA_KEY_MARKERS
        .iter()
        .any(|marker| upper_norm.contains(marker))
        || FORBIDDEN_METADATA_COMPACT_MARKERS
            .iter()
            .any(|marker| upper_compact.contains(marker))
    {
        return Err(AuthError::SecretRejected {
            field: field.to_owned(),
            reason: format!(
                "metadata key '{key}' looks like a secret; store credentials exclusively in macOS Keychain"
            ),
        });
    }

    if value.is_empty() || value.len() > MAX_METADATA_VALUE_LEN {
        return Err(AuthError::InvalidParams(format!(
            "{field}['{key}'] value length must be 1..={MAX_METADATA_VALUE_LEN} bytes"
        )));
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(AuthError::InvalidParams(format!(
            "{field}['{key}'] value must not contain control characters"
        )));
    }
    reject_raw_credentials(field, value)?;
    Ok(())
}

/// Validates a non-secret profile metadata map (`metadata_json` / `non_secret_env`) fail-closed:
/// enforces entry/size bounds, rejects secret-looking key names, rejects control characters,
/// and scans every key, value, and serialized JSON representation for raw credentials.
pub(crate) fn validate_metadata_map(
    field: &str,
    metadata: &BTreeMap<String, String>,
) -> Result<(), AuthError> {
    if metadata.len() > MAX_METADATA_ENTRIES {
        return Err(AuthError::InvalidParams(format!(
            "{field} exceeds maximum of {MAX_METADATA_ENTRIES} entries"
        )));
    }
    for (key, value) in metadata {
        validate_metadata_entry(field, key, value)?;
    }

    let serialized = serde_json::to_string(metadata)
        .map_err(|err| AuthError::json(format!("serialize {field}"), err))?;
    if serialized.len() > MAX_METADATA_JSON_BYTES {
        return Err(AuthError::InvalidParams(format!(
            "{field} exceeds maximum serialized size of {MAX_METADATA_JSON_BYTES} bytes"
        )));
    }
    reject_raw_credentials(field, &serialized)?;
    Ok(())
}

/// Validates that `keychain_ref` is a safe Keychain reference URI (`keychain://<service>/<account>`)
/// delegating single-source-of-truth URI validation to [`owo_ctl::keychain::KeychainRef::parse_uri`].
pub fn validate_keychain_uri(field: &str, uri: &str) -> Result<(), AuthError> {
    reject_raw_credentials(field, uri)?;
    let _ = KeychainRef::parse_uri(uri).map_err(|err| AuthError::SecretRejected {
        field: field.to_owned(),
        reason: err.to_string(),
    })?;
    Ok(())
}

fn secret_rejected(field: &str) -> AuthError {
    AuthError::SecretRejected {
        field: field.to_owned(),
        reason: "raw credential material is forbidden in metadata, state, or logs; store credentials exclusively in macOS Keychain".to_owned(),
    }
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

    #[test]
    fn rejects_anthropic_consumer_oauth_tokens_with_three_part_fix() -> Result<(), AuthError> {
        let oat_prefix = ["s", "k", "-", "a", "n", "t", "-", "o", "a", "t"].concat();
        let oat_token = format!("{oat_prefix}01-ConsumerOAuthFixture0123456789");
        let oat_upper = oat_token.to_ascii_uppercase();
        let api_prefix = ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat();
        let api_token = format!("{api_prefix}03-StandardApiKeyFixture0123456789");

        assert!(is_anthropic_consumer_oauth_token(&oat_token));
        assert!(is_anthropic_consumer_oauth_token(&oat_upper));
        assert!(is_anthropic_consumer_oauth_token(&format!("  {oat_token}")));
        assert!(is_anthropic_consumer_oauth_token(&format!("note: {oat_token}")));
        assert!(!is_anthropic_consumer_oauth_token(&api_token));

        // Standard API key passes the OAuth-specific check (allowed in Keychain for anthropic),
        // while still rejected by metadata `reject_raw_credentials`.
        reject_anthropic_consumer_oauth("credential", &api_token)?;
        assert!(matches!(
            reject_raw_credentials("metadata_json", &api_token),
            Err(AuthError::SecretRejected { .. })
        ));

        let err = match reject_anthropic_consumer_oauth("credential", &oat_token) {
            Err(e) => e,
            Ok(()) => {
                return Err(AuthError::InvalidParams(
                    "expected sk-ant-oat* rejection".to_owned(),
                ))
            }
        };
        let rendered = err.to_string();
        assert!(matches!(err, AuthError::SecretRejected { .. }));
        assert!(!rendered.contains(&oat_token));
        assert!(rendered.contains("sk-ant-api*"));
        assert!(rendered.contains("bedrock"));
        assert!(rendered.contains("vertex"));

        // Metadata boundary also surfaces the 3-part fix for sk-ant-oat*.
        let meta_err = match reject_raw_credentials("account_label", &oat_token) {
            Err(e) => e,
            Ok(()) => {
                return Err(AuthError::InvalidParams(
                    "expected metadata sk-ant-oat* rejection".to_owned(),
                ))
            }
        };
        assert!(meta_err.to_string().contains("bedrock"));
        assert!(meta_err.to_string().contains("vertex"));
        Ok(())
    }

    #[test]
    fn metadata_map_accepts_non_secret_env_and_rejects_secrets() -> Result<(), AuthError> {
        let valid = BTreeMap::from([
            ("AWS_PROFILE".to_owned(), "prod-bedrock".to_owned()),
            ("AWS_REGION".to_owned(), "us-east-1".to_owned()),
            ("GOOGLE_CLOUD_PROJECT".to_owned(), "owo-prod-123".to_owned()),
            ("GOOGLE_CLOUD_LOCATION".to_owned(), "us-central1".to_owned()),
            (
                "OPENAI_BASE_URL".to_owned(),
                "http://127.0.0.1:11434/v1".to_owned(),
            ),
            ("OLLAMA_HOST".to_owned(), "http://127.0.0.1:11434".to_owned()),
        ]);
        validate_metadata_map("metadata_json", &valid)?;

        // Rejects secret-looking key names (including hyphenated, dotted, and compact variants).
        for (idx, candidate_name) in [
            "ANTHROPIC_API_KEY",
            "api-key",
            "anthropic-api-key",
            "aws.access.key",
            "private-key",
            "auth-key",
            "APIKEY",
            "ACCESSKEY",
            "PRIVATEKEY",
        ]
        .into_iter()
        .enumerate()
        {
            let entry_map = BTreeMap::from([(candidate_name.to_owned(), "placeholder".to_owned())]);
            assert!(
                matches!(
                    validate_metadata_map("metadata_json", &entry_map),
                    Err(AuthError::SecretRejected { .. })
                ),
                "expected disallowed metadata key #{idx} to be rejected"
            );
        }

        // Rejects raw credentials inside otherwise benign keys.
        let raw_val = format!(
            "{}SampleFixtureKey0123456789",
            ["s", "k", "-", "a", "n", "t", "-"].concat()
        );
        let secret_val = BTreeMap::from([("AWS_REGION".to_owned(), raw_val)]);
        assert!(matches!(
            validate_metadata_map("metadata_json", &secret_val),
            Err(AuthError::SecretRejected { .. })
        ));

        // Rejects control characters and invalid key characters.
        let ctrl_val = BTreeMap::from([("AWS_REGION".to_owned(), "us-east-1\nBAD=1".to_owned())]);
        assert!(matches!(
            validate_metadata_map("metadata_json", &ctrl_val),
            Err(AuthError::InvalidParams(_))
        ));
        let bad_key = BTreeMap::from([("BAD KEY!".to_owned(), "ok".to_owned())]);
        assert!(matches!(
            validate_metadata_map("metadata_json", &bad_key),
            Err(AuthError::InvalidParams(_))
        ));
        Ok(())
    }
}
