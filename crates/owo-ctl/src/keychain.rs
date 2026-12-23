//! Feature-gated (`feature = "keychain"`) Keychain-only secret boundary: [`KeychainBackend`]
//! trait, zeroizing [`CredentialBlob`], direct macOS `Security.framework` adapter enforcing
//! `kSecAttrAccessibleWhenUnlockedThisDeviceOnly` and `kSecAttrSynchronizable = false`, and
//! injectable [`MemoryKeychainBackend`].
//!
//! Security invariants:
//! - Zero `rusqlite` or HTTP/network dependencies; `owod` keeps `keychain` disabled so the hub
//!   stays strictly zero-Keychain.
//! - [`CredentialBlob`] never implements `Display` or `Serialize`, redacts `Debug`, and
//!   volatile-zeroizes its heap buffer on drop.
//! - [`MacOsKeychainBackend`] calls `Security.framework` (`SecItemAdd`, `SecItemUpdate`,
//!   `SecItemCopyMatching`, `SecItemDelete`) directly in-process — zero `/usr/bin/security`
//!   subprocesses, zero `argv` leaks, zero iCloud sync, and device-only unlocked accessibility.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{Ordering, compiler_fence};

use serde_json::Value;

use crate::error::{CtlError, ErrorCode};
use crate::logging::{REDACTED, contains_raw_secret};
use crate::model::{RESERVED_HOST_ALL, validate_host_id, validate_secret_config_write};

/// Canonical Security.framework item class for generic password credentials.
pub const SEC_CLASS_GENERIC_PASSWORD: &str = "kSecClassGenericPassword";

/// Canonical Security.framework accessibility attribute enforced for every OwO Keychain item.
pub const SEC_ATTR_ACCESSIBLE_WHEN_UNLOCKED_THIS_DEVICE_ONLY: &str =
    "kSecAttrAccessibleWhenUnlockedThisDeviceOnly";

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

/// Case-insensitive raw credential prefix markers forbidden in Keychain refs and metadata.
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

/// Case-sensitive raw credential prefix markers (AWS access/STS keys, Google API keys, JWTs).
const FORBIDDEN_CS_PREFIXES: &[&str] = &["AKIA", "ASIA", "AIza", "eyJ"];

/// Returns `true` when `text` contains recognized raw credential material across all OwO
/// secret classes (`ghp_`/`gho_`/`ghu_`/`ghs_`/`ghr_`, `github_pat_`, `sk-*`, `xai-`,
/// `tskey-`, PEM blocks, `Bearer`/`Basic` auth headers, AWS `AKIA`/`ASIA`, `AIza`, JWTs,
/// and `owo_ctl::logging::contains_raw_secret`).
#[must_use]
pub fn contains_raw_credential(text: &str) -> bool {
    if contains_raw_secret(text) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    for marker in FORBIDDEN_CI_PREFIXES {
        if contains_ci_marker(&lower, marker) {
            return true;
        }
    }
    if contains_auth_header_scheme(&lower, "bearer")
        || contains_auth_header_scheme(&lower, "basic")
    {
        return true;
    }
    for marker in FORBIDDEN_CS_PREFIXES {
        if contains_cs_marker(text, marker) {
            return true;
        }
    }
    false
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

fn validate_keychain_slug(field: &str, value: &str) -> Result<(), CtlError> {
    if contains_raw_credential(value) {
        return Err(CtlError::stream(
            ErrorCode::SecretRejected,
            format!("raw credential material is forbidden in '{field}'"),
        ));
    }
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(CtlError::InvalidParams(format!(
            "{field} length must be 1..=64 bytes"
        )));
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(CtlError::InvalidParams(format!(
            "{field} must start with an ASCII letter or digit"
        )));
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b':'))
    {
        return Err(CtlError::InvalidParams(format!(
            "{field} contains forbidden characters"
        )));
    }
    Ok(())
}

fn validate_keychain_uri(uri: &str) -> Result<(&str, &str), CtlError> {
    if uri.bytes().any(|b| b == 0) {
        return Err(CtlError::InvalidParams(
            "keychain_ref must not contain NUL bytes".to_owned(),
        ));
    }
    if contains_raw_credential(uri) {
        return Err(CtlError::stream(
            ErrorCode::SecretRejected,
            "raw credential material is forbidden in keychain_ref",
        ));
    }
    let Some(rest) = uri.strip_prefix("keychain://") else {
        return Err(CtlError::stream(
            ErrorCode::SecretRejected,
            "keychain reference must use 'keychain://<service>/<account>' format",
        ));
    };
    let mut parts = rest.split('/');
    let (Some(svc), Some(acct), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(CtlError::stream(
            ErrorCode::SecretRejected,
            "keychain reference must contain exactly '<service>/<account>'",
        ));
    };
    if !is_safe_keychain_segment(svc) || !is_safe_keychain_segment(acct) {
        return Err(CtlError::stream(
            ErrorCode::SecretRejected,
            "keychain service/account segment contains invalid characters",
        ));
    }
    validate_secret_config_write(true, &Value::String(uri.to_owned()))?;
    Ok((svc, acct))
}

