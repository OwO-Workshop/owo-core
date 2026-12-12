//! Keychain-only secret boundary (`KeychainBackend` trait, zeroizing [`CredentialBlob`],
//! real macOS `/usr/bin/security -i` adapter, and injectable [`MemoryKeychainBackend`]).
//!
//! Security invariants:
//! - [`CredentialBlob`] never implements `Display` or `Serialize`, redacts `Debug`, and
//!   zeroizes its heap buffer on drop.
//! - [`MacOsKeychainBackend`] writes credentials strictly over stdin to `/usr/bin/security -i`
//!   (`-X <hex>`) so raw credential values NEVER appear in `argv` (`ps` leaks) or temp files.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{Ordering, compiler_fence};

use owo_ctl::REDACTED;

use crate::error::AuthError;
use crate::model::{AuthProvider, validate_concrete_host_id, validate_slug};
use crate::secret_guard::{is_safe_keychain_segment, validate_keychain_uri};

/// Canonical Keychain item address (`keychain://<service>/<account>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeychainRef {
    pub service: String,
    pub account: String,
}

impl KeychainRef {
    /// Constructs a canonical `owo-authd` Keychain reference scoped by `(host_id, provider, profile)`.
    pub fn for_profile(
        host_id: &str,
        provider: AuthProvider,
        profile: &str,
    ) -> Result<Self, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("profile", profile)?;
        let service = format!("dev.owo.authd.{host}.{}", provider.as_str());
        let account = profile.to_owned();
        Self::new(service, account)
    }

    /// Constructs and validates an explicit [`KeychainRef`].
    pub fn new(service: String, account: String) -> Result<Self, AuthError> {
        if !is_safe_keychain_segment(&service) {
            return Err(AuthError::InvalidParams(format!(
                "invalid keychain service segment '{service}'"
            )));
        }
        if !is_safe_keychain_segment(&account) {
            return Err(AuthError::InvalidParams(format!(
                "invalid keychain account segment '{account}'"
            )));
        }
        let candidate = Self { service, account };
        validate_keychain_uri("keychain_ref", &candidate.to_uri())?;
        Ok(candidate)
    }

    /// Parses a persisted `keychain://<service>/<account>` URI back into a [`KeychainRef`].
    pub fn parse_uri(uri: &str) -> Result<Self, AuthError> {
        validate_keychain_uri("keychain_ref", uri)?;
        let Some(rest) = uri.strip_prefix("keychain://") else {
            return Err(AuthError::InvalidParams("missing keychain:// prefix".to_owned()));
        };
        let Some((svc, acct)) = rest.split_once('/') else {
            return Err(AuthError::InvalidParams(
                "keychain URI missing '/' separator".to_owned(),
            ));
        };
        Self::new(svc.to_owned(), acct.to_owned())
    }

    /// Formats this reference as the metadata-safe URI stored in `authd.db`.
    #[must_use]
    pub fn to_uri(&self) -> String {
        format!("keychain://{}/{}", self.service, self.account)
    }
}

/// Zeroizing, non-serializable credential wrapper enforcing Keychain-only secret boundaries
/// at the Rust type level (`PROG-100`).
pub struct CredentialBlob {
    bytes: Vec<u8>,
}

impl CredentialBlob {
    /// Creates a new [`CredentialBlob`] from raw UTF-8 credential text (rejecting empty or NUL).
    pub fn from_utf8(raw: impl Into<String>) -> Result<Self, AuthError> {
        let owned = raw.into();
        if owned.is_empty() {
            return Err(AuthError::InvalidParams(
                "credential payload must not be empty".to_owned(),
            ));
        }
        if owned.as_bytes().contains(&0) {
            return Err(AuthError::InvalidParams(
                "credential payload must not contain NUL bytes".to_owned(),
            ));
        }
        Ok(Self {
            bytes: owned.into_bytes(),
        })
    }

