//! `owo-authd` — Fleet-wide local authentication metadata daemon (Zone B1 zero-network,
//! Keychain-only secret boundary, 3-tier switching, `host_id` scoping, Agent Handoff flow,
//! and Functional State Ownership via `owod`).

pub mod daemon;
pub mod error;
pub mod handoff;
pub mod keychain;
pub mod model;
pub mod permissions;
pub mod probe;
pub mod secret_guard;
pub mod service;
pub mod store;
mod workspace;

/// Embedded `owo-component.json` manifest for schema self-validation.
pub const COMPONENT_MANIFEST_JSON: &str = include_str!("../owo-component.json");

pub use daemon::{AuthDaemon, ProbeSchedule, DEFAULT_PROBE_INTERVAL};
pub use error::AuthError;
pub use handoff::{render_handoff_markdown, HandoffPlanInput};
pub use keychain::{
    CredentialBlob, KeychainBackend, KeychainItemAttributes, KeychainRef, MacOsKeychainBackend,
    MemoryKeychainBackend, SEC_ATTR_ACCESSIBLE_WHEN_UNLOCKED_THIS_DEVICE_ONLY,
    SEC_CLASS_GENERIC_PASSWORD,
};
pub use model::{
    switch_tier_for_provider, validate_concrete_host_id, validate_query_host_id, validate_slug,
    AuthConfig, AuthProvider, HandoffRecord, HandoffStatus, ProfileRecord, ProfileStatus,
    SessionRecord, SwitchResult, SwitchStatus, SwitchTier, TunnelRecord, TunnelState,
    ALL_PROVIDERS, AUTH_SERVICE_ID,
};
pub use permissions::{
    app_display_name, build_permission_guide, discover_owo_app_bundles, evaluate_dr_stability,
    lookup_permission_meta, validate_bundle_id, validate_permission_id, BundleAuditEntry,
    BundleAuditor, BundleSigningInspection, HostPermissionItem, HostPermissionRecord,
    MacOsSecurityAuditor, PermAuditRequest, PermAuditResult, PermGuideRequest, PermGuideResult,
    PermListRequest, PermListResult, PermReportEntry, PermReportRequest, PermReportResult,
    PermissionGuideMeta, TccStatus, CODE_SIGNING_PERMISSION_ID, OWO_APP_BUNDLE_DIRS_ENV,
    PERMISSIONS_REGISTRY_SCHEMA_VERSION, PERMISSION_CATALOG, STATE_KEY_PERMISSIONS_LOCAL,
};
pub use secret_guard::{is_safe_keychain_segment, reject_raw_credentials, validate_keychain_uri};
pub use service::{
    auth_ability_manifest, build_tier1_switch_command, validate_component_manifest, AuthListResult,
    AuthService, HelperProbeRunner, LoginRequest, LoginResult, LogoutRequest, LogoutResult,
    ProbeEntry, ProbeOutcome, ProbeRequest, ProbeResult, ProbeRunner, ProbeTarget, ProfileView,
    ReconnectCompleteRequest, ReconnectFailRequest, SwitchCommandOutput, SwitchConfirmRequest,
    SwitchExecutor, SwitchRequest, SystemSwitchExecutor,
};
pub use workspace::DEFAULT_PROBE_HELPER_TIMEOUT;
pub use store::{
    apply_migrations, authd_db_migrations, default_authd_db_path, lkg_path,
    pre_migration_backup_path, read_sqlite_header_user_version, AuthStore, DbVersionRecord,
    Migration, MigrationOutcome, UpsertProfileInput, AUTHD_DB_FILENAME, AUTHD_DB_SCHEMA_VERSION,
    DB_VERSIONS_FILENAME,
};