/// Pure metadata-only descriptor of the macOS Keychain item attribute dictionary constructed by
/// [`MacOsKeychainBackend`] (never holds raw credential bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeychainItemAttributes {
    pub class: &'static str,
    pub service: String,
    pub account: String,
    pub accessible: &'static str,
    pub synchronizable: bool,
    pub has_value_data: bool,
}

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
        provider: impl AsRef<str>,
        profile: &str,
    ) -> Result<Self, CtlError> {
        if host_id == RESERVED_HOST_ALL {
            return Err(CtlError::InvalidParams(
                "host_id 'all' is forbidden for single-host Keychain references; specify a concrete host_id"
                    .to_owned(),
            ));
        }
        validate_host_id(host_id, true)?;
        let provider_slug = provider.as_ref();
        validate_keychain_slug("provider", provider_slug)?;
        validate_keychain_slug("profile", profile)?;
        let service = format!("dev.owo.authd.{host_id}.{provider_slug}");
        let account = profile.to_owned();
        Self::new(service, account)
    }

    /// Constructs and validates an explicit [`KeychainRef`].
    pub fn new(service: String, account: String) -> Result<Self, CtlError> {
        if contains_raw_credential(&service) || contains_raw_credential(&account) {
            return Err(CtlError::stream(
                ErrorCode::SecretRejected,
                "raw credential material is forbidden in keychain_ref",
            ));
        }
        if !is_safe_keychain_segment(&service) {
            return Err(CtlError::InvalidParams(
                "invalid keychain service segment".to_owned(),
            ));
        }
        if !is_safe_keychain_segment(&account) {
            return Err(CtlError::InvalidParams(
                "invalid keychain account segment".to_owned(),
            ));
        }
        let candidate = Self { service, account };
        let _ = validate_keychain_uri(&candidate.to_uri())?;
        Ok(candidate)
    }

    /// Parses a persisted `keychain://<service>/<account>` URI back into a [`KeychainRef`].
    pub fn parse_uri(uri: &str) -> Result<Self, CtlError> {
        let (svc, acct) = validate_keychain_uri(uri)?;
        Ok(Self {
            service: svc.to_owned(),
            account: acct.to_owned(),
        })
    }

    /// Formats this reference as the metadata-safe URI stored in metadata databases.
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
    pub fn from_utf8(raw: impl Into<String>) -> Result<Self, CtlError> {
        let mut owned = raw.into();
        if owned.is_empty() {
            return Err(CtlError::InvalidParams(
                "credential payload must not be empty".to_owned(),
            ));
        }
        if owned.as_bytes().contains(&0) {
            zeroize_string(&mut owned);
            return Err(CtlError::InvalidParams(
                "credential payload must not contain NUL bytes".to_owned(),
            ));
        }
        Ok(Self {
            bytes: owned.into_bytes(),
        })
    }

    /// Clones this credential into a fresh zeroizing [`CredentialBlob`].
    #[must_use]
    pub fn duplicate(&self) -> Self {
        Self {
            bytes: self.bytes.clone(),
        }
    }

    /// Returns the raw byte slice strictly for Keychain I/O or direct child env-var injection.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the UTF-8 representation strictly for direct child env-var injection.
    pub fn as_str(&self) -> Result<&str, CtlError> {
        std::str::from_utf8(&self.bytes)
            .map_err(|_| CtlError::InvalidParams("credential bytes are not valid UTF-8".to_owned()))
    }
}

impl fmt::Debug for CredentialBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CredentialBlob({REDACTED}, len={})", self.bytes.len())
    }
}

impl Drop for CredentialBlob {
    fn drop(&mut self) {
        zeroize_slice(&mut self.bytes);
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
    ) -> Result<(), CtlError>;

    /// Loads a credential strictly for in-memory child process env injection.
    fn load_credential(&self, key_ref: &KeychainRef) -> Result<Option<CredentialBlob>, CtlError>;

    /// Deletes a credential from the Keychain backend, returning `true` if one existed.
    fn delete_credential(&self, key_ref: &KeychainRef) -> Result<bool, CtlError>;

    /// Checks existence without reading credential bytes when supported.
    fn has_credential(&self, key_ref: &KeychainRef) -> Result<bool, CtlError>;
}

/// Real macOS Keychain backend backed directly by `Security.framework` and `CoreFoundation`.
///
/// Enforces `kSecClass = kSecClassGenericPassword`,
/// `kSecAttrAccessible = kSecAttrAccessibleWhenUnlockedThisDeviceOnly`, and
/// `kSecAttrSynchronizable = kCFBooleanFalse` (zero iCloud sync, zero `/usr/bin/security`
/// subprocesses, zero raw credentials in `argv`, temp files, or error messages).
#[derive(Debug, Default, Clone, Copy)]
pub struct MacOsKeychainBackend;

