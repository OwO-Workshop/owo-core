//! Canonical `auth.resolve_ref` DTO and environment-injection deny-list
//! (`OwO-Workshop/owo-core#588`).
//!
//! `owo-authd`, `owo-cli`, and `owo-ptyd` validate through this module so a new
//! forbidden env var cannot drift across consumers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::CtlError;
use crate::model::{validate_host_id, RESERVED_HOST_ALL};

/// Dangerous environment variables that `auth.resolve_ref` MUST NEVER inject.
pub const FORBIDDEN_INJECTED_ENV_VARS: &[&str] = &[
    "PATH",
    "IFS",
    "ENV",
    "BASH_ENV",
    "ZDOTDIR",
    "SHELLOPTS",
    "PS4",
    "CDPATH",
    "HOME",
    "USER",
    "SHELL",
    "TMPDIR",
    "PROMPT_COMMAND",
    "FPATH",
    "GLOBIGNORE",
    "OWO_HOME",
    "OWO_CTL_SOCK",
    "OWO_SESSION_ID",
    "NODE_OPTIONS",
    "PYTHONSTARTUP",
    "PYTHONPATH",
    "PYTHONHOME",
    "RUBYOPT",
    "RUBYLIB",
    "PERL5OPT",
    "PERL5LIB",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "SSH_AUTH_SOCK",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

/// Read-only, metadata-only reference returned by `auth.resolve_ref`.
/// Never contains raw Keychain credential bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedAuthRef {
    /// Concrete host id.
    pub host_id: String,
    /// Provider slug.
    pub provider: String,
    /// Profile slug.
    pub profile: String,
    /// Provider kind label.
    pub provider_kind: String,
    /// Child env var that will receive the Keychain secret, if any.
    #[serde(default)]
    pub env_var: String,
    /// Keychain URI when a credential is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keychain_ref: Option<String>,
    /// Non-secret environment injected into children.
    #[serde(default)]
    pub non_secret_env: BTreeMap<String, String>,
}

/// Fail-closed AuthRef validation error with a stable reason string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRefError {
    /// Human-readable rejection reason.
    pub reason: String,
}

impl AuthRefError {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl From<AuthRefError> for CtlError {
    fn from(err: AuthRefError) -> Self {
        CtlError::InvalidParams(err.reason)
    }
}

fn contains_secret_material(text: &str) -> bool {
    #[cfg(feature = "keychain")]
    {
        crate::keychain::contains_raw_credential(text)
    }
    #[cfg(not(feature = "keychain"))]
    {
        crate::logging::contains_raw_secret(text)
    }
}

/// Validates an environment variable name returned by `auth.resolve_ref`.
pub fn validate_injected_env_var_name(name: &str) -> Result<(), AuthRefError> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !(bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
        || !bytes
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(AuthRefError::new(
            "invalid environment variable name in auth.resolve_ref response",
        ));
    }
    if name.starts_with("LD_")
        || name.starts_with("DYLD_")
        || name.starts_with("BASH_FUNC_")
        || FORBIDDEN_INJECTED_ENV_VARS.contains(&name)
    {
        return Err(AuthRefError::new(format!(
            "forbidden environment variable '{name}' in auth.resolve_ref response"
        )));
    }
    if contains_secret_material(name) {
        return Err(AuthRefError::new(
            "raw credential material is forbidden in env var name",
        ));
    }
    Ok(())
}

/// Validates a profile slug from `auth.resolve_ref`.
pub fn validate_resolved_profile_slug(profile: &str) -> Result<(), AuthRefError> {
    let bytes = profile.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b':'))
    {
        return Err(AuthRefError::new(
            "invalid profile slug in auth.resolve_ref response",
        ));
    }
    Ok(())
}

impl ResolvedAuthRef {
    /// Parses and validates a JSON object from `auth.resolve_ref`.
    pub fn parse_map(
        map: &Map<String, Value>,
        expected_host_id: &str,
        expected_provider: &str,
        expected_profile: Option<&str>,
    ) -> Result<Self, AuthRefError> {
        let req_str = |field: &str| -> Result<String, AuthRefError> {
            let s = map.get(field).and_then(Value::as_str).ok_or_else(|| {
                AuthRefError::new(format!("auth.resolve_ref missing string field '{field}'"))
            })?;
            if contains_secret_material(s) {
                return Err(AuthRefError::new(format!(
                    "raw credential material is forbidden in auth.resolve_ref field '{field}'"
                )));
            }
            Ok(s.to_owned())
        };

        let host_id = req_str("host_id")?;
        if host_id == RESERVED_HOST_ALL {
            return Err(AuthRefError::new(
                "auth.resolve_ref returned wildcard host_id 'all'",
            ));
        }
        validate_host_id(&host_id, true).map_err(|err| AuthRefError::new(err.to_string()))?;
        let provider = req_str("provider")?;
        let profile = req_str("profile")?;
        validate_resolved_profile_slug(&profile)?;
        let provider_kind = req_str("provider_kind")?;
        let env_var = match map.get("env_var") {
            Some(Value::String(s)) => s.clone(),
            None => String::new(),
            Some(_) => {
                return Err(AuthRefError::new(
                    "auth.resolve_ref field 'env_var' must be a string",
                ));
            }
        };
        let keychain_ref = match map.get("keychain_ref") {
            None | Some(Value::Null) => None,
            Some(Value::String(uri)) => Some(uri.clone()),
            Some(_) => {
                return Err(AuthRefError::new(
                    "auth.resolve_ref field 'keychain_ref' must be a string",
                ));
            }
        };
        let mut non_secret_env = BTreeMap::new();
        if let Some(val) = map.get("non_secret_env") {
            let Some(obj) = val.as_object() else {
                return Err(AuthRefError::new(
                    "auth.resolve_ref field 'non_secret_env' must be an object",
                ));
            };
            for (env_name, raw_val) in obj {
                let Some(env_val) = raw_val.as_str() else {
                    return Err(AuthRefError::new(format!(
                        "auth.resolve_ref non_secret_env['{env_name}'] must be a string"
                    )));
                };
                non_secret_env.insert(env_name.clone(), env_val.to_owned());
            }
        }
        let resolved = Self {
            host_id,
            provider,
            profile,
            provider_kind,
            env_var,
            keychain_ref,
            non_secret_env,
        };
        resolved.validate_for(expected_host_id, expected_provider, expected_profile)?;
        Ok(resolved)
    }