    /// Returns the raw byte slice strictly for Keychain I/O or direct child env-var injection.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the UTF-8 representation strictly for direct child env-var injection.
    pub fn as_str(&self) -> Result<&str, AuthError> {
        std::str::from_utf8(&self.bytes)
            .map_err(|_| AuthError::InvalidParams("credential bytes are not valid UTF-8".to_owned()))
    }
}

impl fmt::Debug for CredentialBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CredentialBlob({REDACTED}, len={})", self.bytes.len())
    }
}

impl Drop for CredentialBlob {
    fn drop(&mut self) {
        // Volatile zeroization prevents the optimizer from eliding buffer erasure on drop.
        for byte in &mut self.bytes {
            // SAFETY: `byte` is a valid, uniquely borrowed `&mut u8` inside `self.bytes`.
            unsafe {
                std::ptr::write_volatile(byte, 0u8);
            }
        }
        compiler_fence(Ordering::SeqCst);
        self.bytes.clear();
    }
}

/// Trait abstracting secret storage so production uses macOS Keychain while tests inject
/// an isolated in-memory store with zero real Login Keychain mutations.
pub trait KeychainBackend: Send + Sync {
    /// Stores or updates a credential exclusively in the Keychain backend.
    fn store_credential(
        &self,
        key_ref: &KeychainRef,
        blob: &CredentialBlob,
    ) -> Result<(), AuthError>;

    /// Loads a credential strictly for in-memory child process env injection.
    fn load_credential(&self, key_ref: &KeychainRef) -> Result<Option<CredentialBlob>, AuthError>;

    /// Deletes a credential from the Keychain backend, returning `true` if one existed.
    fn delete_credential(&self, key_ref: &KeychainRef) -> Result<bool, AuthError>;

    /// Checks existence without reading credential bytes when supported.
    fn has_credential(&self, key_ref: &KeychainRef) -> Result<bool, AuthError>;
}

/// Real macOS Keychain backend backed by `/usr/bin/security`.
///
/// Uses `/usr/bin/security -i` (stdin pipe with `-X <hex>`) for writes so raw credential values
/// never appear in process arguments (`argv`) or temporary files.
#[derive(Debug, Default, Clone)]
pub struct MacOsKeychainBackend {
    keychain_path: Option<String>,
}

impl MacOsKeychainBackend {
    /// Uses the current user's default macOS login Keychain.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            keychain_path: None,
        }
    }

    /// Targets an explicit macOS keychain file path (for isolated keychain fixtures).
    pub fn with_keychain_path(path: impl Into<String>) -> Result<Self, AuthError> {
        let p = path.into();
        if p.is_empty() || p.bytes().any(|b| b < 0x20 || b == 0x7F || b == b'"' || b == b'\'') {
            return Err(AuthError::InvalidParams(
                "keychain path contains invalid characters".to_owned(),
            ));
        }
        Ok(Self {
            keychain_path: Some(p),
        })
    }

    fn build_add_stdin_command(&self, key_ref: &KeychainRef, hex_payload: &str) -> String {
        let mut line = format!(
            "add-generic-password -U -s {} -a {} -X {}",
            key_ref.service, key_ref.account, hex_payload
        );
        if let Some(ref kc) = self.keychain_path {
            line.push(' ');
            line.push_str(kc);
        }
        line.push('\n');
        line
    }
}

impl KeychainBackend for MacOsKeychainBackend {
    fn store_credential(
        &self,
        key_ref: &KeychainRef,
        blob: &CredentialBlob,
    ) -> Result<(), AuthError> {
        // Re-validate segments before constructing interactive stdin command.
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let mut hex_payload = encode_hex(blob.as_bytes());
        let mut cmd_line = self.build_add_stdin_command(&validated, &hex_payload);
        zeroize_string(&mut hex_payload);

        let mut child = Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| AuthError::io("spawn /usr/bin/security -i", err))?;