impl MacOsKeychainBackend {
    /// Uses the current user's default macOS login Keychain via `Security.framework`.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Builds a validated, metadata-only descriptor of the Keychain item attribute dictionary
    /// without mutating the host Keychain or embedding raw credential bytes.
    pub fn item_attributes(
        key_ref: &KeychainRef,
        has_value_data: bool,
    ) -> Result<KeychainItemAttributes, CtlError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        Ok(KeychainItemAttributes {
            class: SEC_CLASS_GENERIC_PASSWORD,
            service: validated.service,
            account: validated.account,
            accessible: SEC_ATTR_ACCESSIBLE_WHEN_UNLOCKED_THIS_DEVICE_ONLY,
            synchronizable: false,
            has_value_data,
        })
    }
}

#[cfg(target_os = "macos")]
mod macos_sec_ffi {
    use std::ffi::c_void;
    use std::ptr;

    use crate::error::CtlError;
    use crate::keychain::{CredentialBlob, KeychainItemAttributes, zeroize_slice};

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const ERR_SEC_SUCCESS: i32 = 0;
    const ERR_SEC_DUPLICATE_ITEM: i32 = -25299;
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

    #[repr(C)]
    struct CfDictionaryCallBacksOpaque {
        _private: [u8; 0],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: *const c_void;
        static kCFBooleanFalse: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: CfDictionaryCallBacksOpaque;
        static kCFTypeDictionaryValueCallBacks: CfDictionaryCallBacksOpaque;

        fn CFRelease(cf: *const c_void);
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFDataCreate(
            allocator: *const c_void,
            bytes: *const u8,
            length: isize,
        ) -> *const c_void;
        fn CFDataGetTypeID() -> usize;
        fn CFDataGetLength(the_data: *const c_void) -> isize;
        fn CFDataGetBytePtr(the_data: *const c_void) -> *const u8;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const CfDictionaryCallBacksOpaque,
            value_callbacks: *const CfDictionaryCallBacksOpaque,
        ) -> *const c_void;
        #[cfg(test)]
        fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
        #[cfg(test)]
        fn CFEqual(cf1: *const c_void, cf2: *const c_void) -> u8;
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecClass: *const c_void;
        static kSecClassGenericPassword: *const c_void;
        static kSecAttrService: *const c_void;
        static kSecAttrAccount: *const c_void;
        static kSecAttrAccessible: *const c_void;
        static kSecAttrAccessibleWhenUnlockedThisDeviceOnly: *const c_void;
        static kSecAttrSynchronizable: *const c_void;
        static kSecValueData: *const c_void;
        static kSecReturnData: *const c_void;
        static kSecMatchLimit: *const c_void;
        static kSecMatchLimitOne: *const c_void;

