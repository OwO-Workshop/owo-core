//! `owo-authd` — Fleet-wide local authentication metadata daemon (Zone B1 zero-network,
//! Keychain-only secret boundary, 3-tier switching, `host_id` scoping, Agent Handoff flow,
//! and Functional State Ownership via `owod`).

pub mod daemon;
pub mod error;
pub mod handoff;
pub mod keychain;
pub mod model;
pub mod secret_guard;
pub mod service;
pub mod store;

/// Embedded `owo-component.json` manifest for schema self-validation.
pub const COMPONENT_MANIFEST_JSON: &str = include_str!("../owo-component.json");

pub use daemon::AuthDaemon;
pub use error::AuthError;
pub use handoff::{HandoffPlanInput, render_handoff_markdown};
pub use keychain::{CredentialBlob, KeychainBackend, KeychainRef, MacOsKeychainBackend, MemoryKeychainBackend};
pub use model::{
    ALL_PROVIDERS, AUTH_SERVICE_ID, AuthConfig, AuthProvider, HandoffRecord, HandoffStatus,
    ProfileRecord, ProfileStatus, SessionRecord, SwitchResult, SwitchStatus, SwitchTier,
    TunnelRecord, TunnelState, switch_tier_for_provider, validate_concrete_host_id,
    validate_query_host_id, validate_slug,
};
pub use secret_guard::{is_safe_keychain_segment, reject_raw_credentials, validate_keychain_uri};
pub use service::{
    AuthListResult, AuthService, ProfileView, ReconnectCompleteRequest, ReconnectFailRequest,
    SwitchConfirmRequest, SwitchRequest, auth_ability_manifest, validate_component_manifest,
};
pub use store::{
    AUTHD_DB_FILENAME, AUTHD_DB_SCHEMA_VERSION, AuthStore, DB_VERSIONS_FILENAME, DbVersionRecord,
    Migration, MigrationOutcome, UpsertProfileInput, apply_migrations, authd_db_migrations,
    default_authd_db_path, lkg_path, pre_migration_backup_path, read_sqlite_header_user_version,
};