        let write_result = if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(cmd_line.as_bytes())
                .and_then(|()| stdin.flush())
        } else {
            Err(std::io::Error::other("security -i stdin pipe missing"))
        };
        // Zeroize temporary command line string bytes immediately after pipe write.
        zeroize_string(&mut cmd_line);

        if let Err(err) = write_result {
            let _ = child.kill();
            let _ = child.wait();
            return Err(AuthError::io("write credential to security -i stdin", err));
        }

        let output = child
            .wait_with_output()
            .map_err(|err| AuthError::io("wait /usr/bin/security -i", err))?;
        if !output.status.success() {
            return Err(AuthError::Keychain {
                context: "store_credential".to_owned(),
                details: format!("security exited with status {}", output.status),
            });
        }
        Ok(())
    }

    fn load_credential(&self, key_ref: &KeychainRef) -> Result<Option<CredentialBlob>, AuthError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let mut cmd = Command::new("/usr/bin/security");
        cmd.args([
            "find-generic-password",
            "-s",
            &validated.service,
            "-a",
            &validated.account,
            "-w",
        ]);
        if let Some(ref kc) = self.keychain_path {
            cmd.arg(kc);
        }
        let output = cmd
            .stdin(Stdio::null())
            .output()
            .map_err(|err| AuthError::io("run /usr/bin/security find-generic-password", err))?;

        if output.status.code() == Some(44) {
            return Ok(None);
        }
        if !output.status.success() {
            return Err(AuthError::Keychain {
                context: "load_credential".to_owned(),
                details: format!("security exited with status {}", output.status),
            });
        }
        let mut text = String::from_utf8(output.stdout).map_err(|_| AuthError::Keychain {
            context: "load_credential".to_owned(),
            details: "keychain returned non-UTF-8 bytes".to_owned(),
        })?;
        while text.ends_with('\n') || text.ends_with('\r') {
            text.pop();
        }
        if text.is_empty() {
            return Ok(None);
        }
        Ok(Some(CredentialBlob::from_utf8(text)?))
    }

    fn delete_credential(&self, key_ref: &KeychainRef) -> Result<bool, AuthError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let mut cmd = Command::new("/usr/bin/security");
        cmd.args([
            "delete-generic-password",
            "-s",
            &validated.service,
            "-a",
            &validated.account,
        ]);
        if let Some(ref kc) = self.keychain_path {
            cmd.arg(kc);
        }
        let output = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|err| AuthError::io("run /usr/bin/security delete-generic-password", err))?;

        if output.status.code() == Some(44) {
            return Ok(false);
        }
        if !output.status.success() {
            return Err(AuthError::Keychain {
                context: "delete_credential".to_owned(),
                details: format!("security exited with status {}", output.status),
            });
        }
        Ok(true)
    }

    fn has_credential(&self, key_ref: &KeychainRef) -> Result<bool, AuthError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let mut cmd = Command::new("/usr/bin/security");
        cmd.args([
            "find-generic-password",
            "-s",
            &validated.service,
            "-a",
            &validated.account,
        ]);
        if let Some(ref kc) = self.keychain_path {
            cmd.arg(kc);
        }
        let output = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|err| AuthError::io("run /usr/bin/security find-generic-password", err))?;

        if output.status.code() == Some(44) {
            return Ok(false);
        }
        if !output.status.success() {
            return Err(AuthError::Keychain {
                context: "has_credential".to_owned(),
                details: format!("security exited with status {}", output.status),
            });
        }
        Ok(true)
    }
}

/// Thread-safe injectable in-memory Keychain backend for deterministic tests.
#[derive(Default)]
pub struct MemoryKeychainBackend {
    entries: Mutex<BTreeMap<(String, String), Vec<u8>>>,
}

impl MemoryKeychainBackend {
    /// Creates an empty in-memory Keychain store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of stored Keychain entries (metadata only; never reveals values).
    pub fn entry_count(&self) -> Result<usize, AuthError> {
        let guard = self.entries.lock().map_err(|_| AuthError::LockPoisoned)?;
        Ok(guard.len())
    }
}

impl fmt::Debug for MemoryKeychainBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.lock().map(|g| g.len()).unwrap_or(0);
        write!(f, "MemoryKeychainBackend(entries={count}, values={REDACTED})")
    }
}