        fn SecItemAdd(attributes: *const c_void, result: *mut *const c_void) -> i32;
        fn SecItemUpdate(query: *const c_void, attributes_to_update: *const c_void) -> i32;
        fn SecItemCopyMatching(query: *const c_void, result: *mut *const c_void) -> i32;
        fn SecItemDelete(query: *const c_void) -> i32;
    }

    /// RAII guard for an owned CoreFoundation object (`CFRelease` on drop).
    pub(super) struct CfOwned(*const c_void);

    impl CfOwned {
        fn new(ptr: *const c_void, context: &str) -> Result<Self, CtlError> {
            if ptr.is_null() {
                return Err(CtlError::Keychain {
                    context: context.to_owned(),
                    details: "CoreFoundation allocation returned null".to_owned(),
                });
            }
            Ok(Self(ptr))
        }

        pub(super) const fn as_ptr(&self) -> *const c_void {
            self.0
        }
    }

    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was created or copied by CoreFoundation/Security and owned by `Self`.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_string(text: &str, context: &str) -> Result<CfOwned, CtlError> {
        let len = isize::try_from(text.len()).map_err(|_| CtlError::Keychain {
            context: context.to_owned(),
            details: "string length overflow".to_owned(),
        })?;
        // SAFETY: `text.as_ptr()` is valid for `len` UTF-8 bytes; null allocator selects default.
        let ptr = unsafe {
            CFStringCreateWithBytes(
                ptr::null(),
                text.as_ptr(),
                len,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        CfOwned::new(ptr, context)
    }

    fn cf_data(bytes: &[u8], context: &str) -> Result<CfOwned, CtlError> {
        let len = isize::try_from(bytes.len()).map_err(|_| CtlError::Keychain {
            context: context.to_owned(),
            details: "data length overflow".to_owned(),
        })?;
        // SAFETY: `bytes.as_ptr()` is valid for `len` bytes; `CFDataCreate` copies into CF memory.
        let ptr = unsafe { CFDataCreate(ptr::null(), bytes.as_ptr(), len) };
        CfOwned::new(ptr, context)
    }

    fn cf_dictionary(
        keys: &[*const c_void],
        values: &[*const c_void],
        context: &str,
    ) -> Result<CfOwned, CtlError> {
        if keys.len() != values.len() {
            return Err(CtlError::Keychain {
                context: context.to_owned(),
                details: "CFDictionary key/value length mismatch".to_owned(),
            });
        }
        let len = isize::try_from(keys.len()).map_err(|_| CtlError::Keychain {
            context: context.to_owned(),
            details: "CFDictionary length overflow".to_owned(),
        })?;
        // SAFETY: `keys` and `values` have identical length `len` and hold valid CFType pointers.
        let ptr = unsafe {
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                len,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        };
        CfOwned::new(ptr, context)
    }

    /// Constructs the `CFDictionary` passed to `SecItemAdd` with
    /// `kSecAttrAccessibleWhenUnlockedThisDeviceOnly` and `kSecAttrSynchronizable = kCFBooleanFalse`.
    pub(super) fn build_add_cf_dictionary(
        attrs: &KeychainItemAttributes,
        blob: &CredentialBlob,
    ) -> Result<CfOwned, CtlError> {
        if attrs.synchronizable {
            return Err(CtlError::Keychain {
                context: "build_add_cf_dictionary".to_owned(),
                details: "synchronizable Keychain items are forbidden".to_owned(),
            });
        }
        let service = cf_string(&attrs.service, "build_add_cf_dictionary")?;
        let account = cf_string(&attrs.account, "build_add_cf_dictionary")?;
        let value_data = cf_data(blob.as_bytes(), "build_add_cf_dictionary")?;
        // SAFETY: static `kSec*` and `kCFBoolean*` symbols are valid immutable CFType pointers.
        let (keys, values) = unsafe {
            (
                [
                    kSecClass,
                    kSecAttrService,
                    kSecAttrAccount,
                    kSecAttrAccessible,
                    kSecAttrSynchronizable,
                    kSecValueData,
                ],
                [
                    kSecClassGenericPassword,
                    service.as_ptr(),
                    account.as_ptr(),
                    kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
                    kCFBooleanFalse,
                    value_data.as_ptr(),
                ],
            )
        };
        cf_dictionary(&keys, &values, "build_add_cf_dictionary")
    }

    fn build_base_query(
        attrs: &KeychainItemAttributes,
        context: &str,
    ) -> Result<CfOwned, CtlError> {
        if attrs.synchronizable {
            return Err(CtlError::Keychain {
                context: context.to_owned(),
                details: "synchronizable Keychain items are forbidden".to_owned(),
            });
        }
        let service = cf_string(&attrs.service, context)?;
        let account = cf_string(&attrs.account, context)?;
        // SAFETY: static `kSec*` and `kCFBoolean*` symbols are valid immutable CFType pointers.
        let (keys, values) = unsafe {
            (
                [
                    kSecClass,
                    kSecAttrService,
                    kSecAttrAccount,
                    kSecAttrSynchronizable,
                ],
                [
                    kSecClassGenericPassword,
                    service.as_ptr(),
                    account.as_ptr(),
                    kCFBooleanFalse,
                ],
            )
        };
        cf_dictionary(&keys, &values, context)
    }

    fn build_update_attributes(blob: &CredentialBlob) -> Result<CfOwned, CtlError> {
        let value_data = cf_data(blob.as_bytes(), "store_credential")?;
        // SAFETY: static `kSec*` symbols are valid immutable CFType pointers.
        let (keys, values) = unsafe {
            (
                [kSecAttrAccessible, kSecValueData],
                [
                    kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
                    value_data.as_ptr(),
                ],
            )
        };
        cf_dictionary(&keys, &values, "store_credential")
    }

    fn build_match_query(
        attrs: &KeychainItemAttributes,
        return_data: bool,
        context: &str,
    ) -> Result<CfOwned, CtlError> {
        if attrs.synchronizable {
            return Err(CtlError::Keychain {
                context: context.to_owned(),
                details: "synchronizable Keychain items are forbidden".to_owned(),
            });
        }
        let service = cf_string(&attrs.service, context)?;
        let account = cf_string(&attrs.account, context)?;
        // SAFETY: static `kSec*` and `kCFBoolean*` symbols are valid immutable CFType pointers.
        let (keys, values) = unsafe {
            let ret_val = if return_data {
                kCFBooleanTrue
            } else {
                kCFBooleanFalse
            };
            (
                [
                    kSecClass,
                    kSecAttrService,
                    kSecAttrAccount,
                    kSecAttrSynchronizable,
                    kSecReturnData,
                    kSecMatchLimit,
                ],
                [
                    kSecClassGenericPassword,
                    service.as_ptr(),
                    account.as_ptr(),
                    kCFBooleanFalse,
                    ret_val,
                    kSecMatchLimitOne,
                ],
            )
        };
        cf_dictionary(&keys, &values, context)
    }

    pub(super) fn store_credential(
        attrs: &KeychainItemAttributes,
        blob: &CredentialBlob,
    ) -> Result<(), CtlError> {
        let add_dict = build_add_cf_dictionary(attrs, blob)?;
        // SAFETY: `add_dict` is a valid CFDictionary; null result ignores returned item ref.
        let status = unsafe { SecItemAdd(add_dict.as_ptr(), ptr::null_mut()) };
        if status == ERR_SEC_SUCCESS {
            return Ok(());
        }
        if status == ERR_SEC_DUPLICATE_ITEM {
            let query = build_base_query(attrs, "store_credential")?;
            let update = build_update_attributes(blob)?;
            // SAFETY: `query` and `update` are valid CFDictionary objects.
            let upd_status = unsafe { SecItemUpdate(query.as_ptr(), update.as_ptr()) };
            if upd_status == ERR_SEC_SUCCESS {
                return Ok(());
            }
            return Err(CtlError::Keychain {
                context: "store_credential".to_owned(),
                details: format!("SecItemUpdate failed with OSStatus {upd_status}"),
            });
        }
        Err(CtlError::Keychain {
            context: "store_credential".to_owned(),
            details: format!("SecItemAdd failed with OSStatus {status}"),
        })
    }

    pub(super) fn load_credential(
        attrs: &KeychainItemAttributes,
    ) -> Result<Option<CredentialBlob>, CtlError> {
        let query = build_match_query(attrs, true, "load_credential")?;
        let mut out_ptr: *const c_void = ptr::null();
        // SAFETY: `query` is a valid CFDictionary; `out_ptr` receives an owned CFType on success.
        let status = unsafe { SecItemCopyMatching(query.as_ptr(), &raw mut out_ptr) };
        if status == ERR_SEC_ITEM_NOT_FOUND {
            return Ok(None);
        }
        if status != ERR_SEC_SUCCESS {
            return Err(CtlError::Keychain {
                context: "load_credential".to_owned(),
                details: format!("SecItemCopyMatching failed with OSStatus {status}"),
            });
        }
        let owned = CfOwned::new(out_ptr, "load_credential")?;
        // SAFETY: `owned` is a valid CFType; verify type ID before calling `CFDataGet*`.
        let is_cf_data = unsafe { CFGetTypeID(owned.as_ptr()) == CFDataGetTypeID() };
        if !is_cf_data {
            return Err(CtlError::Keychain {
                context: "load_credential".to_owned(),
                details: "keychain item result was not CFData".to_owned(),
            });
        }
        // SAFETY: verified `owned` is a CFDataRef.
        let raw_len = unsafe { CFDataGetLength(owned.as_ptr()) };
        if raw_len <= 0 {
            return Ok(None);
        }
        let len = usize::try_from(raw_len).map_err(|_| CtlError::Keychain {
            context: "load_credential".to_owned(),
            details: "negative CFData length".to_owned(),
        })?;
        // SAFETY: `raw_len > 0` guarantees `CFDataGetBytePtr` returns a valid pointer to `len` bytes.
        let bytes_ptr = unsafe { CFDataGetBytePtr(owned.as_ptr()) };
        if bytes_ptr.is_null() {
            return Ok(None);
        }
        // SAFETY: `bytes_ptr` is valid for `len` bytes while `owned` is alive.
        let copied = unsafe { std::slice::from_raw_parts(bytes_ptr, len) }.to_vec();
        let text = match String::from_utf8(copied) {
            Ok(s) => s,
            Err(err) => {
                let mut raw = err.into_bytes();
                zeroize_slice(&mut raw);
                return Err(CtlError::Keychain {
                    context: "load_credential".to_owned(),
                    details: "keychain returned non-UTF-8 bytes".to_owned(),
                });
            }
        };
        Ok(Some(CredentialBlob::from_utf8(text)?))
    }

    pub(super) fn delete_credential(attrs: &KeychainItemAttributes) -> Result<bool, CtlError> {
        let query = build_base_query(attrs, "delete_credential")?;
        // SAFETY: `query` is a valid CFDictionary.
        let status = unsafe { SecItemDelete(query.as_ptr()) };
        if status == ERR_SEC_ITEM_NOT_FOUND {
            return Ok(false);
        }
        if status == ERR_SEC_SUCCESS {
            return Ok(true);
        }
        Err(CtlError::Keychain {
            context: "delete_credential".to_owned(),
            details: format!("SecItemDelete failed with OSStatus {status}"),
        })
    }

    pub(super) fn has_credential(attrs: &KeychainItemAttributes) -> Result<bool, CtlError> {
        let query = build_match_query(attrs, false, "has_credential")?;
        // SAFETY: `query` is a valid CFDictionary; null result checks existence without copying data.
        let status = unsafe { SecItemCopyMatching(query.as_ptr(), ptr::null_mut()) };
        if status == ERR_SEC_ITEM_NOT_FOUND {
            return Ok(false);
        }
        if status == ERR_SEC_SUCCESS {
            return Ok(true);
        }
        Err(CtlError::Keychain {
            context: "has_credential".to_owned(),
            details: format!("SecItemCopyMatching(exists) failed with OSStatus {status}"),
        })
    }

    #[cfg(test)]
    pub(super) fn verify_add_dictionary_invariants(
        attrs: &KeychainItemAttributes,
        blob: &CredentialBlob,
    ) -> Result<(), CtlError> {
        let dict = build_add_cf_dictionary(attrs, blob)?;
        let expected_svc = cf_string(&attrs.service, "verify")?;
        let expected_acct = cf_string(&attrs.account, "verify")?;
        let expected_data = cf_data(blob.as_bytes(), "verify")?;

        // SAFETY: `dict` is a valid CFDictionary built by `build_add_cf_dictionary` and all
        // `kSec*`/`kCFBoolean*` constants are valid immutable CFType pointers.
        unsafe {
            let class_val = CFDictionaryGetValue(dict.as_ptr(), kSecClass);
            assert!(!class_val.is_null());
            assert_ne!(CFEqual(class_val, kSecClassGenericPassword), 0);

            let accessible_val = CFDictionaryGetValue(dict.as_ptr(), kSecAttrAccessible);
            assert!(!accessible_val.is_null());
            assert_ne!(
                CFEqual(accessible_val, kSecAttrAccessibleWhenUnlockedThisDeviceOnly),
                0
            );

            let sync_val = CFDictionaryGetValue(dict.as_ptr(), kSecAttrSynchronizable);
            assert!(!sync_val.is_null());
            assert_ne!(CFEqual(sync_val, kCFBooleanFalse), 0);

            let svc_val = CFDictionaryGetValue(dict.as_ptr(), kSecAttrService);
            assert!(!svc_val.is_null());
            assert_ne!(CFEqual(svc_val, expected_svc.as_ptr()), 0);

            let acct_val = CFDictionaryGetValue(dict.as_ptr(), kSecAttrAccount);
            assert!(!acct_val.is_null());
            assert_ne!(CFEqual(acct_val, expected_acct.as_ptr()), 0);

            let data_val = CFDictionaryGetValue(dict.as_ptr(), kSecValueData);
            assert!(!data_val.is_null());
            assert_ne!(CFEqual(data_val, expected_data.as_ptr()), 0);
        }
        Ok(())
    }
}

impl KeychainBackend for MacOsKeychainBackend {
    fn store_credential(
        &self,
        key_ref: &KeychainRef,
        blob: &CredentialBlob,
    ) -> Result<(), CtlError> {
        let attrs = Self::item_attributes(key_ref, true)?;
        #[cfg(target_os = "macos")]
        {
            macos_sec_ffi::store_credential(&attrs, blob)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (attrs, blob);
            Err(CtlError::Keychain {
                context: "store_credential".to_owned(),
                details: "macOS Keychain backend requires macOS".to_owned(),
            })
        }
    }

    fn load_credential(&self, key_ref: &KeychainRef) -> Result<Option<CredentialBlob>, CtlError> {
        let attrs = Self::item_attributes(key_ref, false)?;
        #[cfg(target_os = "macos")]
        {
            macos_sec_ffi::load_credential(&attrs)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = attrs;
            Err(CtlError::Keychain {
                context: "load_credential".to_owned(),
                details: "macOS Keychain backend requires macOS".to_owned(),
            })
        }
    }

    fn delete_credential(&self, key_ref: &KeychainRef) -> Result<bool, CtlError> {
        let attrs = Self::item_attributes(key_ref, false)?;
        #[cfg(target_os = "macos")]
        {
            macos_sec_ffi::delete_credential(&attrs)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = attrs;
            Err(CtlError::Keychain {
                context: "delete_credential".to_owned(),
                details: "macOS Keychain backend requires macOS".to_owned(),
            })
        }
    }

    fn has_credential(&self, key_ref: &KeychainRef) -> Result<bool, CtlError> {
        let attrs = Self::item_attributes(key_ref, false)?;
        #[cfg(target_os = "macos")]
        {
            macos_sec_ffi::has_credential(&attrs)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = attrs;
            Err(CtlError::Keychain {
                context: "has_credential".to_owned(),
                details: "macOS Keychain backend requires macOS".to_owned(),
            })
        }
    }
}

/// Thread-safe injectable in-memory Keychain backend storing zeroizing [`CredentialBlob`]
/// values so overwrites, deletions, and drops automatically wipe memory.
#[derive(Default)]
pub struct MemoryKeychainBackend {
    entries: Mutex<BTreeMap<(String, String), CredentialBlob>>,
}

impl MemoryKeychainBackend {
    /// Creates an empty in-memory Keychain store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of stored Keychain entries (metadata only; never reveals values).
    pub fn entry_count(&self) -> Result<usize, CtlError> {
        let guard = self.entries.lock().map_err(|_| CtlError::LockPoisoned)?;
        Ok(guard.len())
    }
}

impl fmt::Debug for MemoryKeychainBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.lock().map(|g| g.len()).unwrap_or(0);
        write!(
            f,
            "MemoryKeychainBackend(entries={count}, values={REDACTED})"
        )
    }
}

