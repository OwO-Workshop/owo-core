//! Fail-closed secret-boundary validator ensuring zero raw tokens or credentials ever enter
//! `authd.db`, `StateTable` projections, Agent Handoff Markdown, or logs (`CHARTER.md` §2, §10.6).

pub use owo_ctl::keychain::is_safe_keychain_segment;
use owo_ctl::keychain::{contains_raw_credential, KeychainRef};

use crate::error::AuthError;

/// Validates that `text` contains no raw credential material before persistence or logging.
pub fn reject_raw_credentials(field: &str, text: &str) -> Result<(), AuthError> {
    if text.bytes().any(|b| b == 0) {
        return Err(AuthError::InvalidParams(format!(
            "{field} must not contain NUL bytes"
        )));
    }
    if contains_raw_credential(text) {
        return Err(secret_rejected(field));
    }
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
}