    /// Validates metadata, target binding, env deny-list, and `keychain_ref` ownership.
    pub fn validate_for(
        &self,
        expected_host_id: &str,
        expected_provider: &str,
        expected_profile: Option<&str>,
    ) -> Result<(), AuthRefError> {
        validate_host_id(&self.host_id, true).map_err(|err| AuthRefError::new(err.to_string()))?;
        validate_resolved_profile_slug(&self.profile)?;
        if contains_secret_material(&self.host_id)
            || contains_secret_material(&self.provider)
            || contains_secret_material(&self.profile)
            || contains_secret_material(&self.provider_kind)
        {
            return Err(AuthRefError::new(
                "raw credential material is forbidden in auth.resolve_ref metadata",
            ));
        }
        if self.host_id != expected_host_id
            || self.provider != expected_provider
            || expected_profile.is_some_and(|p| self.profile != p)
        {
            return Err(AuthRefError::new(
                "auth.resolve_ref target does not match requested (host_id, provider, profile)",
            ));
        }
        if !self.env_var.is_empty() {
            validate_injected_env_var_name(&self.env_var)?;
        }
        if let Some(uri) = &self.keychain_ref {
            if self.env_var.is_empty() {
                return Err(AuthRefError::new(
                    "auth.resolve_ref returned keychain_ref without env_var",
                ));
            }
            #[cfg(feature = "keychain")]
            {
                let parsed = crate::keychain::KeychainRef::parse_uri(uri)
                    .map_err(|err| AuthRefError::new(err.to_string()))?;
                let expected = crate::keychain::KeychainRef::for_profile(
                    &self.host_id,
                    &self.provider,
                    &self.profile,
                )
                .map_err(|err| AuthRefError::new(err.to_string()))?;
                if parsed != expected {
                    return Err(AuthRefError::new(
                        "auth.resolve_ref keychain_ref does not match resolved profile",
                    ));
                }
            }
            #[cfg(not(feature = "keychain"))]
            {
                if uri.trim().is_empty() {
                    return Err(AuthRefError::new(
                        "auth.resolve_ref field 'keychain_ref' must be a non-empty string",
                    ));
                }
            }
        }
        for (env_name, env_val) in &self.non_secret_env {
            validate_injected_env_var_name(env_name)?;
            if env_val.len() > 1024
                || env_val.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n')
                || contains_secret_material(env_val)
            {
                return Err(AuthRefError::new(format!(
                    "unsafe non_secret_env value for '{env_name}'"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> ResolvedAuthRef {
        ResolvedAuthRef {
            host_id: "local".to_owned(),
            provider: "anthropic".to_owned(),
            profile: "work".to_owned(),
            provider_kind: "cloud".to_owned(),
            env_var: "ANTHROPIC_API_KEY".to_owned(),
            keychain_ref: None,
            non_secret_env: BTreeMap::new(),
        }
    }

    #[test]
    fn rejects_forbidden_env_names() -> Result<(), AuthRefError> {
        for name in [
            "NODE_OPTIONS",
            "DYLD_INSERT_LIBRARIES",
            "BASH_FUNC_x%%",
            "HTTPS_PROXY",
        ] {
            match validate_injected_env_var_name(name) {
                Err(err) => assert!(
                    err.reason.contains("forbidden") || err.reason.contains("invalid"),
                    "{}",
                    err.reason
                ),
                Ok(()) => return Err(AuthRefError::new(format!("{name} must be rejected"))),
            }
        }
        validate_injected_env_var_name("ANTHROPIC_API_KEY")?;
        Ok(())
    }

    #[test]
    fn validate_for_rejects_mismatched_target_and_forbidden_non_secret_env(
    ) -> Result<(), AuthRefError> {
        let mut resolved = sample();
        resolved.validate_for("local", "anthropic", Some("work"))?;
        match resolved.validate_for("local", "openai", Some("work")) {
            Err(err) => assert!(err.reason.contains("does not match")),
            Ok(()) => {
                return Err(AuthRefError::new(
                    "mismatched provider must be rejected".to_owned(),
                ));
            }
        }
        resolved
            .non_secret_env
            .insert("NODE_OPTIONS".to_owned(), "--require=evil".to_owned());
        match resolved.validate_for("local", "anthropic", Some("work")) {
            Err(err) => assert!(err.reason.contains("forbidden")),
            Ok(()) => {
                return Err(AuthRefError::new(
                    "NODE_OPTIONS must be rejected".to_owned(),
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn parse_map_round_trip() -> Result<(), AuthRefError> {
        let payload = json!({
            "host_id": "local",
            "provider": "anthropic",
            "profile": "work",
            "provider_kind": "cloud",
            "env_var": "ANTHROPIC_API_KEY",
            "non_secret_env": {}
        });
        let parsed = ResolvedAuthRef::parse_map(
            payload.as_object().ok_or_else(|| AuthRefError {
                reason: "object".to_owned(),
            })?,
            "local",
            "anthropic",
            Some("work"),
        )?;
        assert_eq!(parsed.profile, "work");
        Ok(())
    }
}