impl KeychainBackend for MemoryKeychainBackend {
    fn store_credential(
        &self,
        key_ref: &KeychainRef,
        blob: &CredentialBlob,
    ) -> Result<(), CtlError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let mut guard = self.entries.lock().map_err(|_| CtlError::LockPoisoned)?;
        let _replaced_and_zeroized =
            guard.insert((validated.service, validated.account), blob.duplicate());
        Ok(())
    }

    fn load_credential(&self, key_ref: &KeychainRef) -> Result<Option<CredentialBlob>, CtlError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let guard = self.entries.lock().map_err(|_| CtlError::LockPoisoned)?;
        Ok(guard
            .get(&(validated.service, validated.account))
            .map(CredentialBlob::duplicate))
    }

    fn delete_credential(&self, key_ref: &KeychainRef) -> Result<bool, CtlError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let mut guard = self.entries.lock().map_err(|_| CtlError::LockPoisoned)?;
        Ok(guard
            .remove(&(validated.service, validated.account))
            .is_some())
    }

    fn has_credential(&self, key_ref: &KeychainRef) -> Result<bool, CtlError> {
        let validated = KeychainRef::new(key_ref.service.clone(), key_ref.account.clone())?;
        let guard = self.entries.lock().map_err(|_| CtlError::LockPoisoned)?;
        Ok(guard.contains_key(&(validated.service, validated.account)))
    }
}

