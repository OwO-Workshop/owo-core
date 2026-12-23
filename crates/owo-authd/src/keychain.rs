//! Re-exports the canonical feature-gated Keychain boundary from [`owo_ctl::keychain`]
//! (`KeychainBackend`, zeroizing [`CredentialBlob`], [`MacOsKeychainBackend`], and
//! [`MemoryKeychainBackend`]) while keeping the `owo-authd` [`for_profile`] helper intact.

pub use owo_ctl::keychain::*;

use crate::error::AuthError;
use crate::model::{validate_concrete_host_id, validate_slug, AuthProvider};

/// Constructs a canonical `owo-authd` [`KeychainRef`] scoped by `(host_id, provider, profile)`.
pub fn for_profile(
    host_id: &str,
    provider: AuthProvider,
    profile: &str,
) -> Result<KeychainRef, AuthError> {
    let host = validate_concrete_host_id(Some(host_id))?;
    validate_slug("profile", profile)?;
    Ok(KeychainRef::for_profile(&host, provider, profile)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_ctl::REDACTED;

    #[test]
    fn reexported_keychain_and_for_profile_helper_preserve_invariants() -> Result<(), AuthError> {
        let via_helper = for_profile("box-prod-1", AuthProvider::Aws, "prod")?;
        let via_method = KeychainRef::for_profile("box-prod-1", AuthProvider::Aws, "prod")?;
        assert_eq!(via_helper, via_method);
        assert_eq!(
            via_helper.to_uri(),
            "keychain://dev.owo.authd.box-prod-1.aws/prod"
        );
        assert_eq!(KeychainRef::parse_uri(&via_helper.to_uri())?, via_helper);

        let raw_sample = "SampleSecretValue42";
        let blob = CredentialBlob::from_utf8(raw_sample)?;
        let attrs = MacOsKeychainBackend::item_attributes(&via_helper, true)?;
        assert_eq!(attrs.class, SEC_CLASS_GENERIC_PASSWORD);
        assert_eq!(
            attrs.accessible,
            SEC_ATTR_ACCESSIBLE_WHEN_UNLOCKED_THIS_DEVICE_ONLY
        );
        assert!(!attrs.synchronizable);
        assert!(!format!("{blob:?}").contains(raw_sample));
        assert!(format!("{blob:?}").contains(REDACTED));

        let kc = MemoryKeychainBackend::new();
        kc.store_credential(&via_helper, &blob)?;
        assert_eq!(kc.entry_count()?, 1);
        assert!(kc.delete_credential(&via_helper)?);
        assert_eq!(kc.entry_count()?, 0);
        Ok(())
    }
}