impl KeychainBackend for MemoryKeychainBackend {
    fn store_credential(
        &self,
        key_ref: &KeychainRef,
        blob: &CredentialBlob,
    ) -> Result<(), AuthError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let mut guard = self.entries.lock().map_err(|_| AuthError::LockPoisoned)?;
        guard.insert(
            (validated.service, validated.account),
            blob.as_bytes().to_vec(),
        );
        Ok(())
    }

    fn load_credential(&self, key_ref: &KeychainRef) -> Result<Option<CredentialBlob>, AuthError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let guard = self.entries.lock().map_err(|_| AuthError::LockPoisoned)?;
        let Some(bytes) = guard.get(&(validated.service, validated.account)) else {
            return Ok(None);
        };
        let utf8 = std::str::from_utf8(bytes)
            .map_err(|_| AuthError::InvalidParams("stored bytes are not valid UTF-8".to_owned()))?;
        Ok(Some(CredentialBlob::from_utf8(utf8.to_owned())?))
    }

    fn delete_credential(&self, key_ref: &KeychainRef) -> Result<bool, AuthError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let mut guard = self.entries.lock().map_err(|_| AuthError::LockPoisoned)?;
        if let Some(mut removed) = guard.remove(&(validated.service, validated.account)) {
            zeroize_bytes(&mut removed);
            return Ok(true);
        }
        Ok(false)
    }

    fn has_credential(&self, key_ref: &KeychainRef) -> Result<bool, AuthError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let guard = self.entries.lock().map_err(|_| AuthError::LockPoisoned)?;
        Ok(guard.contains_key(&(validated.service, validated.account)))
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

fn zeroize_bytes(bytes: &mut Vec<u8>) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, uniquely borrowed `&mut u8` inside `bytes`.
        unsafe {
            std::ptr::write_volatile(b, 0u8);
        }
    }
    compiler_fence(Ordering::SeqCst);
    bytes.clear();
}

fn zeroize_string(s: &mut String) {
    // SAFETY: writing `0u8` bytes produces valid UTF-8 (ASCII NULs) before `clear()`.
    let bytes = unsafe { s.as_bytes_mut() };
    for b in bytes {
        // SAFETY: `b` is a valid, uniquely borrowed `&mut u8` inside `s`.
        unsafe {
            std::ptr::write_volatile(b, 0u8);
        }
    }
    compiler_fence(Ordering::SeqCst);
    s.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keychain_ref_rejects_shell_or_traversal_segments() -> Result<(), AuthError> {
        let valid = KeychainRef::for_profile("box-prod-1", AuthProvider::Aws, "prod")?;
        assert_eq!(valid.to_uri(), "keychain://dev.owo.authd.box-prod-1.aws/prod");
        assert_eq!(KeychainRef::parse_uri(&valid.to_uri())?, valid);

        assert!(KeychainRef::new("svc with space".to_owned(), "acct".to_owned()).is_err());
        assert!(KeychainRef::new("svc\ninject".to_owned(), "acct".to_owned()).is_err());
        assert!(KeychainRef::new("svc..bad".to_owned(), "acct".to_owned()).is_err());
        assert!(MacOsKeychainBackend::with_keychain_path("bad\"quote").is_err());
        Ok(())
    }

    #[test]
    fn macos_stdin_command_uses_hex_and_never_embeds_raw_text() -> Result<(), AuthError> {
        let backend = MacOsKeychainBackend::new();
        let key_ref = KeychainRef::for_profile("local", AuthProvider::Gh, "work")?;
        let raw_sample = "SampleValue42";
        let hex = encode_hex(raw_sample.as_bytes());
        let cmd = backend.build_add_stdin_command(&key_ref, &hex);
        assert!(cmd.starts_with("add-generic-password -U -s dev.owo.authd.local.gh -a work -X "));
        assert!(!cmd.contains(raw_sample));
        Ok(())
    }
}