fn zeroize_slice(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, uniquely borrowed `&mut u8` inside `bytes`.
        unsafe {
            std::ptr::write_volatile(b, 0u8);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

fn zeroize_string(s: &mut String) {
    // SAFETY: writing `0u8` bytes produces valid UTF-8 (ASCII NULs) before `clear()`.
    let bytes = unsafe { s.as_bytes_mut() };
    zeroize_slice(bytes);
    s.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keychain_ref_rejects_shell_leading_dash_or_traversal_segments() -> Result<(), CtlError> {
        let valid = KeychainRef::for_profile("box-prod-1", "aws", "prod")?;
        assert_eq!(
            valid.to_uri(),
            "keychain://dev.owo.authd.box-prod-1.aws/prod"
        );
        assert_eq!(KeychainRef::parse_uri(&valid.to_uri())?, valid);

        assert!(KeychainRef::for_profile("all", "aws", "prod").is_err());
        assert!(KeychainRef::new("svc with space".to_owned(), "acct".to_owned()).is_err());
        assert!(KeychainRef::new("svc\ninject".to_owned(), "acct".to_owned()).is_err());
        assert!(KeychainRef::new("svc..bad".to_owned(), "acct".to_owned()).is_err());
        assert!(KeychainRef::new("-A".to_owned(), "acct".to_owned()).is_err());
        assert!(KeychainRef::new("svc".to_owned(), "-flag".to_owned()).is_err());
        let raw_token = format!("{}{}", ["g", "h", "p", "_"].concat(), "RawSecret1234567890");
        assert!(KeychainRef::parse_uri(&format!("keychain://svc/{raw_token}")).is_err());

        // Full raw-secret corpus parity (Grok xai-, GitHub ghu_/ghs_/ghr_, AWS STS ASIA,
        // uppercase prefixes, and whitespace-containing auth headers never echoed in errors).
        let xai_tok = format!("{}{}", ["x", "a", "i", "-"].concat(), "GrokSecret123456");
        let ghu_tok = format!("{}{}", ["g", "h", "u", "_"].concat(), "UserSecret123456");
        let ghs_tok = format!("{}{}", ["g", "h", "s", "_"].concat(), "ServerSecret1234");
        let ghr_tok = format!("{}{}", ["g", "h", "r", "_"].concat(), "RefreshSecret123");
        let upper_ghp = format!("{}{}", ["G", "H", "P", "_"].concat(), "UpperSecret12345");
        let asia_tok = format!("{}{}", ["A", "S", "I", "A"].concat(), "IOSFODNN7EXAMPLE");
        for secret in [&xai_tok, &ghu_tok, &ghs_tok, &ghr_tok, &upper_ghp, &asia_tok] {
            let uri_err = KeychainRef::parse_uri(&format!("keychain://svc/{secret}"));
            assert_eq!(
                uri_err.as_ref().err().map(CtlError::error_code),
                Some(ErrorCode::SecretRejected)
            );
            let prof_err = KeychainRef::for_profile("local", "grok", secret);
            assert_eq!(
                prof_err.as_ref().err().map(CtlError::error_code),
                Some(ErrorCode::SecretRejected)
            );
            let new_err = KeychainRef::new("svc".to_owned(), secret.clone());
            assert_eq!(
                new_err.as_ref().err().map(CtlError::error_code),
                Some(ErrorCode::SecretRejected)
            );
            assert!(!new_err.err().map(|e| e.to_string()).unwrap_or_default().contains(secret.as_str()));
        }

        // Whitespace-containing secrets (Bearer / PEM) must fail with SecretRejected and never echo.
        let bearer_tok = format!("{} SecretBearerPayload12345", ["B", "e", "a", "r", "e", "r"].concat());
        let bearer_err = KeychainRef::new("svc".to_owned(), bearer_tok.clone());
        assert_eq!(
            bearer_err.as_ref().err().map(CtlError::error_code),
            Some(ErrorCode::SecretRejected)
        );
        assert!(
            !bearer_err
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default()
                .contains("SecretBearerPayload12345")
        );

        // Benign lowercase `asia*` slugs must not false-positive as AWS STS ASIA keys.
        assert!(KeychainRef::for_profile("local", "aws", "asiapacificprod1").is_ok());
        Ok(())
    }

    #[test]
    fn macos_keychain_attributes_enforce_when_unlocked_this_device_only_and_no_sync()
    -> Result<(), CtlError> {
        let key_ref = KeychainRef::for_profile("local", "gemini", "work")?;
        let raw_sample = "SampleSecretValue42";
        let blob = CredentialBlob::from_utf8(raw_sample)?;

        let attrs = MacOsKeychainBackend::item_attributes(&key_ref, true)?;
        assert_eq!(attrs.class, SEC_CLASS_GENERIC_PASSWORD);
        assert_eq!(attrs.service, "dev.owo.authd.local.gemini");
        assert_eq!(attrs.account, "work");
        assert_eq!(
            attrs.accessible,
            SEC_ATTR_ACCESSIBLE_WHEN_UNLOCKED_THIS_DEVICE_ONLY
        );
        assert!(!attrs.synchronizable);
        assert!(attrs.has_value_data);

        let attrs_dbg = format!("{attrs:?}");
        let blob_dbg = format!("{blob:?}");
        assert!(!attrs_dbg.contains(raw_sample));
        assert!(!blob_dbg.contains(raw_sample));
        assert!(blob_dbg.contains(REDACTED));

        #[cfg(target_os = "macos")]
        {
            macos_sec_ffi::verify_add_dictionary_invariants(&attrs, &blob)?;
        }
        Ok(())
    }

    #[test]
    fn memory_keychain_handles_overwrite_delete_and_zeroization_cleanly() -> Result<(), CtlError> {
        let mut buf = b"SensitiveFixtureBytes0123456789!".to_vec();
        zeroize_slice(&mut buf);
        assert!(buf.iter().all(|&b| b == 0));

        let mut text = "SensitiveStringFixture987654321".to_owned();
        zeroize_string(&mut text);
        assert!(text.is_empty());

        assert!(CredentialBlob::from_utf8("").is_err());
        assert!(CredentialBlob::from_utf8("bad\0nul").is_err());

        let kc = MemoryKeychainBackend::new();
        let key_ref = KeychainRef::for_profile("local", "gh", "work")?;
        let b1 = CredentialBlob::from_utf8("FirstSampleVal123")?;
        let b2 = CredentialBlob::from_utf8("SecondSampleVal456")?;
        kc.store_credential(&key_ref, &b1)?;
        kc.store_credential(&key_ref, &b2)?;
        assert_eq!(kc.entry_count()?, 1);
        assert!(kc.has_credential(&key_ref)?);

        let kc_dbg = format!("{kc:?}");
        assert!(kc_dbg.contains(REDACTED));
        assert!(!kc_dbg.contains("FirstSampleVal123"));
        assert!(!kc_dbg.contains("SecondSampleVal456"));

        let loaded = kc
            .load_credential(&key_ref)?
            .ok_or_else(|| CtlError::InvalidParams("missing entry".to_owned()))?;
        assert_eq!(loaded.as_str()?, "SecondSampleVal456");

        assert!(kc.delete_credential(&key_ref)?);
        assert!(!kc.delete_credential(&key_ref)?);
        assert!(!kc.has_credential(&key_ref)?);
        assert!(kc.load_credential(&key_ref)?.is_none());
        assert_eq!(kc.entry_count()?, 0);
        Ok(())
    }
}
