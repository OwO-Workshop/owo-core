//! Comprehensive unit and end-to-end integration tests for `owo-authd`:
//! - Hardened `0600` WAL + `fullfsync=ON` + pre-migration `VACUUM INTO .pre-v<N>.bak` + downgrade refusal
//! - Keychain-only secret boundary (zero raw credential bytes in `authd.db`, `StateTable`, or Markdown)
//! - Configurable `auth.enabled_providers` across all 9 providers (`gh`, `aws`, `tailscale`, `agy`, `gemini`, `claude`, `codex`, `kimi`, `grok`)
//! - 3-tier switching (Tier 1 instant vs Tier 2/3 Agent Handoff Markdown gated by `auth.switch_confirm`)
//! - Strict concrete `host_id` scoping and tunnel `reconnecting` state machine
//! - Live `owod::hub::HubServer` integration (`service.register`, `service.call`, `config.get`, Functional State Ownership `state.publish`/`state.get`)

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use owo_authd::probe::{
    parse_gh_status, probe_provider_with_executor, submit_probe_reports_to_owod, CliProbeExecutor,
    CliProbeOutput, ProbeObservation,
};
use owo_authd::{
    auth_ability_manifest, authd_db_migrations, build_tier1_switch_command, lkg_path,
    pre_migration_backup_path, read_sqlite_header_user_version, reject_raw_credentials,
    switch_tier_for_provider, validate_component_manifest, validate_concrete_host_id,
    validate_keychain_uri, AuthConfig, AuthDaemon, AuthError, AuthProvider, AuthService, AuthStore,
    CredentialBlob, HandoffStatus, HelperProbeRunner, KeychainBackend, KeychainRef, LoginRequest,
    LogoutRequest, MacOsKeychainBackend, MemoryKeychainBackend, Migration, ProbeOutcome,
    ProbeRequest, ProbeRunner, ProbeSchedule, ProbeTarget, ProfileStatus, ProviderId, ProviderKind,
    ReconnectCompleteRequest, ReconnectFailRequest, ResolveRefRequest, SessionRecord,
    SwitchCommandOutput, SwitchConfirmRequest, SwitchExecutor, SwitchRequest, SwitchStatus,
    SwitchTier, TunnelState, UpsertProfileInput, ALL_PROVIDERS, AUTH_SERVICE_ID,
    COMPONENT_MANIFEST_JSON,
};
use owo_ctl::{
    connect_verified, ClientIdentity, CtlClient, ErrorCode, HelloParams, PeerRole,
    StatePublishParams, SummaryState, FEATURE_RPC_CANCEL, MAX_FRAME_BYTES, PROTOCOL_NAME,
    PROTOCOL_VERSION,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let dir = std::env::temp_dir().join(format!("oa-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn synthetic_bearer_fixture(tag: &str) -> String {
    let prefix = ["g", "h", "p", "_"].concat();
    format!("{prefix}FixtureSampleValue{tag}9876543210")
}

fn synthetic_api_fixture(tag: &str) -> String {
    let prefix = ["s", "k", "-", "a", "n", "t", "-"].concat();
    format!("{prefix}FixtureApiSample{tag}1234567890")
}

fn to_map(val: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match val {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

fn make_hello(role: PeerRole, name: &str, service_id: Option<&str>) -> HelloParams {
    HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role,
        client: ClientIdentity {
            instance_id: name.to_owned(),
            version: "2.0.0".to_owned(),
            pid: std::process::id(),
            service_id: service_id.map(str::to_owned),
        },
        capabilities: Vec::new(),
        features: vec![FEATURE_RPC_CANCEL.to_owned()],
        required_features: Vec::new(),
    }
}

fn connect_client(
    sock_path: &Path,
    role: PeerRole,
    name: &str,
    service_id: Option<&str>,
) -> Result<CtlClient<std::os::unix::net::UnixStream>, Box<dyn std::error::Error>> {
    let (stream, peer) = connect_verified(sock_path, Duration::from_secs(2))?;
    let mut client = CtlClient::from_stream(stream, peer);
    let _hello = client.handshake(&make_hello(role, name, service_id))?;
    Ok(client)
}

#[test]
fn provider_catalog_tiers_and_manifest_are_valid() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(ALL_PROVIDERS.len(), 17);
    assert_eq!(
        switch_tier_for_provider("gh"),
        Some(SwitchTier::Tier1Instant)
    );
    assert_eq!(
        switch_tier_for_provider("aws"),
        Some(SwitchTier::Tier1Instant)
    );
    assert_eq!(
        switch_tier_for_provider("tailscale"),
        Some(SwitchTier::Tier1Instant)
    );
    assert_eq!(
        switch_tier_for_provider("agy"),
        Some(SwitchTier::Tier2Handoff)
    );
    assert_eq!(
        switch_tier_for_provider("gemini"),
        Some(SwitchTier::Tier2Handoff)
    );
    assert_eq!("gemini".parse::<AuthProvider>()?, AuthProvider::Gemini);
    assert!(!AuthProvider::Gemini.affects_tunnel());
    assert_eq!(
        switch_tier_for_provider("claude"),
        Some(SwitchTier::Tier2Handoff)
    );
    for prov in [
        "anthropic",
        "openai",
        "google",
        "bedrock",
        "vertex",
        "openrouter",
        "xai",
        "kimi",
        "local",
        "grok",
        "codex",
    ] {
        assert_eq!(
            switch_tier_for_provider(prov),
            Some(SwitchTier::Tier3Handoff),
            "tier mismatch for {prov}"
        );
    }
    assert_eq!(switch_tier_for_provider("unknown"), None);

    // ProviderKind classification across all 17 providers.
    for (prov, expected_kind) in [
        (ProviderId::Gh, ProviderKind::InfraCli),
        (ProviderId::Aws, ProviderKind::InfraCli),
        (ProviderId::Tailscale, ProviderKind::InfraCli),
        (ProviderId::Anthropic, ProviderKind::ModelApi),
        (ProviderId::Openai, ProviderKind::ModelApi),
        (ProviderId::Google, ProviderKind::ModelApi),
        (ProviderId::Openrouter, ProviderKind::ModelApi),
        (ProviderId::Xai, ProviderKind::ModelApi),
        (ProviderId::Kimi, ProviderKind::ModelApi),
        (ProviderId::Local, ProviderKind::ModelApi),
        (ProviderId::Bedrock, ProviderKind::CloudAuth),
        (ProviderId::Vertex, ProviderKind::CloudAuth),
        (ProviderId::Agy, ProviderKind::AgentSession),
        (ProviderId::Gemini, ProviderKind::AgentSession),
        (ProviderId::Claude, ProviderKind::AgentSession),
        (ProviderId::Codex, ProviderKind::AgentSession),
        (ProviderId::Grok, ProviderKind::AgentSession),
    ] {
        assert_eq!(prov.kind(), expected_kind, "kind mismatch for {prov}");
        assert_eq!(prov.as_str().parse::<ProviderId>()?, prov);
    }

    // Cross-crate tier parity: owo-authd AuthProvider::switch_tier must match canonical
    // owo_ctl::agent_profile::AuthSwitchTier defaults and built-in AgentProfile capabilities.
    for provider in ALL_PROVIDERS {
        assert_eq!(
            provider.switch_tier(),
            owo_ctl::agent_profile::AuthSwitchTier::default_for_provider(provider.as_str()),
            "default_for_provider mismatch for {}",
            provider.as_str()
        );
        if let Some(profile) = owo_ctl::agent_profile::profile_by_id(provider.as_str()) {
            assert_eq!(
                profile.capabilities().auth_switch_tier,
                provider.switch_tier(),
                "AgentProfile capability tier mismatch for {}",
                provider.as_str()
            );
        }
    }

    // Wire compatibility: canonical "tier2_handoff" and legacy "tier2_resume" both decode to Tier2Handoff.
    assert_eq!(
        serde_json::to_string(&SwitchTier::Tier2Handoff)?,
        "\"tier2_handoff\""
    );
    assert_eq!(
        serde_json::from_str::<SwitchTier>("\"tier2_resume\"")?,
        SwitchTier::Tier2Handoff
    );
    assert_eq!(
        "tier2_resume".parse::<SwitchTier>()?,
        SwitchTier::Tier2Handoff
    );

    // Canonical child process environment variable names (v2-master.md & #478 decoupled providers).
    assert_eq!(AuthProvider::Gh.child_env_var(), "GH_TOKEN");
    assert_eq!(AuthProvider::Aws.child_env_var(), "AWS_PROFILE");
    assert_eq!(AuthProvider::Tailscale.child_env_var(), "TS_AUTHKEY");
    assert_eq!(AuthProvider::Anthropic.child_env_var(), "ANTHROPIC_API_KEY");
    assert_eq!(AuthProvider::Openai.child_env_var(), "OPENAI_API_KEY");
    assert_eq!(AuthProvider::Google.child_env_var(), "GEMINI_API_KEY");
    assert_eq!(AuthProvider::Bedrock.child_env_var(), "AWS_PROFILE");
    assert_eq!(AuthProvider::Vertex.child_env_var(), "GOOGLE_CLOUD_PROJECT");
    assert_eq!(AuthProvider::Openrouter.child_env_var(), "OPENROUTER_API_KEY");
    assert_eq!(AuthProvider::Xai.child_env_var(), "XAI_API_KEY");
    assert_eq!(AuthProvider::Kimi.child_env_var(), "MOONSHOT_API_KEY");
    assert_eq!(AuthProvider::Local.child_env_var(), "OPENAI_BASE_URL");
    assert_eq!(AuthProvider::Agy.child_env_var(), "GEMINI_API_KEY");
    assert_eq!(AuthProvider::Gemini.child_env_var(), "GEMINI_API_KEY");
    assert_eq!(AuthProvider::Claude.child_env_var(), "ANTHROPIC_API_KEY");
    assert_eq!(AuthProvider::Codex.child_env_var(), "OPENAI_API_KEY");
    assert_eq!(AuthProvider::Grok.child_env_var(), "XAI_API_KEY");

    let manifest = validate_component_manifest(COMPONENT_MANIFEST_JSON)?;
    assert_eq!(
        manifest.get("service_id").and_then(Value::as_str),
        Some(AUTH_SERVICE_ID)
    );
    assert_eq!(
        manifest.get("schema_version").and_then(Value::as_u64),
        Some(2)
    );
    assert_eq!(
        manifest
            .get("launch")
            .and_then(|l| l.get("args"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str),
        Some("--serve")
    );

    let abilities = auth_ability_manifest()?;
    assert!(abilities.commands.iter().any(|c| c.name == "auth.switch"));
    assert!(abilities
        .commands
        .iter()
        .any(|c| c.name == "auth.switch_confirm"));
    assert!(abilities.commands.iter().any(|c| c.name == "auth.list"));
    assert!(abilities.commands.iter().any(|c| c.name == "auth.login"));
    assert!(abilities.commands.iter().any(|c| c.name == "auth.logout"));
    assert!(abilities.commands.iter().any(|c| c.name == "auth.probe"));
    assert!(abilities
        .commands
        .iter()
        .any(|c| c.name == "auth.resolve_ref"));
    Ok(())
}

#[test]
fn sqlite_store_enforces_0600_wal_pre_migration_backup_and_downgrade_refusal(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("products").join("authd").join("authd.db");

    // 1. Open genesis v3 DB and check 0700 parent, 0600 DB, header version, and .lkg.
    let (mut store, outcome) = AuthStore::open(&db_path)?;
    assert_eq!(outcome.previous_version, 0);
    assert_eq!(outcome.current_version, 3);
    assert_eq!(outcome.applied_versions, vec![1, 2, 3]);
    assert!(outcome.pre_migration_backup.is_none());
    assert_eq!(outcome.lkg_path, Some(lkg_path(&db_path)));

    let parent_mode = fs::metadata(db_path.parent().ok_or("missing parent")?)?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(parent_mode, 0o700);
    let db_mode = fs::metadata(&db_path)?.permissions().mode() & 0o777;
    assert_eq!(db_mode, 0o600);
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 3);

    let (journal_mode, fullfsync, synchronous) = store.durability_pragmas()?;
    assert!(journal_mode.eq_ignore_ascii_case("wal"));
    assert_eq!(fullfsync, 1);
    assert_eq!(synchronous, 2);

    let versions_path = db_path
        .parent()
        .ok_or("missing parent")?
        .join(owo_authd::DB_VERSIONS_FILENAME);
    let versions_raw = fs::read_to_string(&versions_path)?;
    assert!(versions_raw.contains("\"authd.db\""));
    assert!(versions_raw.contains("\"user_version\": 3"));

    // Insert a metadata row before upgrading to v4.
    store.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: AuthProvider::Gh,
        profile: "personal".to_owned(),
        account_label: "octocat".to_owned(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: true,
    })?;
    drop(store);

    // 2. Forward migration v3 -> v4 must create atomic 0600 VACUUM INTO .pre-v4.bak.
    let v1 = authd_db_migrations()[0];
    let v2 = authd_db_migrations()[1];
    let v3 = authd_db_migrations()[2];
    let v4 = Migration {
        version: 4,
        name: "add_audit_note_column",
        sql: "ALTER TABLE auth_profiles ADD COLUMN audit_note TEXT;",
    };
    let (store_v4, outcome_v4) = AuthStore::open_with_migrations(&db_path, &[v1, v2, v3, v4])?;
    assert_eq!(outcome_v4.previous_version, 3);
    assert_eq!(outcome_v4.current_version, 4);
    assert_eq!(outcome_v4.applied_versions, vec![4]);
    let bak = pre_migration_backup_path(&db_path, 4);
    assert_eq!(outcome_v4.pre_migration_backup, Some(bak.clone()));
    assert!(bak.exists());
    assert_eq!(fs::metadata(&bak)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(read_sqlite_header_user_version(&bak)?, 3);
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 4);
    drop(store_v4);

    // 3. Reopening v4 DB with v3 binary must fail closed (SchemaDowngrade).
    let downgrade_err = match AuthStore::open(&db_path) {
        Ok(_) => return Err("expected SchemaDowngrade error".into()),
        Err(err) => err,
    };
    assert_eq!(downgrade_err.error_code(), ErrorCode::UnsupportedVersion);

    // 4. Symlink at DB path must fail closed with Unauthorized.
    let real_file = tmp.path().join("real.db");
    fs::write(&real_file, b"")?;
    let link_db = tmp.path().join("link.db");
    symlink(&real_file, &link_db)?;
    let sym_err = match AuthStore::open(&link_db) {
        Ok(_) => return Err("expected SymlinkRefused error".into()),
        Err(err) => err,
    };
    assert_eq!(sym_err.error_code(), ErrorCode::Unauthorized);

    Ok(())
}

#[test]
fn keychain_only_secret_boundary_keeps_zero_raw_credentials_in_sqlite_and_logs(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let keychain = MemoryKeychainBackend::new();
    let mut svc = AuthService::new(store, keychain, AuthConfig::default());

    svc.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: AuthProvider::Gh,
        profile: "work".to_owned(),
        account_label: "work-gh".to_owned(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: true,
    })?;

    let sample_gh = synthetic_bearer_fixture("Alpha");
    let blob = CredentialBlob::from_utf8(sample_gh.clone())?;
    let debug_repr = format!("{blob:?}");
    assert!(debug_repr.contains("[REDACTED]"));
    assert!(!debug_repr.contains(&sample_gh));

    let updated = svc.store_credential("local", AuthProvider::Gh, "work", &blob)?;
    let expected_uri = KeychainRef::for_profile("local", AuthProvider::Gh, "work")?.to_uri();
    assert_eq!(updated.keychain_ref.as_deref(), Some(expected_uri.as_str()));
    assert_eq!(svc.keychain().entry_count()?, 1);

    // Flush WAL and scan raw authd.db bytes on disk: ZERO credential bytes may appear!
    assert!(svc.store().checkpoint_truncate()?);
    let raw_db_bytes = fs::read(&db_path)?;
    let needle = sample_gh.as_bytes();
    assert!(
        !raw_db_bytes.windows(needle.len()).any(|w| w == needle),
        "raw credential bytes leaked into authd.db"
    );

    // StateTable projections and auth.list must also contain zero raw credential bytes.
    let list_json = serde_json::to_string(&svc.list(Some("local"), false)?)?;
    assert!(!list_json.contains(&sample_gh));
    let state_json = serde_json::to_string(&svc.build_state_publications()?)?;
    assert!(!state_json.contains(&sample_gh));

    // Direct child env injection resolves credential strictly from Keychain.
    let (env_key, resolved_blob) = svc
        .resolve_child_env("local", AuthProvider::Gh, "work")?
        .ok_or("expected resolved child env")?;
    assert_eq!(env_key, "GH_TOKEN");
    assert_eq!(resolved_blob.as_str()?, sample_gh);

    // Reject raw credentials in metadata fields and non-keychain URIs fail closed.
    let sample_api = synthetic_api_fixture("Beta");
    let label_err = svc.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: AuthProvider::Claude,
        profile: "bad".to_owned(),
        account_label: sample_api.clone(),
        status: ProfileStatus::Unknown,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: false,
    });
    assert!(matches!(label_err, Err(AuthError::SecretRejected { .. })));
    assert!(matches!(
        reject_raw_credentials("metadata", &sample_gh),
        Err(AuthError::SecretRejected { .. })
    ));
    assert!(matches!(
        validate_keychain_uri("keychain_ref", &sample_api),
        Err(AuthError::SecretRejected { .. })
    ));
    // Raw credential markers in profile/session_id slugs must also fail closed!
    assert!(matches!(
        svc.upsert_profile(&UpsertProfileInput {
            host_id: "local".to_owned(),
            provider: AuthProvider::Gh,
            profile: sample_gh.clone(),
            account_label: "clean-label".to_owned(),
            status: ProfileStatus::Unknown,
            expires_at_unix_ms: None,
            config_dir: None,
            keychain_ref: None,
            metadata: None,
            set_active: false,
        }),
        Err(AuthError::SecretRejected { .. })
    ));
    assert!(matches!(
        svc.register_session(&SessionRecord {
            host_id: "local".to_owned(),
            session_id: sample_api.clone(),
            provider: AuthProvider::Claude,
            profile: "work".to_owned(),
            resume_session_ref: None,
            state: "active".to_owned(),
            updated_at_unix_ms: 1_700_000_000_000,
        }),
        Err(AuthError::SecretRejected { .. })
    ));

    // Deleting credential removes from Keychain and clears URI metadata.
    assert!(svc.delete_credential("local", AuthProvider::Gh, "work")?);
    assert_eq!(svc.keychain().entry_count()?, 0);
    assert!(svc
        .resolve_child_env("local", AuthProvider::Gh, "work")?
        .is_none());

    Ok(())
}

#[test]
fn enabled_providers_filters_active_providers_and_rejects_disabled_switches(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
    let cfg = AuthConfig::from_provider_names(["gh", "aws", "tailscale", "agy"], true)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), cfg);

    for (provider, profile) in [
        (AuthProvider::Gh, "personal"),
        (AuthProvider::Aws, "prod"),
        (AuthProvider::Tailscale, "corp"),
        (AuthProvider::Agy, "work"),
        (AuthProvider::Gemini, "work"),
        (AuthProvider::Claude, "personal"),
        (AuthProvider::Codex, "work"),
        (AuthProvider::Kimi, "main"),
        (AuthProvider::Grok, "main"),
    ] {
        svc.upsert_profile(&UpsertProfileInput {
            host_id: "local".to_owned(),
            provider,
            profile: profile.to_owned(),
            account_label: format!("{}-{profile}", provider.as_str()),
            status: ProfileStatus::Fresh,
            expires_at_unix_ms: None,
            config_dir: None,
            keychain_ref: None,
            metadata: None,
            set_active: true,
        })?;
    }

    let list = svc.list(Some("local"), false)?;
    assert_eq!(list.profiles.len(), 4);
    assert!(list.profiles.iter().all(|p| matches!(
        p.provider,
        AuthProvider::Gh | AuthProvider::Aws | AuthProvider::Tailscale | AuthProvider::Agy
    )));

    // Disabled providers fail closed on switch and probe_report.
    let disabled_switch = svc.switch(&SwitchRequest {
        host_id: Some("local".to_owned()),
        provider: AuthProvider::Codex,
        profile: "work".to_owned(),
        active_sessions: Vec::new(),
        require_immediate: false,
    });
    assert!(matches!(
        disabled_switch,
        Err(AuthError::ProviderDisabled { .. })
    ));

    let disabled_probe = svc.report_probe(
        Some("local"),
        AuthProvider::Grok,
        "main",
        ProfileStatus::Expiring,
        None,
        None,
    );
    assert!(matches!(
        disabled_probe,
        Err(AuthError::ProviderDisabled { .. })
    ));

    // Unknown provider in auth.enabled_providers fails closed.
    let unknown_cfg = AuthConfig::from_provider_names(["gh", "bogus"], true);
    assert!(matches!(unknown_cfg, Err(AuthError::InvalidParams(_))));

    Ok(())
}

#[test]
fn three_tier_switch_agent_handoff_and_fail_closed_switch_confirm(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    for (provider, active, target, dir) in [
        (AuthProvider::Gh, "personal", "work", None),
        (AuthProvider::Claude, "personal", "work", None),
        (
            AuthProvider::Codex,
            "personal",
            "work",
            Some("~/.codex-work"),
        ),
    ] {
        svc.upsert_profile(&UpsertProfileInput {
            host_id: "local".to_owned(),
            provider,
            profile: active.to_owned(),
            account_label: format!("{active}@acct"),
            status: ProfileStatus::Fresh,
            expires_at_unix_ms: None,
            config_dir: None,
            keychain_ref: None,
            metadata: None,
            set_active: true,
        })?;
        svc.upsert_profile(&UpsertProfileInput {
            host_id: "local".to_owned(),
            provider,
            profile: target.to_owned(),
            account_label: format!("{target}@acct"),
            status: ProfileStatus::Fresh,
            expires_at_unix_ms: None,
            config_dir: dir.map(str::to_owned),
            keychain_ref: None,
            metadata: None,
            set_active: false,
        })?;
    }

    // Track an active Codex session so Tier 3 Handoff Markdown enumerates it.
    svc.register_session(&SessionRecord {
        host_id: "local".to_owned(),
        session_id: "ses_codex_01".to_owned(),
        provider: AuthProvider::Codex,
        profile: "personal".to_owned(),
        resume_session_ref: None,
        state: "active".to_owned(),
        updated_at_unix_ms: 1_700_000_000_000,
    })?;

    // 1. Tier 1 (`gh`): completes immediately even with auth.switch_confirm == true.
    let gh_res = svc.switch(&SwitchRequest {
        host_id: Some("local".to_owned()),
        provider: AuthProvider::Gh,
        profile: "work".to_owned(),
        active_sessions: Vec::new(),
        require_immediate: true,
    })?;
    assert!(gh_res.applied);
    assert_eq!(gh_res.status, SwitchStatus::Completed);
    assert_eq!(gh_res.tier, SwitchTier::Tier1Instant);
    assert!(gh_res.handoff.is_none());
    assert_eq!(
        svc.store()
            .get_active_profile("local", AuthProvider::Gh)?
            .map(|p| p.profile),
        Some("work".to_owned())
    );

    // 2. Tier 2 (`claude`): gated by auth.switch_confirm (fails closed until confirmed!).
    let claude_pending = svc.switch(&SwitchRequest {
        host_id: Some("local".to_owned()),
        provider: AuthProvider::Claude,
        profile: "work".to_owned(),
        active_sessions: vec!["ses_claude_01".to_owned()],
        require_immediate: false,
    })?;
    assert!(!claude_pending.applied);
    assert_eq!(claude_pending.status, SwitchStatus::AwaitingConfirmation);
    assert!(claude_pending.requires_confirm);
    let claude_handoff = claude_pending.handoff.ok_or("expected handoff")?;
    assert_eq!(claude_handoff.status, HandoffStatus::PendingConfirm);
    assert!(claude_handoff
        .handoff_markdown
        .contains("# Agent Handoff: claude (local)"));
    assert!(claude_handoff
        .handoff_markdown
        .contains("handoff-ses_claude_01.md"));
    assert!(claude_handoff
        .handoff_markdown
        .contains("auth.switch_confirm"));
    // Active profile MUST still be "personal" before confirmation.
    assert_eq!(
        svc.store()
            .get_active_profile("local", AuthProvider::Claude)?
            .map(|p| p.profile),
        Some("personal".to_owned())
    );

    // Wrong host_id on switch_confirm fails closed.
    let wrong_host = svc.switch_confirm(&SwitchConfirmRequest {
        host_id: Some("box-remote".to_owned()),
        handoff_id: claude_handoff.handoff_id.clone(),
        approve: true,
    });
    assert!(matches!(wrong_host, Err(AuthError::Conflict(_))));

    // Approving on matching host_id activates target profile atomically.
    let claude_confirmed = svc.switch_confirm(&SwitchConfirmRequest {
        host_id: Some("local".to_owned()),
        handoff_id: claude_handoff.handoff_id.clone(),
        approve: true,
    })?;
    assert!(claude_confirmed.applied);
    assert_eq!(claude_confirmed.status, SwitchStatus::Completed);
    assert_eq!(
        svc.store()
            .get_active_profile("local", AuthProvider::Claude)?
            .map(|p| p.profile),
        Some("work".to_owned())
    );
    // Re-confirming an already confirmed handoff fails closed.
    assert!(matches!(
        svc.switch_confirm(&SwitchConfirmRequest {
            host_id: Some("local".to_owned()),
            handoff_id: claude_handoff.handoff_id,
            approve: true,
        }),
        Err(AuthError::Conflict(_))
    ));

    // 3. Tier 3 (`codex`) with `require_immediate: true` fails closed with ApprovalRequired
    //    and attaches handoff_id + CODEX_HOME Handoff Markdown.
    let codex_err = svc.switch(&SwitchRequest {
        host_id: Some("local".to_owned()),
        provider: AuthProvider::Codex,
        profile: "work".to_owned(),
        active_sessions: Vec::new(),
        require_immediate: true,
    });
    let (codex_handoff_id, codex_md) = match codex_err {
        Err(AuthError::ConfirmationRequired {
            handoff_id,
            handoff_markdown,
        }) => (handoff_id, handoff_markdown),
        other => return Err(format!("expected ConfirmationRequired, got {other:?}").into()),
    };
    assert!(codex_md.contains("CODEX_HOME"));
    assert!(codex_md.contains("handoff-ses_codex_01.md"));
    assert_eq!(
        svc.store()
            .get_active_profile("local", AuthProvider::Codex)?
            .map(|p| p.profile),
        Some("personal".to_owned())
    );

    // Cancelling leaves active profile unchanged.
    let cancelled = svc.switch_confirm(&SwitchConfirmRequest {
        host_id: Some("local".to_owned()),
        handoff_id: codex_handoff_id,
        approve: false,
    })?;
    assert!(!cancelled.applied);
    assert_eq!(cancelled.status, SwitchStatus::Cancelled);
    assert_eq!(
        svc.store()
            .get_active_profile("local", AuthProvider::Codex)?
            .map(|p| p.profile),
        Some("personal".to_owned())
    );

    // 4. Auto-magic mode (`auth.switch_confirm == false`) emits Markdown and applies immediately.
    let auto_cfg = AuthConfig {
        switch_confirm: false,
        ..AuthConfig::default()
    };
    svc.set_config(auto_cfg);
    let auto_res = svc.switch(&SwitchRequest {
        host_id: Some("local".to_owned()),
        provider: AuthProvider::Codex,
        profile: "work".to_owned(),
        active_sessions: Vec::new(),
        require_immediate: true,
    })?;
    assert!(auto_res.applied);
    assert_eq!(auto_res.status, SwitchStatus::Completed);
    let auto_handoff = auto_res.handoff.ok_or("expected handoff in auto mode")?;
    assert_eq!(auto_handoff.status, HandoffStatus::AutoConfirmed);
    assert_eq!(
        svc.store()
            .get_active_profile("local", AuthProvider::Codex)?
            .map(|p| p.profile),
        Some("work".to_owned())
    );

    Ok(())
}

#[test]
fn host_id_scoping_and_tunnel_reconnecting_state_transitions(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    // Reject 'all' and malformed host_ids on single-host mutations.
    assert!(validate_concrete_host_id(Some("all")).is_err());
    assert!(validate_concrete_host_id(Some("BAD_HOST")).is_err());
    assert_eq!(validate_concrete_host_id(Some("box-prod-1"))?, "box-prod-1");

    for host in ["local", "box-prod-1"] {
        for (provider, p1, p2) in [
            (AuthProvider::Aws, "dev", "prod"),
            (AuthProvider::Tailscale, "personal", "corp"),
        ] {
            svc.upsert_profile(&UpsertProfileInput {
                host_id: host.to_owned(),
                provider,
                profile: p1.to_owned(),
                account_label: format!("{host}-{p1}"),
                status: ProfileStatus::Fresh,
                expires_at_unix_ms: None,
                config_dir: None,
                keychain_ref: None,
                metadata: None,
                set_active: true,
            })?;
            svc.upsert_profile(&UpsertProfileInput {
                host_id: host.to_owned(),
                provider,
                profile: p2.to_owned(),
                account_label: format!("{host}-{p2}"),
                status: ProfileStatus::Fresh,
                expires_at_unix_ms: None,
                config_dir: None,
                keychain_ref: None,
                metadata: None,
                set_active: false,
            })?;
        }
    }

    // Switch AWS on box-prod-1 only: enters reconnecting on box-prod-1 without touching local!
    let aws_sw = svc.switch(&SwitchRequest {
        host_id: Some("box-prod-1".to_owned()),
        provider: AuthProvider::Aws,
        profile: "prod".to_owned(),
        active_sessions: Vec::new(),
        require_immediate: false,
    })?;
    assert!(aws_sw.applied);
    let tunnel = aws_sw.tunnel.ok_or("expected tunnel record")?;
    assert_eq!(tunnel.host_id, "box-prod-1");
    assert_eq!(tunnel.state, TunnelState::Reconnecting);
    let switch_id = tunnel.switch_id.ok_or("expected switch_id")?;

    // Local host remains completely unaffected.
    assert_eq!(
        svc.store()
            .get_active_profile("local", AuthProvider::Aws)?
            .map(|p| p.profile),
        Some("dev".to_owned())
    );
    assert!(svc
        .store()
        .get_tunnel_state("local", AuthProvider::Aws)?
        .is_none());

    // Mismatched switch_id fails closed.
    assert!(matches!(
        svc.complete_reconnect(&ReconnectCompleteRequest {
            host_id: Some("box-prod-1".to_owned()),
            provider: AuthProvider::Aws,
            switch_id: Some("sw_wrong_999".to_owned()),
        }),
        Err(AuthError::Conflict(_))
    ));

    // Complete reconnect clears reconnecting -> connected and restores profile Fresh status.
    let done = svc.complete_reconnect(&ReconnectCompleteRequest {
        host_id: Some("box-prod-1".to_owned()),
        provider: AuthProvider::Aws,
        switch_id: Some(switch_id),
    })?;
    assert_eq!(done.state, TunnelState::Connected);
    assert_eq!(
        svc.store()
            .get_active_profile("box-prod-1", AuthProvider::Aws)?
            .map(|p| p.status),
        Some(ProfileStatus::Fresh)
    );

    // Tailscale switch -> reconnect_fail transitions to Disconnected + NeedsLogin.
    let ts_sw = svc.switch(&SwitchRequest {
        host_id: Some("local".to_owned()),
        provider: AuthProvider::Tailscale,
        profile: "corp".to_owned(),
        active_sessions: Vec::new(),
        require_immediate: false,
    })?;
    let ts_tunnel = ts_sw.tunnel.ok_or("expected tailscale tunnel")?;
    assert_eq!(ts_tunnel.state, TunnelState::Reconnecting);

    let failed = svc.fail_reconnect(&ReconnectFailRequest {
        host_id: Some("local".to_owned()),
        provider: AuthProvider::Tailscale,
        switch_id: ts_tunnel.switch_id,
        reason: "tailnet handshake timed out".to_owned(),
    })?;
    assert_eq!(failed.state, TunnelState::Disconnected);
    assert_eq!(
        svc.store()
            .get_active_profile("local", AuthProvider::Tailscale)?
            .map(|p| p.status),
        Some(ProfileStatus::NeedsLogin)
    );

    // Query with host_id = "all" spans both hosts cleanly.
    let all_list = svc.list(Some("all"), false)?;
    assert_eq!(all_list.profiles.len(), 8);
    assert_eq!(all_list.tunnels.len(), 2);

    Ok(())
}

#[test]
fn live_owod_integration_publishes_readonly_state_and_routes_service_calls(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("hub")))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    // Configure auth.enabled_providers and auth.switch_confirm in owod BEFORE authd connects.
    let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-test", None)?;
    let _ = cli.call(
        "config.set",
        to_map(json!({
            "entries": [
                { "key": "auth.enabled_providers", "value": ["gh", "aws", "codex"] },
                { "key": "auth.switch_confirm", "value": true }
            ]
        }))?,
    )?;

    // Launch AuthDaemon in background thread connected strictly over owod.sock.
    let db_path = tmp.path().join("authd").join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let auth_svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), auth_svc)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_clone = Arc::clone(&shutdown);
    let daemon_handle = thread::spawn(move || daemon.run_until(&shutdown_clone));

    // 1. Verify AbilityManifest is discoverable under service_id = "auth".
    let discovered = cli.call(
        "service.discover",
        to_map(json!({ "service_id": AUTH_SERVICE_ID }))?,
    )?;
    let discovered_str = serde_json::to_string(&discovered)?;
    assert!(discovered_str.contains("switch_confirm"));

    // 2. Verify initial read-only StateTable projection synced owod config.
    let fleet_state = cli.call(
        "state.get",
        to_map(json!({ "service_id": AUTH_SERVICE_ID, "key": "fleet" }))?,
    )?;
    let fleet_str = serde_json::to_string(&fleet_state)?;
    assert!(fleet_str.contains("\"aws\""));
    assert!(fleet_str.contains("\"codex\""));
    assert!(!fleet_str.contains("\"grok\""));

    // 3. Upsert AWS + Codex profiles and execute switches through owod service.call!
    for args in [
        json!({ "host_id": "local", "provider": "aws", "profile": "dev", "account_label": "aws-dev", "status": "fresh", "set_active": true }),
        json!({ "host_id": "local", "provider": "aws", "profile": "prod", "account_label": "aws-prod", "status": "fresh" }),
        json!({ "host_id": "local", "provider": "codex", "profile": "p1", "account_label": "codex-p1", "status": "fresh", "set_active": true }),
        json!({ "host_id": "local", "provider": "codex", "profile": "p2", "account_label": "codex-p2", "status": "fresh" }),
    ] {
        let _ = cli.call(
            "service.call",
            to_map(json!({
                "service_id": AUTH_SERVICE_ID,
                "action": "profile_upsert",
                "arguments": args
            }))?,
        )?;
    }

    // Tier 1 AWS switch enters reconnecting and publishes Working + reconnecting=true to StateTable.
    let aws_sw = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "switch",
            "arguments": { "host_id": "local", "provider": "aws", "profile": "prod" }
        }))?,
    )?;
    assert_eq!(aws_sw.get("applied").and_then(Value::as_bool), Some(true));
    let switch_id = aws_sw
        .get("tunnel")
        .and_then(|t| t.get("switch_id"))
        .and_then(Value::as_str)
        .ok_or("missing tunnel.switch_id")?
        .to_owned();

    // Wait briefly for one-way state.publish notify to land in owod StateTable.
    thread::sleep(Duration::from_millis(40));
    let host_state = cli.call(
        "state.get",
        to_map(json!({ "service_id": AUTH_SERVICE_ID, "key": "host.local" }))?,
    )?;
    let host_entries = host_state
        .get("entries")
        .and_then(Value::as_array)
        .ok_or("expected state entries")?;
    let local_entry = host_entries.first().ok_or("expected host.local entry")?;
    assert_eq!(
        local_entry
            .get("payload")
            .and_then(|p| p.get("reconnecting"))
            .and_then(Value::as_bool),
        Some(true)
    );

    // Clear reconnect via service.call.
    let _ = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "reconnect_complete",
            "arguments": { "host_id": "local", "provider": "aws", "switch_id": switch_id }
        }))?,
    )?;

    // Tier 3 Codex switch awaits auth.switch_confirm, then completes on confirm.
    let codex_pending = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "switch",
            "arguments": { "host_id": "local", "provider": "codex", "profile": "p2", "active_sessions": ["ses_live_1"] }
        }))?,
    )?;
    assert_eq!(
        codex_pending.get("applied").and_then(Value::as_bool),
        Some(false)
    );
    let handoff_id = codex_pending
        .get("handoff")
        .and_then(|h| h.get("handoff_id"))
        .and_then(Value::as_str)
        .ok_or("missing handoff_id")?
        .to_owned();

    let codex_done = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "switch_confirm",
            "arguments": { "host_id": "local", "handoff_id": handoff_id, "approve": true }
        }))?,
    )?;
    assert_eq!(
        codex_done.get("applied").and_then(Value::as_bool),
        Some(true)
    );

    // 4. Functional State Ownership: another product MUST be FORBIDDEN from mutating auth state.
    let mut rogue = connect_client(&sock_path, PeerRole::Product, "rogue-svc", Some("rogue"))?;
    let rogue_pub = StatePublishParams {
        service_id: AUTH_SERVICE_ID.to_owned(),
        key: "host.local".to_owned(),
        summary_state: Some(SummaryState::Alert),
        payload: Map::new(),
        host_id: Some("local".to_owned()),
    };
    let forbidden_res = rogue.call("state.publish", to_map(serde_json::to_value(rogue_pub)?)?);
    match forbidden_res {
        Err(owo_ctl::CtlError::Remote(err)) => assert_eq!(err.code, ErrorCode::Forbidden),
        other => {
            return Err(
                format!("expected FORBIDDEN cross-owner state.publish, got {other:?}").into(),
            )
        }
    }

    shutdown.store(true, Ordering::Release);
    server.stop();
    let _ = daemon_handle.join();
    Ok(())
}

#[test]
fn regression_utf8_error_truncation_upsert_bypass_and_state_payload_bounds(
) -> Result<(), Box<dyn std::error::Error>> {
    // 1. Multi-byte UTF-8 error message > 1000 bytes must truncate cleanly without panicking.
    let long_utf8 = "é".repeat(700);
    let err_obj = AuthError::InvalidParams(long_utf8).to_error_object();
    assert!(err_obj.message.len() <= 1000);
    assert!(err_obj.validate().is_ok());

    let tmp = TempDir::new()?;
    let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    // 2. profile_upsert(set_active: true) cannot replace an already active profile (prevents
    //    bypassing auth.switch_confirm or tunnel reconnecting).
    svc.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: AuthProvider::Codex,
        profile: "p1".to_owned(),
        account_label: "codex-p1".to_owned(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: true,
    })?;
    let bypass = svc.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: AuthProvider::Codex,
        profile: "p2".to_owned(),
        account_label: "codex-p2".to_owned(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: true,
    });
    assert!(matches!(bypass, Err(AuthError::Conflict(_))));
    assert_eq!(
        svc.store()
            .get_active_profile("local", AuthProvider::Codex)?
            .map(|p| p.profile),
        Some("p1".to_owned())
    );

    // 3. Stress test: 60 hosts and 40 pending handoffs on local stay strictly <= 4_096 B!
    svc.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: AuthProvider::Codex,
        profile: "p2".to_owned(),
        account_label: "codex-p2".to_owned(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: false,
    })?;
    for _ in 0..40 {
        let _ = svc.switch(&SwitchRequest {
            host_id: Some("local".to_owned()),
            provider: AuthProvider::Codex,
            profile: "p2".to_owned(),
            active_sessions: Vec::new(),
            require_immediate: false,
        })?;
    }
    for i in 0..60 {
        svc.upsert_profile(&UpsertProfileInput {
            host_id: format!("host-stress-{i:03}"),
            provider: AuthProvider::Gh,
            profile: "main".to_owned(),
            account_label: "stress-acct".to_owned(),
            status: ProfileStatus::Fresh,
            expires_at_unix_ms: None,
            config_dir: None,
            keychain_ref: None,
            metadata: None,
            set_active: true,
        })?;
    }

    let pubs = svc.build_state_publications()?;
    assert!(pubs.len() >= 61);
    for p in &pubs {
        p.validate()?;
    }
    let fleet = pubs.first().ok_or("missing fleet pub")?;
    assert_eq!(
        fleet
            .payload
            .get("hosts_truncated")
            .and_then(Value::as_bool),
        Some(true)
    );
    let local_pub = pubs
        .iter()
        .find(|p| p.key == "host.local")
        .ok_or("missing host.local pub")?;
    assert_eq!(
        local_pub
            .payload
            .get("pending_handoffs_truncated")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        local_pub
            .payload
            .get("pending_handoffs_count")
            .and_then(Value::as_u64),
        Some(40)
    );

    Ok(())
}

struct StubProbeRunner {
    next_status: ProfileStatus,
    next_expires_at: Option<u64>,
}

impl ProbeRunner for StubProbeRunner {
    fn probe(&self, target: &ProbeTarget) -> Result<ProbeOutcome, AuthError> {
        let status = if target.has_credential {
            self.next_status
        } else {
            ProfileStatus::NeedsLogin
        };
        Ok(ProbeOutcome {
            status,
            expires_at_unix_ms: self.next_expires_at,
        })
    }
}

#[test]
fn auth_login_logout_probe_rpcs_and_gemini_env_vars_work_end_to_end(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let cfg = AuthConfig::from_provider_names(["gh", "aws", "agy", "gemini", "kimi"], true)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), cfg);

    // 1. auth.login with supplied credential stores strictly in Keychain (zero secret in SQLite/JSON).
    let sample_gemini_key = format!(
        "{}FixtureGeminiKey0123456789abcdef",
        ["A", "I", "z", "a"].concat()
    );
    let (login_map, mutated) = svc.dispatch_action(
        "auth.login",
        json!({
            "host_id": "local",
            "provider": "gemini",
            "profile": "work",
            "account_label": "gemini-work@example",
            "credential": sample_gemini_key,
        }),
    )?;
    assert!(mutated);
    assert_eq!(
        login_map.get("status").and_then(Value::as_str),
        Some("fresh")
    );
    assert_eq!(
        login_map.get("is_active").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        login_map.get("has_credential").and_then(Value::as_bool),
        Some(true)
    );
    let expected_uri = KeychainRef::for_profile("local", AuthProvider::Gemini, "work")?.to_uri();
    assert_eq!(
        login_map.get("keychain_ref").and_then(Value::as_str),
        Some(expected_uri.as_str())
    );
    let login_json = serde_json::to_string(&login_map)?;
    assert!(!login_json.contains(&sample_gemini_key));

    // Flush WAL and verify zero raw credential bytes exist in authd.db.
    assert!(svc.store().checkpoint_truncate()?);
    let raw_db_bytes = fs::read(&db_path)?;
    assert!(
        !raw_db_bytes
            .windows(sample_gemini_key.len())
            .any(|w| w == sample_gemini_key.as_bytes()),
        "raw credential bytes leaked into authd.db after auth.login"
    );

    // Verify child env var resolution for Gemini, Agy, Aws, and Kimi.
    let (env_var, blob) = svc
        .resolve_child_env("local", AuthProvider::Gemini, "work")?
        .ok_or("expected gemini child env")?;
    assert_eq!(env_var, "GEMINI_API_KEY");
    assert_eq!(blob.as_str()?, sample_gemini_key);

    for (provider, expected_env, sample_val) in [
        (AuthProvider::Agy, "GEMINI_API_KEY", "agy-sample-token-1234"),
        (AuthProvider::Aws, "AWS_PROFILE", "prod-sso-profile"),
        (AuthProvider::Kimi, "MOONSHOT_API_KEY", "kimi-sample-token-5678"),
    ] {
        let _ = svc.login(&LoginRequest {
            host_id: Some("local".to_owned()),
            provider,
            profile: "main".to_owned(),
            account_label: Some(format!("{}-main", provider.as_str())),
            config_dir: None,
            expires_at_unix_ms: None,
            status: None,
            set_active: None,
            metadata: None,
            credential: Some(CredentialBlob::from_utf8(sample_val)?),
        })?;
        let (resolved_env, resolved_blob) = svc
            .resolve_child_env("local", provider, "main")?
            .ok_or("expected resolved child env")?;
        assert_eq!(resolved_env, expected_env);
        assert_eq!(resolved_blob.as_str()?, sample_val);
    }

    // auth.login rejects conflicting set_active without touching Keychain.
    let conflict_login = svc.dispatch_action(
        "auth.login",
        json!({
            "host_id": "local",
            "provider": "gemini",
            "profile": "second",
            "set_active": true,
            "credential": "gemini-conflict-secret-9999",
        }),
    );
    match conflict_login {
        Err(err) => assert_eq!(err.error_code(), ErrorCode::Conflict),
        Ok(_) => return Err("expected Conflict for active-profile override login".into()),
    }
    assert!(!svc.keychain().has_credential(&KeychainRef::for_profile(
        "local",
        AuthProvider::Gemini,
        "second"
    )?)?);

    // Default zero-network auth.probe detects expired credentials cleanly without a custom runner.
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: AuthProvider::Gh,
        profile: "expired".to_owned(),
        account_label: Some("gh-expired".to_owned()),
        config_dir: None,
        expires_at_unix_ms: Some(1_000),
        status: Some(ProfileStatus::Fresh),
        set_active: Some(false),
        metadata: None,
        credential: Some(CredentialBlob::from_utf8("gh-expired-sample-1234")?),
    })?;
    let local_probe = svc.probe(&ProbeRequest {
        host_id: Some("local".to_owned()),
        provider: Some(AuthProvider::Gh),
        profile: Some("expired".to_owned()),
    })?;
    assert_eq!(local_probe.probed_count, 1);
    assert_eq!(local_probe.results[0].status, ProfileStatus::NeedsLogin);

    // auth.login rejects disabled provider with POLICY_DENIED.
    let disabled_login = svc.dispatch_action(
        "auth.login",
        json!({
            "host_id": "local",
            "provider": "grok",
            "profile": "main",
            "credential": "xai-disabled-test-0001",
        }),
    );
    match disabled_login {
        Err(err) => assert_eq!(err.error_code(), ErrorCode::PolicyDenied),
        Ok(_) => return Err("expected PolicyDenied for disabled provider login".into()),
    }

    // auth.login without credential initiates NeedsLogin cleanly without writing Keychain.
    let (init_login, _) = svc.dispatch_action(
        "auth.login",
        json!({
            "host_id": "local",
            "provider": "gh",
            "profile": "personal",
            "account_label": "octocat",
        }),
    )?;
    assert_eq!(
        init_login.get("status").and_then(Value::as_str),
        Some("needs_login")
    );
    assert_eq!(
        init_login.get("has_credential").and_then(Value::as_bool),
        Some(false)
    );

    // 2. Register active sessions for gemini/work and verify auth.logout revokes Keychain,
    //    clears keychain_ref, sets NeedsLogin + is_active = false, and lists affected session_ids.
    for (sid, provider, profile) in [
        ("ses_gem_01", AuthProvider::Gemini, "work"),
        ("ses_gem_02", AuthProvider::Gemini, "work"),
        ("ses_agy_01", AuthProvider::Agy, "main"),
    ] {
        svc.register_session(&SessionRecord {
            host_id: "local".to_owned(),
            session_id: sid.to_owned(),
            provider,
            profile: profile.to_owned(),
            resume_session_ref: None,
            state: "active".to_owned(),
            updated_at_unix_ms: 1_700_000_000_000,
        })?;
    }

    let (logout_map, logout_mutated) = svc.dispatch_action(
        "auth.logout",
        json!({
            "host_id": "local",
            "provider": "gemini",
        }),
    )?;
    assert!(logout_mutated);
    assert_eq!(
        logout_map.get("profile").and_then(Value::as_str),
        Some("work")
    );
    assert_eq!(
        logout_map.get("status").and_then(Value::as_str),
        Some("needs_login")
    );
    assert_eq!(
        logout_map.get("is_active").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        logout_map
            .get("credential_deleted")
            .and_then(Value::as_bool),
        Some(true)
    );
    let session_ids: Vec<&str> = logout_map
        .get("session_ids")
        .and_then(Value::as_array)
        .ok_or("expected session_ids array")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(session_ids, vec!["ses_gem_01", "ses_gem_02"]);

    let gemini_rec = svc
        .store()
        .get_profile("local", AuthProvider::Gemini, "work")?
        .ok_or("expected gemini profile row")?;
    assert_eq!(gemini_rec.status, ProfileStatus::NeedsLogin);
    assert!(!gemini_rec.is_active);
    assert!(gemini_rec.keychain_ref.is_none());
    assert!(!svc.keychain().has_credential(&KeychainRef::for_profile(
        "local",
        AuthProvider::Gemini,
        "work"
    )?)?);

    // auth.logout rejects disabled provider with POLICY_DENIED.
    let disabled_logout = svc.logout(&LogoutRequest {
        host_id: Some("local".to_owned()),
        provider: AuthProvider::Grok,
        profile: None,
    });
    match disabled_logout {
        Err(err) => assert_eq!(err.error_code(), ErrorCode::PolicyDenied),
        Ok(_) => return Err("expected PolicyDenied for disabled provider logout".into()),
    }

    // 3. auth.probe respects auth.enabled_providers and uses injectable ProbeRunner (zero Zone B1 net I/O).
    let disabled_probe = svc.dispatch_action(
        "auth.probe",
        json!({
            "host_id": "local",
            "provider": "grok",
        }),
    );
    match disabled_probe {
        Err(err) => assert_eq!(err.error_code(), ErrorCode::PolicyDenied),
        Ok(_) => return Err("expected PolicyDenied for disabled provider probe".into()),
    }

    svc.set_probe_runner(Box::new(StubProbeRunner {
        next_status: ProfileStatus::Expiring,
        next_expires_at: Some(1_900_000_000_000),
    }));
    let (probe_map, probe_mutated) = svc.dispatch_action(
        "auth.probe",
        json!({
            "host_id": "local",
            "provider": "agy",
            "profile": "main",
        }),
    )?;
    assert!(probe_mutated);
    assert_eq!(
        probe_map.get("probed_count").and_then(Value::as_u64),
        Some(1)
    );
    let agy_after = svc
        .store()
        .get_profile("local", AuthProvider::Agy, "main")?
        .ok_or("expected agy profile")?;
    assert_eq!(agy_after.status, ProfileStatus::Expiring);
    assert_eq!(agy_after.expires_at_unix_ms, Some(1_900_000_000_000));
    let probe_json = serde_json::to_string(&probe_map)?;
    assert!(!probe_json.contains("agy-sample-token-1234"));

    // Probing all enabled providers on host_id = "all" succeeds cleanly and filters disabled ones.
    let probe_all = svc.probe(&ProbeRequest {
        host_id: Some("all".to_owned()),
        provider: None,
        profile: None,
    })?;
    assert_eq!(probe_all.probed_count, 6);
    assert!(probe_all
        .results
        .iter()
        .all(|e| e.provider != AuthProvider::Grok));

    // Verify MacOsKeychainBackend attribute descriptor enforces WhenUnlockedThisDeviceOnly & non-sync.
    let key_ref = KeychainRef::for_profile("local", AuthProvider::Gemini, "work")?;
    let attrs = MacOsKeychainBackend::item_attributes(&key_ref, true)?;
    assert_eq!(attrs.class, "kSecClassGenericPassword");
    assert_eq!(
        attrs.accessible,
        "kSecAttrAccessibleWhenUnlockedThisDeviceOnly"
    );
    assert!(!attrs.synchronizable);
    assert!(attrs.has_value_data);
    let attrs_dbg = format!("{attrs:?}");
    assert!(attrs_dbg.contains("kSecAttrAccessibleWhenUnlockedThisDeviceOnly"));

    Ok(())
}

#[test]
fn live_owod_routes_auth_login_logout_probe_rpcs() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("hub")))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-auth-rpc", None)?;
    let _ = cli.call(
        "config.set",
        to_map(json!({
            "entries": [
                { "key": "auth.enabled_providers", "value": ["gh", "gemini", "agy"] },
                { "key": "auth.switch_confirm", "value": true }
            ]
        }))?,
    )?;

    let db_path = tmp.path().join("authd").join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let auth_svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), auth_svc)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_clone = Arc::clone(&shutdown);
    let daemon_handle = thread::spawn(move || daemon.run_until(&shutdown_clone));

    // Verify auth.login, auth.logout, auth.probe are advertised in service.discover.
    let discovered = cli.call(
        "service.discover",
        to_map(json!({ "service_id": AUTH_SERVICE_ID }))?,
    )?;
    let discovered_str = serde_json::to_string(&discovered)?;
    assert!(discovered_str.contains("auth.login"));
    assert!(discovered_str.contains("auth.logout"));
    assert!(discovered_str.contains("auth.probe"));

    // Call auth.login over owod.sock for gemini with a synthetic credential.
    let sample_secret = synthetic_api_fixture("LiveLogin");
    let login_res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "login",
            "arguments": {
                "host_id": "local",
                "provider": "gemini",
                "profile": "prod",
                "account_label": "gemini-prod",
                "credential": sample_secret,
            }
        }))?,
    )?;
    assert_eq!(
        login_res.get("status").and_then(Value::as_str),
        Some("fresh")
    );
    assert!(!serde_json::to_string(&login_res)?.contains(&sample_secret));

    // Call auth.probe over owod.sock.
    let probe_res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "probe",
            "arguments": {
                "host_id": "local",
                "provider": "gemini",
            }
        }))?,
    )?;
    assert_eq!(
        probe_res.get("probed_count").and_then(Value::as_u64),
        Some(1)
    );

    // Disabled provider rejected with POLICY_DENIED over owod.sock.
    let denied = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "probe",
            "arguments": {
                "host_id": "local",
                "provider": "codex",
            }
        }))?,
    );
    match denied {
        Err(owo_ctl::CtlError::Remote(err)) => assert_eq!(err.code, ErrorCode::PolicyDenied),
        other => return Err(format!("expected PolicyDenied, got {other:?}").into()),
    }

    // Call auth.logout over owod.sock.
    let logout_res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "logout",
            "arguments": {
                "host_id": "local",
                "provider": "gemini",
            }
        }))?,
    )?;
    assert_eq!(
        logout_res.get("status").and_then(Value::as_str),
        Some("needs_login")
    );
    assert_eq!(
        logout_res
            .get("credential_deleted")
            .and_then(Value::as_bool),
        Some(true)
    );

    shutdown.store(true, Ordering::Release);
    server.stop();
    let _ = daemon_handle.join();
    Ok(())
}

type RecordedSwitchCalls = Arc<std::sync::Mutex<Vec<(String, Vec<String>)>>>;

struct MockSwitchExecutor {
    calls: RecordedSwitchCalls,
    next_output: Arc<std::sync::Mutex<SwitchCommandOutput>>,
}

impl MockSwitchExecutor {
    fn set_output(&self, status_code: i32, stderr: &str) {
        if let Ok(mut guard) = self.next_output.lock() {
            *guard = SwitchCommandOutput {
                status_code,
                stdout: String::new(),
                stderr: stderr.to_owned(),
            };
        }
    }

    fn recorded_calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl SwitchExecutor for MockSwitchExecutor {
    fn run(&self, program: &str, args: &[String]) -> Result<SwitchCommandOutput, AuthError> {
        if let Ok(mut guard) = self.calls.lock() {
            guard.push((program.to_owned(), args.to_vec()));
        }
        let out = self
            .next_output
            .lock()
            .map(|g| g.clone())
            .map_err(|_| AuthError::LockPoisoned)?;
        Ok(out)
    }
}

struct CountingKeychain {
    inner: MemoryKeychainBackend,
    load_count: Arc<AtomicU64>,
}

impl CountingKeychain {
    fn new() -> (Self, Arc<AtomicU64>) {
        let counter = Arc::new(AtomicU64::new(0));
        (
            Self {
                inner: MemoryKeychainBackend::new(),
                load_count: Arc::clone(&counter),
            },
            counter,
        )
    }
}

impl KeychainBackend for CountingKeychain {
    fn store_credential(
        &self,
        key_ref: &KeychainRef,
        blob: &CredentialBlob,
    ) -> Result<(), owo_ctl::CtlError> {
        self.inner.store_credential(key_ref, blob)
    }

    fn load_credential(
        &self,
        key_ref: &KeychainRef,
    ) -> Result<Option<CredentialBlob>, owo_ctl::CtlError> {
        self.load_count.fetch_add(1, Ordering::AcqRel);
        self.inner.load_credential(key_ref)
    }

    fn delete_credential(&self, key_ref: &KeychainRef) -> Result<bool, owo_ctl::CtlError> {
        self.inner.delete_credential(key_ref)
    }

    fn has_credential(&self, key_ref: &KeychainRef) -> Result<bool, owo_ctl::CtlError> {
        self.inner.has_credential(key_ref)
    }
}

#[test]
fn tier1_cli_switch_runner_executes_validated_args_and_rolls_back_on_failure(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let db_path = dir.path().join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let (keychain, load_count) = CountingKeychain::new();
    let mut svc = AuthService::new(store, keychain, AuthConfig::default());

    let exec_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let exec_out = Arc::new(std::sync::Mutex::new(SwitchCommandOutput {
        status_code: 0,
        stdout: String::new(),
        stderr: String::new(),
    }));
    let mock_exec = MockSwitchExecutor {
        calls: Arc::clone(&exec_calls),
        next_output: Arc::clone(&exec_out),
    };
    svc.set_switch_executor(Box::new(MockSwitchExecutor {
        calls: Arc::clone(&exec_calls),
        next_output: Arc::clone(&exec_out),
    }));

    assert!(build_tier1_switch_command(AuthProvider::Gh, "work;rm -rf /").is_err());

    for (prov, prof, active) in [
        (AuthProvider::Gh, "personal", true),
        (AuthProvider::Gh, "work", false),
        (AuthProvider::Tailscale, "home", true),
        (AuthProvider::Tailscale, "corp", false),
        (AuthProvider::Aws, "dev", true),
        (AuthProvider::Aws, "staging", false),
        (AuthProvider::Claude, "personal", true),
        (AuthProvider::Claude, "team-pro", false),
    ] {
        let _ = svc.upsert_profile(&UpsertProfileInput {
            host_id: "local".into(),
            provider: prov,
            profile: prof.into(),
            account_label: format!("{}-{prof}", prov.as_str()),
            status: ProfileStatus::Fresh,
            expires_at_unix_ms: None,
            config_dir: None,
            keychain_ref: None,
            metadata: None,
            set_active: active,
        })?;
    }

    // 1. Tier 1 `gh` switch runs `gh auth switch --user work` and activates `work`.
    let gh_ok = svc.switch(&SwitchRequest {
        host_id: Some("local".into()),
        provider: AuthProvider::Gh,
        profile: "work".into(),
        active_sessions: Vec::new(),
        require_immediate: false,
    })?;
    assert!(gh_ok.applied);
    assert_eq!(gh_ok.target_profile, "work");
    assert_eq!(
        mock_exec.recorded_calls().last(),
        Some(&(
            "gh".to_owned(),
            vec![
                "auth".to_owned(),
                "switch".to_owned(),
                "--user".to_owned(),
                "work".to_owned()
            ]
        ))
    );

    // 2. Failing Tier 1 `gh` CLI marks target `NeedsLogin`, keeps `work` active, and redacts any secret in stderr.
    let fake_tok = synthetic_bearer_fixture("CliLeak");
    mock_exec.set_output(1, &format!("auth failed with token {fake_tok}"));
    let gh_fail = svc
        .switch(&SwitchRequest {
            host_id: Some("local".into()),
            provider: AuthProvider::Gh,
            profile: "personal".into(),
            active_sessions: Vec::new(),
            require_immediate: false,
        })
        .err()
        .ok_or("expected CLI switch failure")?;
    assert!(!gh_fail.to_string().contains(&fake_tok));
    let gh_active = svc
        .store()
        .get_active_profile("local", AuthProvider::Gh)?
        .ok_or("active gh")?;
    assert_eq!(gh_active.profile, "work");
    let gh_personal = svc
        .store()
        .get_profile("local", AuthProvider::Gh, "personal")?
        .ok_or("personal gh")?;
    assert_eq!(gh_personal.status, ProfileStatus::NeedsLogin);

    // 3. Tier 1 `tailscale` success transitions through Reconnecting -> Connected.
    mock_exec.set_output(0, "");
    let ts_ok = svc.switch(&SwitchRequest {
        host_id: Some("local".into()),
        provider: AuthProvider::Tailscale,
        profile: "corp".into(),
        active_sessions: Vec::new(),
        require_immediate: false,
    })?;
    assert_eq!(
        ts_ok.tunnel.as_ref().map(|t| t.state),
        Some(TunnelState::Connected)
    );
    assert_eq!(
        mock_exec.recorded_calls().last(),
        Some(&(
            "tailscale".to_owned(),
            vec!["switch".to_owned(), "corp".to_owned()]
        ))
    );

    // 4. Failing Tier 1 `tailscale` marks target NeedsLogin, rolls back active profile to `corp`,
    //    and restores `corp`'s prior `Connected` tunnel state instead of stranding `Disconnected`.
    mock_exec.set_output(1, "tailnet unreachable");
    assert!(svc
        .switch(&SwitchRequest {
            host_id: Some("local".into()),
            provider: AuthProvider::Tailscale,
            profile: "home".into(),
            active_sessions: Vec::new(),
            require_immediate: false,
        })
        .is_err());
    let ts_active = svc
        .store()
        .get_active_profile("local", AuthProvider::Tailscale)?
        .ok_or("active ts")?;
    assert_eq!(ts_active.profile, "corp");
    let ts_home = svc
        .store()
        .get_profile("local", AuthProvider::Tailscale, "home")?
        .ok_or("home ts")?;
    assert_eq!(ts_home.status, ProfileStatus::NeedsLogin);
    let ts_tunnels = svc.store().list_tunnel_states("local")?;
    assert!(ts_tunnels.iter().any(|t| {
        t.provider == AuthProvider::Tailscale
            && t.state == TunnelState::Connected
            && t.target_profile.as_deref() == Some("corp")
    }));

    // 5. Tier 1 `aws` invokes `aws configure list --profile staging`.
    mock_exec.set_output(0, "");
    let aws_ok = svc.switch(&SwitchRequest {
        host_id: Some("local".into()),
        provider: AuthProvider::Aws,
        profile: "staging".into(),
        active_sessions: Vec::new(),
        require_immediate: false,
    })?;
    assert_eq!(
        aws_ok.tunnel.as_ref().map(|t| t.state),
        Some(TunnelState::Connected)
    );
    assert_eq!(
        mock_exec.recorded_calls().last(),
        Some(&(
            "aws".to_owned(),
            vec![
                "configure".to_owned(),
                "list".to_owned(),
                "--profile".to_owned(),
                "staging".to_owned()
            ]
        ))
    );

    // 6. Tier 2 `claude` switch_confirm resolves Keychain env without leaking raw secrets into SQLite/JSON.
    let api_secret = synthetic_api_fixture("HandoffConfirm");
    let _ = svc.store_credential(
        "local",
        AuthProvider::Claude,
        "team-pro",
        &CredentialBlob::from_utf8(api_secret.clone())?,
    )?;
    let pending = svc.switch(&SwitchRequest {
        host_id: Some("local".into()),
        provider: AuthProvider::Claude,
        profile: "team-pro".into(),
        active_sessions: vec!["s-claude-1".into()],
        require_immediate: false,
    })?;
    assert_eq!(pending.status, SwitchStatus::AwaitingConfirmation);
    let handoff_id = pending
        .handoff
        .as_ref()
        .ok_or("expected pending handoff")?
        .handoff_id
        .clone();
    let loads_before = load_count.load(Ordering::Acquire);
    let confirmed = svc.switch_confirm(&SwitchConfirmRequest {
        host_id: Some("local".into()),
        handoff_id,
        approve: true,
    })?;
    assert!(confirmed.applied);
    assert!(
        load_count.load(Ordering::Acquire) > loads_before,
        "switch_confirm(approve=true) must resolve Keychain credential via resolve_child_env"
    );
    let confirmed_json = serde_json::to_string(&confirmed)?;
    assert!(!confirmed_json.contains(&api_secret));
    let db_bytes = fs::read(&db_path)?;
    assert!(
        !db_bytes
            .windows(api_secret.len())
            .any(|w| w == api_secret.as_bytes()),
        "raw secret must never appear in authd.db"
    );
    Ok(())
}

#[test]
fn live_owod_auth_switch_dispatches_ptyd_auth_handoff_and_accepts_probe_reports(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let sock_path = dir.path().join("owod.sock");
    let auth_db = dir.path().join("authd.db");

    let hub = MicrokernelHub::open(HubConfig::in_dir(dir.path()))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let received_handoffs: Arc<std::sync::Mutex<Vec<Map<String, Value>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let ptyd_shutdown = Arc::new(AtomicBool::new(false));
    let ptyd_stop = Arc::clone(&ptyd_shutdown);
    let ptyd_recorded = Arc::clone(&received_handoffs);
    let ptyd_sock = sock_path.clone();
    let ptyd_handle = thread::spawn(move || -> Result<(), String> {
        let (stream, peer) =
            connect_verified(&ptyd_sock, Duration::from_secs(2)).map_err(|e| e.to_string())?;
        let mut client = CtlClient::from_stream(stream, peer);
        let _ = client
            .handshake(&make_hello(PeerRole::Product, "mock-ptyd", Some("ptyd")))
            .map_err(|e| e.to_string())?;
        let reg = json!({
            "service_id": "ptyd",
            "version": "2.0.0",
            "pid": std::process::id(),
            "capabilities": ["state"],
            "abilities": {
                "commands": [{
                    "name": "ptyd.auth_handoff",
                    "description": "mock auth handoff",
                    "input_schema": { "type": "object" },
                    "output_schema": { "type": "object" },
                    "risk_tier": "write",
                    "requires_approval": false,
                    "async_job": false,
                    "idempotent": false,
                    "deprecated": false
                }],
                "events": [],
                "surfaces": [],
                "macro_layers": []
            }
        });
        let reg_map = reg
            .as_object()
            .cloned()
            .ok_or_else(|| "reg object".to_owned())?;
        let _ = client
            .call("service.register", reg_map)
            .map_err(|e| e.to_string())?;
        let mut s = client.into_inner();
        let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
        while !ptyd_stop.load(Ordering::Acquire) {
            match owo_ctl::read_frame(&mut s, MAX_FRAME_BYTES) {
                Ok(owo_ctl::Envelope::Req { id, method, params }) if method == "service.call" => {
                    if params.get("action").and_then(Value::as_str) == Some("auth_handoff") {
                        if let Some(args) = params.get("arguments").and_then(Value::as_object) {
                            if let Ok(mut g) = ptyd_recorded.lock() {
                                g.push(args.clone());
                            }
                        }
                    }
                    let mut ok_res = Map::new();
                    ok_res.insert("ok".to_owned(), Value::Bool(true));
                    let _ = owo_ctl::write_frame(
                        &mut s,
                        &owo_ctl::Envelope::ResOk { id, result: ok_res },
                        MAX_FRAME_BYTES,
                    );
                }
                Ok(owo_ctl::Envelope::Ping { ts_ms }) => {
                    let _ = owo_ctl::write_frame(
                        &mut s,
                        &owo_ctl::Envelope::Pong { ts_ms },
                        MAX_FRAME_BYTES,
                    );
                }
                Ok(_) => {}
                Err(_) => continue,
            }
        }
        Ok(())
    });

    thread::sleep(Duration::from_millis(80));

    let (store, _) = AuthStore::open(&auth_db)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    let _ = svc.upsert_profile(&UpsertProfileInput {
        host_id: "local".into(),
        provider: AuthProvider::Claude,
        profile: "personal".into(),
        account_label: "claude-personal".into(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: Some("/tmp/claude-personal".into()),
        keychain_ref: None,
        metadata: None,
        set_active: true,
    })?;
    let _ = svc.upsert_profile(&UpsertProfileInput {
        host_id: "local".into(),
        provider: AuthProvider::Claude,
        profile: "team-pro".into(),
        account_label: "claude-team".into(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: Some("/tmp/claude-team".into()),
        keychain_ref: None,
        metadata: None,
        set_active: false,
    })?;

    let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), svc)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let daemon_stop = Arc::clone(&shutdown);
    let daemon_handle = thread::spawn(move || daemon.run_until(&daemon_stop));

    let mut cli = connect_client(&sock_path, PeerRole::Client, "test-cli-handoff", None)?;
    let sw_res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "switch",
            "arguments": {
                "host_id": "local",
                "provider": "claude",
                "profile": "team-pro",
                "require_immediate": false
            }
        }))?,
    )?;
    let handoff_id = sw_res
        .get("handoff")
        .and_then(|h| h.get("handoff_id"))
        .and_then(Value::as_str)
        .ok_or("missing handoff_id")?
        .to_owned();

    let confirm_res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "switch_confirm",
            "arguments": {
                "host_id": "local",
                "handoff_id": handoff_id,
                "approve": true
            }
        }))?,
    )?;
    assert_eq!(
        confirm_res.get("applied").and_then(Value::as_bool),
        Some(true)
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if received_handoffs.lock().is_ok_and(|g| !g.is_empty()) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let handoffs = received_handoffs
        .lock()
        .map_err(|_| "lock poisoned")?
        .clone();
    assert_eq!(handoffs.len(), 1);
    assert_eq!(
        handoffs[0].get("provider").and_then(Value::as_str),
        Some("claude")
    );
    assert_eq!(
        handoffs[0].get("target_profile").and_then(Value::as_str),
        Some("team-pro")
    );
    assert_eq!(
        handoffs[0].get("tier").and_then(Value::as_str),
        Some("tier2_handoff")
    );
    assert_eq!(
        handoffs[0].get("config_dir").and_then(Value::as_str),
        Some("/tmp/claude-team")
    );

    let submitted = submit_probe_reports_to_owod(
        &sock_path,
        Duration::from_secs(2),
        "local",
        &[ProbeObservation {
            provider: AuthProvider::Claude,
            profile: "team-pro".into(),
            status: ProfileStatus::Expiring,
            expires_at_unix_ms: Some(1_900_000_000_000),
            is_active: None,
        }],
    )?;
    assert_eq!(submitted.submitted, 1);
    assert!(submitted.failures.is_empty(), "{:?}", submitted.failures);

    let list_after = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "list",
            "arguments": { "host_id": "local" }
        }))?,
    )?;
    let profiles = list_after
        .get("profiles")
        .and_then(Value::as_array)
        .ok_or("profiles array")?;
    assert!(profiles.iter().any(|p| {
        p.get("profile").and_then(Value::as_str) == Some("team-pro")
            && p.get("status").and_then(Value::as_str) == Some("expiring")
    }));

    shutdown.store(true, Ordering::Release);
    ptyd_shutdown.store(true, Ordering::Release);
    server.stop();
    let _ = daemon_handle.join();
    let _ = ptyd_handle.join();
    Ok(())
}

#[test]
fn issue_231_claude_json_probe_and_ephemeral_auth_quota_state_publication(
) -> Result<(), Box<dyn std::error::Error>> {
    use owo_authd::probe::parse_claude_auth_status;
    use owo_ctl::agent_profile::ProviderQuotaReading;

    let now_ms = 1_800_000_000_000;
    let ok_obs = parse_claude_auth_status(
        true,
        r#"{"loggedIn":true,"email":"dev@example.com","expiresAt":"2027-01-15T12:30:00Z"}"#,
        now_ms,
        None,
    );
    assert_eq!(ok_obs.provider, AuthProvider::Claude);
    assert_eq!(ok_obs.profile, "dev@example.com");
    assert_eq!(ok_obs.status, ProfileStatus::Fresh);
    assert!(ok_obs.expires_at_unix_ms.is_some());

    let logged_out = parse_claude_auth_status(true, r#"{"loggedIn":false}"#, now_ms, None);
    assert_eq!(logged_out.status, ProfileStatus::NeedsLogin);

    let dir = TempDir::new()?;
    let (store, _) = AuthStore::open(&dir.path().join("authd.db"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    svc.set_provider_quota(ProviderQuotaReading {
        provider: "agy".into(),
        five_h_pct: Some(12),
        seven_d_pct: Some(29),
        pace_delta_pct: Some(21),
        five_h_resets_at_unix_ms: Some(now_ms + 7_200_000),
        seven_d_resets_at_unix_ms: Some(now_ms + 302_400_000),
        five_h_reset_label: Some("reset 2h 0m".into()),
        seven_d_reset_label: Some("reset 3d 12h".into()),
        updated_unix_ms: now_ms,
    });

    let pubs = svc.build_state_publications()?;
    let quota_pub = pubs
        .iter()
        .find(|p| p.service_id == AUTH_SERVICE_ID && p.key == "quota")
        .ok_or("expected auth:quota StateTable publication")?;
    assert_eq!(
        quota_pub.payload.get("window_5h_pct").and_then(Value::as_u64),
        Some(12)
    );
    assert_eq!(
        quota_pub.payload.get("window_7d_pct").and_then(Value::as_u64),
        Some(29)
    );
    assert_eq!(
        quota_pub
            .payload
            .get("providers")
            .and_then(|p| p.get("agy"))
            .and_then(|a| a.get("pace_delta_pct"))
            .and_then(Value::as_i64),
        Some(21)
    );

    Ok(())
}

fn placeholder_profile(provider: AuthProvider, keychain_ref: Option<&str>) -> UpsertProfileInput {
    UpsertProfileInput {
        host_id: "local".to_owned(),
        provider,
        profile: "default".to_owned(),
        account_label: format!("{}-default", provider.as_str()),
        status: ProfileStatus::NeedsLogin,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: keychain_ref.map(str::to_owned),
        metadata: None,
        set_active: true,
    }
}

#[test]
fn issue_301_tier1_probe_report_upserts_discovered_profiles_and_drops_placeholder(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    svc.upsert_profile(&placeholder_profile(AuthProvider::Gh, None))?;

    // Inactive account first: it must not take the active slot the CLI gives to `octocat`.
    let hubot = svc.report_probe(
        Some("local"),
        AuthProvider::Gh,
        "hubot",
        ProfileStatus::Fresh,
        None,
        Some(false),
    )?;
    assert_eq!(
        (
            hubot.account_label.as_str(),
            hubot.is_active,
            hubot.keychain_ref.as_deref()
        ),
        ("hubot", false, None)
    );
    let octocat = svc.report_probe(
        Some("local"),
        AuthProvider::Gh,
        "octocat",
        ProfileStatus::Fresh,
        None,
        Some(true),
    )?;
    assert!(octocat.is_active);

    let gh: Vec<_> = svc
        .list(Some("local"), false)?
        .profiles
        .into_iter()
        .filter(|p| p.provider == AuthProvider::Gh)
        .map(|p| (p.profile, p.status, p.is_active))
        .collect();
    assert_eq!(
        gh,
        vec![
            ("hubot".to_owned(), ProfileStatus::Fresh, false),
            ("octocat".to_owned(), ProfileStatus::Fresh, true),
        ]
    );

    // A repeat report updates in place, and an outside Tier 1 CLI switch transfers the active slot.
    let again = svc.report_probe(
        Some("local"),
        AuthProvider::Gh,
        "hubot",
        ProfileStatus::Expiring,
        Some(1_900_000_000_000),
        Some(true),
    )?;
    assert_eq!(
        (again.status, again.is_active),
        (ProfileStatus::Expiring, true)
    );
    let octocat_after = svc
        .store()
        .get_profile("local", AuthProvider::Gh, "octocat")?
        .ok_or("octocat after switch")?;
    assert!(!octocat_after.is_active);

    // Logged-out CLI output discovers nothing: unknown Tier 1 profiles keep NOT_FOUND.
    let logged_out = svc.report_probe(
        Some("local"),
        AuthProvider::Tailscale,
        "dev-mac",
        ProfileStatus::NeedsLogin,
        None,
        None,
    );
    assert!(
        matches!(logged_out, Err(AuthError::NotFound(_))),
        "{logged_out:?}"
    );
    // Tier 2/3 providers keep NOT_FOUND for unknown profiles.
    let tier2 = svc.report_probe(
        Some("local"),
        AuthProvider::Claude,
        "ghost",
        ProfileStatus::Fresh,
        None,
        Some(true),
    );
    assert!(matches!(tier2, Err(AuthError::NotFound(_))), "{tier2:?}");

    // A `default` row holding a credential is a real profile and survives discovery.
    svc.upsert_profile(&placeholder_profile(
        AuthProvider::Aws,
        Some("keychain://owo-auth/local-aws-default"),
    ))?;
    let prod = svc.report_probe(
        Some("local"),
        AuthProvider::Aws,
        "prod",
        ProfileStatus::Fresh,
        None,
        None,
    )?;
    assert!(!prod.is_active);
    let aws: Vec<_> = svc
        .list(Some("local"), false)?
        .profiles
        .into_iter()
        .filter(|p| p.provider == AuthProvider::Aws)
        .map(|p| (p.profile, p.is_active))
        .collect();
    assert_eq!(
        aws,
        vec![("default".to_owned(), true), ("prod".to_owned(), false)]
    );
    Ok(())
}

#[test]
fn issue_301_parse_gh_status_reports_each_account_with_cli_active_flag() {
    let out = "github.com\n  \u{2713} Logged in to github.com account octocat (keyring)\n  - Active account: false\n  - Git operations protocol: https\n  \u{2713} Logged in to github.com account hubot (keyring)\n  - Active account: true\n";
    let obs: Vec<_> = parse_gh_status(true, out, 0, Some("default"))
        .into_iter()
        .map(|o| (o.profile, o.status, o.is_active))
        .collect();
    assert_eq!(
        obs,
        vec![
            ("octocat".to_owned(), ProfileStatus::Fresh, Some(false)),
            ("hubot".to_owned(), ProfileStatus::Fresh, Some(true)),
        ]
    );
}

#[test]
fn issue_303_parse_gh_status_reports_single_account_failure_without_poisoning_healthy_accounts() {
    let out = concat!(
        "github.com\n",
        "  \u{2713} Logged in to github.com account octocat (keyring)\n",
        "  - Active account: true\n",
        "  - Git operations protocol: https\n",
        "\n",
        "  X Failed to log in to github.com account hubot (keyring)\n",
        "  - Active account: false\n",
        "  - The token in keyring is invalid.\n",
        "  X Failed to log in to ghe.example.com using token (default)\n",
    );
    let obs: Vec<_> = parse_gh_status(false, out, 0, Some("default"))
        .into_iter()
        .map(|o| (o.profile, o.status, o.is_active))
        .collect();
    assert_eq!(
        obs,
        vec![
            ("octocat".to_owned(), ProfileStatus::Fresh, Some(true)),
            ("hubot".to_owned(), ProfileStatus::NeedsLogin, Some(false)),
        ]
    );
}

#[test]
fn issue_301_live_probe_lands_gh_accounts_and_returns_rejected_reports(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("hub")))?;
    let mut server = HubServer::bind(&sock_path, hub)?;
    let (store, _) = AuthStore::open(&tmp.path().join("authd").join("authd.db"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    svc.upsert_profile(&placeholder_profile(AuthProvider::Gh, None))?;
    let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), svc)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let daemon_stop = Arc::clone(&shutdown);
    let daemon_handle = thread::spawn(move || daemon.run_until(&daemon_stop));

    let gh_out = "github.com\n  \u{2713} Logged in to github.com account octocat (keyring)\n  - Active account: true\n  \u{2713} Logged in to github.com account hubot (keyring)\n  - Active account: false\n";
    let mut obs = parse_gh_status(true, gh_out, 0, Some("default"));
    obs.push(ProbeObservation {
        provider: AuthProvider::Claude,
        profile: "ghost".into(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        is_active: None,
    });
    let outcome = submit_probe_reports_to_owod(&sock_path, Duration::from_secs(2), "local", &obs)?;
    assert_eq!(outcome.submitted, 2);
    assert_eq!(outcome.failures.len(), 1, "{:?}", outcome.failures);
    assert!(
        outcome.failures[0].starts_with("claude/ghost: "),
        "{:?}",
        outcome.failures
    );
    assert!(
        outcome.failures[0].contains("not found"),
        "{:?}",
        outcome.failures
    );

    let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-301", None)?;
    let list = cli.call(
        "service.call",
        to_map(json!({ "service_id": AUTH_SERVICE_ID, "action": "list", "arguments": { "host_id": "local" } }))?,
    )?;
    let gh: Vec<_> = list
        .get("profiles")
        .and_then(Value::as_array)
        .ok_or("profiles array")?
        .iter()
        .filter(|p| p["provider"] == "gh")
        .map(|p| {
            (
                p["profile"].clone(),
                p["status"].clone(),
                p["is_active"].clone(),
            )
        })
        .collect();
    assert_eq!(
        gh,
        vec![
            (json!("hubot"), json!("fresh"), json!(false)),
            (json!("octocat"), json!("fresh"), json!(true)),
        ]
    );

    shutdown.store(true, Ordering::Release);
    server.stop();
    daemon_handle
        .join()
        .map_err(|_| "auth daemon thread panicked")??;
    Ok(())
}

fn write_executable(path: &Path, body: &str) -> Result<(), Box<dyn std::error::Error>> {
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn create_fake_gh_probe_wrapper(
    root: &Path,
) -> Result<(PathBuf, PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let fake_bin = root.join("fake-bin");
    fs::create_dir_all(&fake_bin)?;
    let state_file = root.join("gh-state");
    let call_log = root.join("probe-calls.log");

    // Fake `gh` binary driven by `gh-state` so tests can simulate login, outside switch,
    // single-account failure, and logout deterministically without touching host credentials.
    let fake_gh = fake_bin.join("gh");
    write_executable(
        &fake_gh,
        &format!(
            r#"#!/bin/sh
state="$(cat "{state}" 2>/dev/null || echo logged_out)"
case "$state" in
  two_octocat_active)
    printf 'github.com\n  ✓ Logged in to github.com account octocat (keyring)\n  - Active account: true\n  ✓ Logged in to github.com account hubot (keyring)\n  - Active account: false\n'
    exit 0
    ;;
  two_hubot_active)
    printf 'github.com\n  ✓ Logged in to github.com account octocat (keyring)\n  - Active account: false\n  ✓ Logged in to github.com account hubot (keyring)\n  - Active account: true\n'
    exit 0
    ;;
  hubot_failed_octocat_ok)
    printf 'github.com\n  ✓ Logged in to github.com account octocat (keyring)\n  - Active account: false\n  X Failed to log in to github.com account hubot (keyring)\n  - Active account: true\n  - The token in keyring is invalid.\n'
    exit 1
    ;;
  octocat_failed_hubot_ok)
    printf 'github.com\n  X Failed to log in to github.com account octocat (keyring)\n  - Active account: false\n  - The token in keyring is invalid.\n  ✓ Logged in to github.com account hubot (keyring)\n  - Active account: true\n'
    exit 1
    ;;
  octocat_only)
    printf 'github.com\n  ✓ Logged in to github.com account octocat (keyring)\n  - Active account: true\n'
    exit 0
    ;;
  *)
    printf 'You are not logged into any GitHub hosts. To log in, run: gh auth login\n' >&2
    exit 1
    ;;
esac
"#,
            state = state_file.display(),
        ),
    )?;

    // Wrapper around the real `owo-auth-probe` binary with isolated PATH containing only our
    // fake `gh` (and standard POSIX utilities), recording every invocation.
    let wrapper = root.join("owo-auth-probe-fixture");
    let real_probe = env!("CARGO_BIN_EXE_owo-auth-probe");
    write_executable(
        &wrapper,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
PATH="{bin}:/usr/bin:/bin" exec "{probe}" "$@"
"#,
            log = call_log.display(),
            bin = fake_bin.display(),
            probe = real_probe,
        ),
    )?;

    Ok((wrapper, state_file, call_log))
}

type GhProfileRow = (String, String, bool);

fn query_gh_profiles(
    cli: &mut CtlClient<UnixStream>,
) -> Result<Vec<GhProfileRow>, Box<dyn std::error::Error>> {
    let list = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "list",
            "arguments": { "host_id": "local" }
        }))?,
    )?;
    let profiles = list
        .get("profiles")
        .and_then(Value::as_array)
        .ok_or("profiles array")?;
    let mut out = Vec::new();
    for p in profiles {
        if p.get("provider").and_then(Value::as_str) == Some("gh") {
            let prof = p
                .get("profile")
                .and_then(Value::as_str)
                .ok_or("profile str")?
                .to_owned();
            let status = p
                .get("status")
                .and_then(Value::as_str)
                .ok_or("status str")?
                .to_owned();
            let active = p
                .get("is_active")
                .and_then(Value::as_bool)
                .ok_or("is_active bool")?;
            out.push((prof, status, active));
        }
    }
    Ok(out)
}

fn wait_for_gh_profiles(
    cli: &mut CtlClient<UnixStream>,
    expected: &[(&str, &str, bool)],
    timeout: Duration,
) -> Result<(), Box<dyn std::error::Error>> {
    let want: Vec<(String, String, bool)> = expected
        .iter()
        .map(|(p, s, a)| ((*p).to_owned(), (*s).to_owned(), *a))
        .collect();
    let deadline = std::time::Instant::now() + timeout;
    let mut last = Vec::new();
    while std::time::Instant::now() < deadline {
        last = query_gh_profiles(cli)?;
        if last == want {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(30));
    }
    Err(format!("timed out waiting for gh profiles {want:?}; last observed {last:?}").into())
}

#[test]
fn issue_303_scheduled_probe_runs_at_startup_and_interval_and_tracks_switch_failure_logout(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let db_path = tmp.path().join("authd").join("authd.db");
    let (wrapper, state_file, call_log) = create_fake_gh_probe_wrapper(tmp.path())?;
    fs::write(&state_file, "two_octocat_active")?;

    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("hub")))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-303-sched", None)?;
    let _ = cli.call(
        "config.set",
        to_map(json!({
            "entries": [
                { "key": "auth.enabled_providers", "value": ["gh"] }
            ]
        }))?,
    )?;

    let (store, _) = AuthStore::open(&db_path)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    svc.upsert_profile(&placeholder_profile(AuthProvider::Gh, None))?;
    let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), svc)?;
    daemon.set_probe_schedule(ProbeSchedule::with_helper(
        Duration::from_millis(120),
        wrapper,
        Duration::from_secs(5),
    ));

    let shutdown = Arc::new(AtomicBool::new(false));
    let daemon_stop = Arc::clone(&shutdown);
    let daemon_handle = thread::spawn(move || daemon.run_until(&daemon_stop));

    // 1. Startup probe discovers both accounts, drops placeholder, and updates authd.db.
    wait_for_gh_profiles(
        &mut cli,
        &[("hubot", "fresh", false), ("octocat", "fresh", true)],
        Duration::from_secs(5),
    )?;
    let calls_after_startup = fs::read_to_string(&call_log)?.lines().count();
    assert!(calls_after_startup >= 1);

    // 2. Outside `gh auth switch`: next interval probe transfers `is_active` to `hubot`.
    fs::write(&state_file, "two_hubot_active")?;
    wait_for_gh_profiles(
        &mut cli,
        &[("hubot", "fresh", true), ("octocat", "fresh", false)],
        Duration::from_secs(5),
    )?;

    // 3. Single account failure: only `hubot` becomes `needs_login`; `octocat` stays `fresh`.
    fs::write(&state_file, "hubot_failed_octocat_ok")?;
    wait_for_gh_profiles(
        &mut cli,
        &[("hubot", "needs_login", true), ("octocat", "fresh", false)],
        Duration::from_secs(5),
    )?;

    // 4. Outside `gh auth logout`: both accounts become `needs_login` within one interval.
    fs::write(&state_file, "logged_out")?;
    wait_for_gh_profiles(
        &mut cli,
        &[
            ("hubot", "needs_login", false),
            ("octocat", "needs_login", false),
        ],
        Duration::from_secs(5),
    )?;

    // 5. Outside `gh auth login`: `octocat` returns to `fresh` + active; `hubot` stays `needs_login`.
    fs::write(&state_file, "octocat_only")?;
    wait_for_gh_profiles(
        &mut cli,
        &[("hubot", "needs_login", false), ("octocat", "fresh", true)],
        Duration::from_secs(5),
    )?;

    let total_calls = fs::read_to_string(&call_log)?.lines().count();
    assert!(
        total_calls >= 5,
        "expected startup + interval helper runs, got {total_calls}"
    );

    shutdown.store(true, Ordering::Release);
    daemon_handle
        .join()
        .map_err(|_| "auth daemon thread panicked")??;
    server.stop();

    // Verify changes persisted durably in `authd.db`.
    let (reopened, _) = AuthStore::open(&db_path)?;
    let persisted: Vec<_> = reopened
        .list_profiles("local")?
        .into_iter()
        .filter(|p| p.provider == AuthProvider::Gh)
        .map(|p| (p.profile, p.status, p.is_active))
        .collect();
    assert_eq!(
        persisted,
        vec![
            ("hubot".to_owned(), ProfileStatus::NeedsLogin, false),
            ("octocat".to_owned(), ProfileStatus::Fresh, true),
        ]
    );
    Ok(())
}

#[test]
fn issue_303_auth_probe_invokes_helper_for_tier1_and_reports_failures_and_timeouts(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let db_path = tmp.path().join("authd").join("authd.db");
    let (wrapper, state_file, call_log) = create_fake_gh_probe_wrapper(tmp.path())?;
    fs::write(&state_file, "two_octocat_active")?;

    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("hub")))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let (store, _) = AuthStore::open(&db_path)?;
    let cfg = AuthConfig::from_provider_names(["gh", "gemini"], true)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), cfg);
    svc.upsert_profile(&placeholder_profile(AuthProvider::Gh, None))?;
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".into()),
        provider: AuthProvider::Gemini,
        profile: "prod".into(),
        account_label: Some("gemini-prod".into()),
        config_dir: None,
        expires_at_unix_ms: None,
        status: Some(ProfileStatus::Fresh),
        set_active: Some(true),
        metadata: None,
        credential: Some(CredentialBlob::from_utf8(synthetic_api_fixture("Tier2"))?),
    })?;
    svc.set_probe_runner(Box::new(HelperProbeRunner::with_helper(
        wrapper,
        Duration::from_secs(5),
    )));

    let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), svc)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let daemon_stop = Arc::clone(&shutdown);
    let daemon_handle = thread::spawn(move || daemon.run_until(&daemon_stop));

    let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-303-probe", None)?;

    // 1. `auth.probe` on Tier 1 `gh` invokes helper (no deadlock over owod.sock!) and reflects
    //    real CLI state instead of `evaluate_local_probe`'s Keychain-only `needs_login`.
    let probe1 = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "probe",
            "arguments": { "host_id": "local", "provider": "gh" }
        }))?,
    )?;
    assert_eq!(probe1.get("probed_count").and_then(Value::as_u64), Some(2));
    assert_eq!(
        query_gh_profiles(&mut cli)?,
        vec![
            ("hubot".to_owned(), "fresh".to_owned(), false),
            ("octocat".to_owned(), "fresh".to_owned(), true),
        ]
    );

    // 2. Flip CLI state to single-account failure + active switch -> `auth.probe` reflects both.
    fs::write(&state_file, "octocat_failed_hubot_ok")?;
    let probe2 = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "probe",
            "arguments": { "host_id": "local", "provider": "gh" }
        }))?,
    )?;
    assert_eq!(probe2.get("probed_count").and_then(Value::as_u64), Some(2));
    assert_eq!(
        query_gh_profiles(&mut cli)?,
        vec![
            ("hubot".to_owned(), "fresh".to_owned(), true),
            ("octocat".to_owned(), "needs_login".to_owned(), false),
        ]
    );

    // 3. Tier 2 `gemini` still uses local Keychain evaluation without invoking the CLI helper.
    let calls_before_tier2 = fs::read_to_string(&call_log)?.lines().count();
    let probe_tier2 = cli.call(
        "service.call",
        to_map(json!({
            "service_id": AUTH_SERVICE_ID,
            "action": "probe",
            "arguments": { "host_id": "local", "provider": "gemini" }
        }))?,
    )?;
    assert_eq!(
        probe_tier2.get("probed_count").and_then(Value::as_u64),
        Some(1)
    );
    let gemini_status = probe_tier2["results"][0]["status"].as_str();
    assert_eq!(gemini_status, Some("fresh"));
    assert_eq!(
        fs::read_to_string(&call_log)?.lines().count(),
        calls_before_tier2
    );

    shutdown.store(true, Ordering::Release);
    daemon_handle
        .join()
        .map_err(|_| "auth daemon thread panicked")??;
    server.stop();

    // 4. Failing helper returns sanitized CommandFailed (never leaks secret stderr or clobbers DB).
    let (store_err, _) = AuthStore::open(&db_path)?;
    let mut err_svc = AuthService::new(
        store_err,
        MemoryKeychainBackend::new(),
        AuthConfig::from_provider_names(["gh"], true)?,
    );
    let redaction_marker = synthetic_bearer_fixture("ProbeStderr");
    let failing_helper = tmp.path().join("failing-probe");
    write_executable(
        &failing_helper,
        &format!("#!/bin/sh\necho 'boom {redaction_marker}' >&2\nexit 1\n"),
    )?;
    err_svc.set_probe_runner(Box::new(HelperProbeRunner::with_helper(
        failing_helper,
        Duration::from_secs(2),
    )));
    let fail_res = err_svc.probe(&ProbeRequest {
        host_id: Some("local".into()),
        provider: Some(AuthProvider::Gh),
        profile: None,
    });
    match fail_res {
        Err(AuthError::CommandFailed { command, details }) => {
            assert_eq!(command, "owo-auth-probe");
            assert!(
                !details.contains(&redaction_marker),
                "probe stderr marker leaked into CommandFailed details"
            );
            assert!(
                details.contains("redacted"),
                "expected redacted marker in CommandFailed details"
            );
        }
        other => {
            return Err(format!(
                "expected CommandFailed, got {:?}",
                other.err().map(|e| e.error_code())
            )
            .into());
        }
    }
    let hubot_preserved = err_svc
        .store()
        .get_profile("local", AuthProvider::Gh, "hubot")?
        .ok_or("hubot preserved")?;
    assert_eq!(hubot_preserved.status, ProfileStatus::Fresh);

    // 5. Hanging helper is terminated cleanly at bounded timeout.
    let hanging_helper = tmp.path().join("hanging-probe");
    write_executable(&hanging_helper, "#!/bin/sh\nsleep 10\n")?;
    err_svc.set_probe_runner(Box::new(HelperProbeRunner::with_helper(
        hanging_helper,
        Duration::from_millis(300),
    )));
    let started = std::time::Instant::now();
    let timeout_res = err_svc.probe(&ProbeRequest {
        host_id: Some("local".into()),
        provider: Some(AuthProvider::Gh),
        profile: None,
    });
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "timeout took too long: {:?}",
        started.elapsed()
    );
    match timeout_res {
        Err(AuthError::CommandFailed { details, .. }) => {
            assert!(
                details.to_ascii_lowercase().contains("timed out"),
                "expected timeout detail from hanging probe helper"
            );
        }
        other => {
            return Err(format!(
                "expected timeout CommandFailed, got {:?}",
                other.err().map(|e| e.error_code())
            )
            .into());
        }
    }
    Ok(())
}

#[test]
fn issue_303_authd_serve_binary_wires_scheduled_probe_and_auth_probe(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let db_path = tmp.path().join("authd").join("authd.db");
    let (wrapper, state_file, _call_log) = create_fake_gh_probe_wrapper(tmp.path())?;
    fs::write(&state_file, "two_octocat_active")?;

    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("hub")))?;
    let mut server = HubServer::bind(&sock_path, hub)?;
    let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-303-bin", None)?;
    let _ = cli.call(
        "config.set",
        to_map(json!({
            "entries": [
                { "key": "auth.enabled_providers", "value": ["gh"] }
            ]
        }))?,
    )?;

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_owo-authd"))
        .args([
            "--serve",
            "--socket",
            &sock_path.to_string_lossy(),
            "--db",
            &db_path.to_string_lossy(),
        ])
        .env("OWO_AUTH_PROBE_INTERVAL_MS", "150")
        .env("OWO_AUTH_PROBE_HELPER", &wrapper)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()?;

    let test_result = (|| -> Result<(), Box<dyn std::error::Error>> {
        // Wait for service registration + startup probe to land accounts.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(profiles) = query_gh_profiles(&mut cli) {
                if profiles
                    == vec![
                        ("hubot".to_owned(), "fresh".to_owned(), false),
                        ("octocat".to_owned(), "fresh".to_owned(), true),
                    ]
                {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(40));
        }
        assert_eq!(
            query_gh_profiles(&mut cli)?,
            vec![
                ("hubot".to_owned(), "fresh".to_owned(), false),
                ("octocat".to_owned(), "fresh".to_owned(), true),
            ]
        );

        // Outside `gh auth switch` -> `auth.probe` immediately reflects it via wired HelperProbeRunner.
        fs::write(&state_file, "two_hubot_active")?;
        let probe = cli.call(
            "service.call",
            to_map(json!({
                "service_id": AUTH_SERVICE_ID,
                "action": "probe",
                "arguments": { "host_id": "local", "provider": "gh" }
            }))?,
        )?;
        assert_eq!(probe.get("probed_count").and_then(Value::as_u64), Some(2));
        assert_eq!(
            query_gh_profiles(&mut cli)?,
            vec![
                ("hubot".to_owned(), "fresh".to_owned(), true),
                ("octocat".to_owned(), "fresh".to_owned(), false),
            ]
        );
        Ok(())
    })();

    let _ = child.kill();
    let _ = child.wait();
    server.stop();
    test_result
}

#[test]
fn issue_335_failed_tier1_tunnel_switch_restores_prior_tunnel_record_and_clears_alert(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let db_path = dir.path().join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    let exec_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let exec_out = Arc::new(std::sync::Mutex::new(SwitchCommandOutput {
        status_code: 0,
        stdout: String::new(),
        stderr: String::new(),
    }));
    let mock_exec = MockSwitchExecutor {
        calls: Arc::clone(&exec_calls),
        next_output: Arc::clone(&exec_out),
    };
    svc.set_switch_executor(Box::new(MockSwitchExecutor {
        calls: Arc::clone(&exec_calls),
        next_output: Arc::clone(&exec_out),
    }));

    for (prov, prof, active) in [
        (AuthProvider::Tailscale, "corp", true),
        (AuthProvider::Tailscale, "home", false),
        (AuthProvider::Aws, "dev", true),
        (AuthProvider::Aws, "staging", false),
    ] {
        let _ = svc.upsert_profile(&UpsertProfileInput {
            host_id: "local".into(),
            provider: prov,
            profile: prof.into(),
            account_label: format!("{}-{prof}", prov.as_str()),
            status: ProfileStatus::Fresh,
            expires_at_unix_ms: None,
            config_dir: None,
            keychain_ref: None,
            metadata: None,
            set_active: active,
        })?;
    }

    // Establish an explicit Connected tunnel on `corp`.
    mock_exec.set_output(0, "");
    let connected = svc.switch(&SwitchRequest {
        host_id: Some("local".into()),
        provider: AuthProvider::Tailscale,
        profile: "corp".into(),
        active_sessions: Vec::new(),
        require_immediate: false,
    })?;
    assert_eq!(
        connected.tunnel.as_ref().map(|t| t.state),
        Some(TunnelState::Connected)
    );

    // Fail switching to `home` with ANSI escape codes, tabs, and >256 UTF-8 bytes in stderr:
    // sanitize_cli_failure must normalize control chars & byte length so rollback never strands Reconnecting.
    let noisy_stderr = format!(
        "\x1b[31mtailnet\tunreachable:\x1b[0m {}",
        "é".repeat(160)
    );
    mock_exec.set_output(1, &noisy_stderr);
    assert!(svc
        .switch(&SwitchRequest {
            host_id: Some("local".into()),
            provider: AuthProvider::Tailscale,
            profile: "home".into(),
            active_sessions: Vec::new(),
            require_immediate: false,
        })
        .is_err());

    let active_ts = svc
        .store()
        .get_active_profile("local", AuthProvider::Tailscale)?
        .ok_or("missing active tailscale profile")?;
    assert_eq!(active_ts.profile, "corp");
    let failed_home = svc
        .store()
        .get_profile("local", AuthProvider::Tailscale, "home")?
        .ok_or("missing home profile")?;
    assert_eq!(failed_home.status, ProfileStatus::NeedsLogin);
    let ts_tunnel = svc
        .store()
        .get_tunnel_state("local", AuthProvider::Tailscale)?
        .ok_or("missing tailscale tunnel state")?;
    assert_eq!(ts_tunnel.state, TunnelState::Connected);
    assert_eq!(ts_tunnel.target_profile.as_deref(), Some("corp"));

    // Fail switching `aws` from initial `dev` (no prior tunnel row) to `staging`: must restore Connected for `dev`.
    mock_exec.set_output(1, "sso session expired");
    assert!(svc
        .switch(&SwitchRequest {
            host_id: Some("local".into()),
            provider: AuthProvider::Aws,
            profile: "staging".into(),
            active_sessions: Vec::new(),
            require_immediate: false,
        })
        .is_err());
    let aws_tunnel = svc
        .store()
        .get_tunnel_state("local", AuthProvider::Aws)?
        .ok_or("missing aws tunnel state")?;
    assert_eq!(aws_tunnel.state, TunnelState::Connected);
    assert_eq!(aws_tunnel.target_profile.as_deref(), Some("dev"));

    let pubs = svc.build_state_publications()?;
    let host_pub = pubs
        .iter()
        .find(|p| p.key == "host.local")
        .ok_or("missing host.local publication")?;
    assert_eq!(host_pub.summary_state, Some(SummaryState::Happy));

    // Failing to re-switch onto the already-active profile (no other prior profile to roll back to)
    // must keep the tunnel Disconnected and raise SummaryState::Alert.
    mock_exec.set_output(1, "active profile rejected");
    assert!(svc
        .switch(&SwitchRequest {
            host_id: Some("local".into()),
            provider: AuthProvider::Tailscale,
            profile: "corp".into(),
            active_sessions: Vec::new(),
            require_immediate: false,
        })
        .is_err());
    let ts_after_same = svc
        .store()
        .get_tunnel_state("local", AuthProvider::Tailscale)?
        .ok_or("missing tailscale tunnel after same-profile failure")?;
    assert_eq!(ts_after_same.state, TunnelState::Disconnected);
    let pubs_after = svc.build_state_publications()?;
    let host_pub_after = pubs_after
        .iter()
        .find(|p| p.key == "host.local")
        .ok_or("missing host.local publication after same-profile failure")?;
    assert_eq!(host_pub_after.summary_state, Some(SummaryState::Alert));
    Ok(())
}

#[test]
fn issue_335_workspace_refresh_clears_failed_and_stale_for_non_git_and_disabled_gh(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let non_git_workspace = dir.path().join("new-folder-preset");
    fs::create_dir_all(&non_git_workspace)?;
    let db_path = dir.path().join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let mut svc = AuthService::new(
        store,
        MemoryKeychainBackend::new(),
        AuthConfig::from_provider_names(["gh"], true)?,
    );
    // Point workspace refresh at the real `owo-auth-probe` binary with empty PATH so no host CLI runs.
    let probe_bin = env!("CARGO_BIN_EXE_owo-auth-probe");
    let wrapper = dir.path().join("probe-no-path");
    write_executable(
        &wrapper,
        &format!("#!/bin/sh\nPATH=/nonexistent exec \"{probe_bin}\" \"$@\"\n"),
    )?;
    svc.set_workspace_helper(wrapper, Duration::from_secs(5));

    let run_refresh = |service: &mut AuthService<MemoryKeychainBackend>,
                       cwd: &std::path::Path|
     -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
        let (started, _) = service.dispatch_action("workspace_refresh", json!({ "cwd": cwd }))?;
        assert_eq!(started.get("refreshing"), Some(&Value::Bool(true)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (status, _) =
                service.dispatch_action("workspace_status", json!({ "cwd": cwd }))?;
            if status.get("refreshing") == Some(&Value::Bool(false)) {
                return Ok(status);
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!("timed out waiting for workspace_refresh in {}", cwd.display()).into());
            }
            thread::sleep(Duration::from_millis(25));
        }
    };

    let final_status = run_refresh(&mut svc, &non_git_workspace)?;
    assert_eq!(final_status.get("failed"), Some(&Value::Bool(false)));
    assert_eq!(final_status.get("stale"), Some(&Value::Bool(false)));
    assert!(final_status
        .get("updated_unix_ms")
        .and_then(Value::as_u64)
        .is_some());
    assert_eq!(final_status.get("tickets"), Some(&json!([])));

    // Also test a git directory when `gh` provider is disabled: must NOT fail or stay stale.
    let git_workspace = dir.path().join("git-repo-disabled-gh");
    fs::create_dir_all(git_workspace.join(".git"))?;
    svc.set_config(AuthConfig::from_provider_names::<[&str; 0], &str>([], true)?);
    let disabled_status = run_refresh(&mut svc, &git_workspace)?;
    assert_eq!(disabled_status.get("failed"), Some(&Value::Bool(false)));
    assert_eq!(disabled_status.get("stale"), Some(&Value::Bool(false)));
    assert_eq!(disabled_status.get("tickets"), Some(&json!([])));

    // Actual `gh` CLI failure in a git repo with `gh` enabled must still report failed/stale.
    let failing_git_workspace = dir.path().join("git-repo-gh-error");
    fs::create_dir_all(failing_git_workspace.join(".git"))?;
    svc.set_config(AuthConfig::from_provider_names(["gh"], true)?);
    let err_status = run_refresh(&mut svc, &failing_git_workspace)?;
    assert_eq!(err_status.get("failed"), Some(&Value::Bool(true)));
    assert_eq!(err_status.get("stale"), Some(&Value::Bool(true)));
    Ok(())
}

#[test]
fn issue_335_tier2_tier3_handoff_delivers_keychain_env_cleans_stale_files_and_surfaces_errors(
) -> Result<(), Box<dyn std::error::Error>> {
    use owo_authd::handoff::{
        is_non_empty_handoff_file, wait_for_handoff_files, HandoffDispatchRequest,
        DEFAULT_HANDOFF_GRACE_TIMEOUT,
    };
    use owo_authd::service::HandoffDispatcher;

    #[derive(Default)]
    struct RecordedDispatch {
        env_var_name: Option<String>,
        child_env_matched: bool,
        profile_env: Vec<(String, String)>,
        grace_timeout: Duration,
        handoff_files_existed_before_prompt: Vec<bool>,
    }

    struct RecordingDispatcher {
        expected_val: String,
        fail_with: Arc<std::sync::Mutex<Option<String>>>,
        records: Arc<std::sync::Mutex<Vec<RecordedDispatch>>>,
    }

    impl HandoffDispatcher for RecordingDispatcher {
        fn dispatch_handoff(&self, req: &HandoffDispatchRequest) -> Result<(), AuthError> {
            let injected_err = self
                .fail_with
                .lock()
                .map_err(|_| AuthError::LockPoisoned)?
                .clone();
            if let Some(msg) = injected_err {
                return Err(AuthError::CommandFailed {
                    command: "ptyd.auth_handoff".to_owned(),
                    details: msg,
                });
            }
            // Verify direct in-memory child env injection via `/usr/bin/env`.
            let mut cmd = std::process::Command::new("/usr/bin/env");
            cmd.env_clear();
            req.apply_child_env(&mut cmd)?;
            let out = cmd
                .output()
                .map_err(|err| AuthError::InvalidParams(err.to_string()))?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let matched = req.keychain_env_var().is_some_and(|var| {
                stdout
                    .lines()
                    .any(|line| line == format!("{var}={}", self.expected_val))
            });
            let existed = req.handoff_files.iter().map(|p| p.exists()).collect();
            let mut guard = self.records.lock().map_err(|_| AuthError::LockPoisoned)?;
            guard.push(RecordedDispatch {
                env_var_name: req.keychain_env_var().map(str::to_owned),
                child_env_matched: matched,
                profile_env: req.profile_env.clone(),
                grace_timeout: req.grace_timeout,
                handoff_files_existed_before_prompt: existed,
            });
            Ok(())
        }
    }

    let dir = TempDir::new()?;
    let db_path = dir.path().join("authd.db");
    let scratch_dir = dir.path().join("handoff-scratch");
    let (store, _) = AuthStore::open(&db_path)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    assert_eq!(svc.handoff_grace_timeout(), DEFAULT_HANDOFF_GRACE_TIMEOUT);
    assert!(svc
        .set_handoff_grace_timeout(Duration::from_millis(50))
        .is_err());
    svc.set_handoff_grace_timeout(Duration::from_secs(12))?;
    assert_eq!(svc.handoff_grace_timeout(), Duration::from_secs(12));
    svc.set_handoff_scratch_dir(scratch_dir.clone());

    let fixture_val = synthetic_api_fixture("Tier23Delivery");
    let fail_with: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let records: Arc<std::sync::Mutex<Vec<RecordedDispatch>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    svc.set_handoff_dispatcher(Box::new(RecordingDispatcher {
        expected_val: fixture_val.clone(),
        fail_with: Arc::clone(&fail_with),
        records: Arc::clone(&records),
    }));

    // Register Claude (Tier 2) and Codex (Tier 3) profiles with config_dir + Keychain credentials.
    for (prov, prof, dir_hint, active) in [
        (AuthProvider::Claude, "personal", "/tmp/claude-personal", true),
        (AuthProvider::Claude, "team-pro", "/tmp/claude-team", false),
        (AuthProvider::Codex, "personal", "/tmp/codex-personal", true),
        (AuthProvider::Codex, "corp", "/tmp/codex-corp", false),
    ] {
        let _ = svc.upsert_profile(&UpsertProfileInput {
            host_id: "local".into(),
            provider: prov,
            profile: prof.into(),
            account_label: format!("{}-{prof}", prov.as_str()),
            status: ProfileStatus::Fresh,
            expires_at_unix_ms: None,
            config_dir: Some(dir_hint.into()),
            keychain_ref: None,
            metadata: None,
            set_active: active,
        })?;
    }
    let _ = svc.store_credential(
        "local",
        AuthProvider::Claude,
        "team-pro",
        &CredentialBlob::from_utf8(fixture_val.clone())?,
    )?;
    let _ = svc.store_credential(
        "local",
        AuthProvider::Codex,
        "corp",
        &CredentialBlob::from_utf8(fixture_val.clone())?,
    )?;

    // Plant a stale pre-existing `handoff-ses_claude_01.md` from a previous switch.
    fs::create_dir_all(&scratch_dir)?;
    let stale_file = scratch_dir.join("handoff-ses_claude_01.md");
    fs::write(&stale_file, "# old switch notes\n")?;
    assert!(is_non_empty_handoff_file(&stale_file)?);

    // 1. Confirm-gated Tier 2 switch: when dispatcher fails (ResErr), error is surfaced & redacted
    //    and active profile + pending handoff remain intact for retry.
    let pending = svc.switch(&SwitchRequest {
        host_id: Some("local".into()),
        provider: AuthProvider::Claude,
        profile: "team-pro".into(),
        active_sessions: vec!["ses_claude_01".into()],
        require_immediate: false,
    })?;
    let handoff_id = pending
        .handoff
        .as_ref()
        .ok_or("missing pending handoff")?
        .handoff_id
        .clone();

    *fail_with.lock().map_err(|_| "fail_with lock poisoned")? =
        Some(format!("ptyd rejected with {fixture_val}"));
    let failed_confirm = svc.switch_confirm(&SwitchConfirmRequest {
        host_id: Some("local".into()),
        handoff_id: handoff_id.clone(),
        approve: true,
    });
    match failed_confirm {
        Err(AuthError::CommandFailed { command, details }) => {
            assert_eq!(command, "ptyd.auth_handoff");
            assert!(!details.contains(&fixture_val));
            assert!(details.contains("redacted"));
        }
        other => {
            return Err(format!(
                "expected CommandFailed on handoff error, got {:?}",
                other.err().map(|e| e.error_code())
            )
            .into());
        }
    }
    // Active profile must still be `personal` and handoff still `PendingConfirm`.
    assert_eq!(
        svc.store()
            .get_active_profile("local", AuthProvider::Claude)?
            .map(|p| p.profile)
            .as_deref(),
        Some("personal")
    );

    // 2. Clear injected failure and retry confirm: stale file is cleaned before prompting,
    //    resolved Keychain env + CLAUDE_CONFIG_DIR are injected into child env, and DB stays secret-free.
    fs::write(&stale_file, "# stale again before retry\n")?;
    *fail_with.lock().map_err(|_| "fail_with lock poisoned")? = None;
    let confirmed = svc.switch_confirm(&SwitchConfirmRequest {
        host_id: Some("local".into()),
        handoff_id,
        approve: true,
    })?;
    assert!(confirmed.applied);
    assert!(!stale_file.exists());

    // Wait helper must not return in 0ms now that stale file was removed.
    let empty_wait = wait_for_handoff_files(
        std::slice::from_ref(&stale_file),
        Duration::from_millis(40),
        Some(Duration::from_millis(10)),
    )?;
    assert!(empty_wait.timed_out);
    assert!(empty_wait.elapsed >= Duration::from_millis(30));

    // 3. Auto-confirm Tier 3 (`codex`) switch (`auth.switch_confirm = false`) delivers OPENAI_API_KEY + CODEX_HOME.
    svc.set_config(AuthConfig::from_provider_names(["claude", "codex"], false)?);
    let codex_res = svc.switch(&SwitchRequest {
        host_id: Some("local".into()),
        provider: AuthProvider::Codex,
        profile: "corp".into(),
        active_sessions: vec!["ses_codex_01".into()],
        require_immediate: false,
    })?;
    assert!(codex_res.applied);

    let recorded = records
        .lock()
        .map_err(|_| "records lock poisoned")?;
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].env_var_name.as_deref(), Some("ANTHROPIC_API_KEY"));
    assert!(recorded[0].child_env_matched);
    assert!(recorded[0]
        .profile_env
        .iter()
        .any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && v == "/tmp/claude-team"));
    assert_eq!(recorded[0].grace_timeout, Duration::from_secs(12));
    assert_eq!(recorded[0].handoff_files_existed_before_prompt, vec![false]);

    assert_eq!(recorded[1].env_var_name.as_deref(), Some("OPENAI_API_KEY"));
    assert!(recorded[1].child_env_matched);
    assert!(recorded[1]
        .profile_env
        .iter()
        .any(|(k, v)| k == "CODEX_HOME" && v == "/tmp/codex-corp"));
    drop(recorded);

    let summary = svc
        .last_handoff_summary()
        .ok_or("missing last_handoff_summary")?;
    assert_eq!(summary.keychain_env_var.as_deref(), Some("OPENAI_API_KEY"));
    assert_eq!(summary.grace_timeout_ms, 12_000);

    // Neither JSON outputs nor SQLite may contain the raw credential fixture.
    assert!(!serde_json::to_string(&confirmed)?.contains(&fixture_val));
    assert!(!serde_json::to_string(&codex_res)?.contains(&fixture_val));
    let db_bytes = fs::read(&db_path)?;
    assert!(!db_bytes
        .windows(fixture_val.len())
        .any(|w| w == fixture_val.as_bytes()));
    Ok(())
}

#[test]
fn authd_db_v1_to_v2_migration_preserves_rows_and_creates_pre_v2_backup(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("products").join("authd").join("authd.db");

    // Verify embedded owo-component.json sqlite_dbs schema_version matches AUTHD_DB_SCHEMA_VERSION.
    let manifest = owo_authd::validate_component_manifest(owo_authd::COMPONENT_MANIFEST_JSON)?;
    let db_schema_ver = manifest
        .get("storage")
        .and_then(|s| s.get("sqlite_dbs"))
        .and_then(|a| a.get(0))
        .and_then(|d| d.get("schema_version"))
        .and_then(serde_json::Value::as_u64);
    assert_eq!(
        db_schema_ver,
        Some(u64::from(owo_authd::AUTHD_DB_SCHEMA_VERSION))
    );

    // 1. Seed a real v1 authd.db with existing profile metadata.
    let v1_only = &authd_db_migrations()[..1];
    let (mut store_v1, out_v1) = AuthStore::open_with_migrations(&db_path, v1_only)?;
    assert_eq!(out_v1.current_version, 1);
    store_v1.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: AuthProvider::Gh,
        profile: "existing".to_owned(),
        account_label: "octocat".to_owned(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: true,
    })?;
    drop(store_v1);

    // 2. Open with current v3 binary -> triggers CHARTER §10.3 pre-v3 VACUUM INTO backup.
    let (mut store_v3, out_v3) = AuthStore::open(&db_path)?;
    assert_eq!(out_v3.previous_version, 1);
    assert_eq!(out_v3.current_version, 3);
    assert_eq!(out_v3.applied_versions, vec![2, 3]);
    let bak = pre_migration_backup_path(&db_path, 3);
    assert_eq!(out_v3.pre_migration_backup, Some(bak.clone()));
    assert!(bak.exists());
    assert_eq!(fs::metadata(&bak)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(read_sqlite_header_user_version(&bak)?, 1);
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 3);

    let versions_path = db_path
        .parent()
        .ok_or("missing parent")?
        .join(owo_authd::DB_VERSIONS_FILENAME);
    let versions_raw = fs::read_to_string(&versions_path)?;
    assert!(versions_raw.contains("\"user_version\": 3"));
    assert!(versions_raw.contains("authd.db.pre-v3.bak"));

    // 3. Existing v1 rows are preserved and new host_permissions + metadata_json work immediately.
    let profiles = store_v3.list_profiles("local")?;
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].profile, "existing");
    assert!(profiles[0].metadata.is_empty());

    let perms = store_v3.upsert_host_permissions_batch(
        "local",
        "dev.owo.mux",
        &[owo_authd::PermReportEntry {
            permission: "accessibility".to_owned(),
            status: owo_authd::TccStatus::Granted,
        }],
    )?;
    assert_eq!(perms.len(), 1);
    assert_eq!(perms[0].status, owo_authd::TccStatus::Granted);
    Ok(())
}

#[test]
fn perm_audit_security_framework_detects_adhoc_tampered_and_team_dr(
) -> Result<(), Box<dyn std::error::Error>> {
    use owo_authd::{
        evaluate_dr_stability, BundleSigningInspection, PermAuditRequest, PermGuideRequest,
        PermListRequest, PermReportEntry, PermReportRequest, TccStatus,
        STATE_KEY_PERMISSIONS_LOCAL,
    };

    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    // Build a real ad-hoc signed .app bundle on macOS and audit via in-process Security.framework FFI.
    let app_dir = tmp.path().join("OwO Mux.app");
    let macos_dir = app_dir.join("Contents").join("MacOS");
    fs::create_dir_all(&macos_dir)?;
    fs::write(
        app_dir.join("Contents").join("Info.plist"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.owo.mux</string>
  <key>CFBundleExecutable</key><string>stub</string>
  <key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
"#,
    )?;
    let bin = macos_dir.join("stub");
    fs::copy("/usr/bin/true", &bin)?;
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
    let sign_status = std::process::Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", "--identifier", "dev.owo.mux", "--"])
        .arg(&app_dir)
        .status()?;
    assert!(sign_status.success(), "codesign ad-hoc fixture failed");

    // Pre-report a granted permission so we verify DR audit propagates dr_stable without clobbering status.
    svc.perm_report(PermReportRequest {
        host_id: Some("local".into()),
        bundle_id: "dev.owo.mux".into(),
        permission: None,
        status: None,
        permissions: Some(vec![PermReportEntry {
            permission: "accessibility".into(),
            status: TccStatus::Granted,
        }]),
    })?;

    let adhoc_res = svc.perm_audit(&PermAuditRequest {
        host_id: Some("local".into()),
        bundle_paths: Some(vec![app_dir.to_string_lossy().into_owned()]),
        expected_team_id: None,
    })?;
    assert_eq!(adhoc_res.audited_count, 1);
    assert_eq!(adhoc_res.stable_count, 0);
    assert_eq!(adhoc_res.unstable_count, 1);
    let b = &adhoc_res.bundles[0];
    assert_eq!(b.bundle_id, "dev.owo.mux");
    assert!(b.signature_valid);
    assert!(b.is_adhoc);
    assert!(!b.dr_stable);
    assert!(b.cdhash.as_deref().is_some_and(|s| !s.is_empty()));
    assert!(b.issues.iter().any(|i| i.contains("ad-hoc")));

    // Existing accessibility TCC status stays Granted while dr_stable propagated as false.
    let listed = svc.perm_list(&PermListRequest {
        host_id: Some("local".into()),
        bundle_id: Some("dev.owo.mux".into()),
    })?;
    let acc = listed
        .items
        .iter()
        .find(|i| i.permission == "accessibility")
        .ok_or("missing accessibility row")?;
    assert_eq!(acc.status, TccStatus::Granted);
    assert!(!acc.dr_stable);
    assert!(acc.dr_fingerprint.is_some());

    // Guide warns about unstable DR and returns verified System Settings URL without mutating state.
    let guide = svc.perm_guide(&PermGuideRequest {
        host_id: Some("local".into()),
        bundle_id: "dev.owo.mux".into(),
        permission: "accessibility".into(),
    })?;
    assert_eq!(
        guide.settings_url,
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
    );
    assert_eq!(guide.dr_stable, Some(false));
    assert!(guide.steps.iter().any(|s| s.contains("unstable or ad-hoc")));

    // Guide warns about unstable DR even for an unreported permission (falls back to code_signing row).
    let unreported_guide = svc.perm_guide(&PermGuideRequest {
        host_id: Some("local".into()),
        bundle_id: "dev.owo.mux".into(),
        permission: "screen_recording".into(),
    })?;
    assert_eq!(unreported_guide.current_status, TccStatus::Unknown);
    assert_eq!(unreported_guide.dr_stable, Some(false));
    assert!(unreported_guide
        .steps
        .iter()
        .any(|s| s.contains("unstable or ad-hoc")));

    // Symlink bundle (including trailing-slash lstat bypass attempt) must fail closed.
    let link_app = tmp.path().join("OwO Link.app");
    symlink(&app_dir, &link_app)?;
    let trailing_slash = format!("{}/", link_app.display());
    assert!(svc
        .perm_audit(&PermAuditRequest {
            host_id: Some("local".into()),
            bundle_paths: Some(vec![trailing_slash]),
            expected_team_id: None,
        })
        .is_err());
    assert!(matches!(
        svc.perm_audit(&PermAuditRequest {
            host_id: Some("local".into()),
            bundle_paths: Some(vec![link_app.to_string_lossy().into_owned()]),
            expected_team_id: None,
        }),
        Err(AuthError::SymlinkRefused(_))
    ));

    // Mid-batch audit failure must leave SQLite completely untouched (no partial commit).
    let fresh_db = tmp.path().join("atomic_audit.db");
    let (fresh_store, _) = AuthStore::open(&fresh_db)?;
    let mut atomic_svc = AuthService::new(fresh_store, MemoryKeychainBackend::new(), AuthConfig::default());
    let missing_app = tmp.path().join("OwO Missing.app");
    assert!(atomic_svc
        .perm_audit(&PermAuditRequest {
            host_id: Some("local".into()),
            bundle_paths: Some(vec![
                app_dir.to_string_lossy().into_owned(),
                missing_app.to_string_lossy().into_owned(),
            ]),
            expected_team_id: None,
        })
        .is_err());
    assert!(atomic_svc
        .perm_list(&PermListRequest {
            host_id: Some("local".into()),
            bundle_id: None,
        })?
        .items
        .is_empty());

    // Duplicate bundle_id across two paths aggregates fail-closed (unstable wins over stable).
    struct DualCopyAuditor;
    impl owo_authd::BundleAuditor for DualCopyAuditor {
        fn audit_bundle(
            &self,
            path: &std::path::Path,
            expected_team_id: Option<&str>,
        ) -> Result<owo_authd::BundleAuditEntry, AuthError> {
            let is_adhoc = path.to_string_lossy().contains("adhoc");
            let inspection = BundleSigningInspection {
                bundle_id: "dev.owo.mux".into(),
                signature_valid: true,
                validity_status: 0,
                is_adhoc,
                signing_identifier: Some("dev.owo.mux".into()),
                team_identifier: (!is_adhoc).then(|| "TEAM123456".into()),
                cdhash_bytes: Some(vec![0xaa, 0xbb]),
                designated_requirement: Some(if is_adhoc {
                    "cdhash H\"aabb\"".into()
                } else {
                    "identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"TEAM123456\"".into()
                }),
            };
            Ok(evaluate_dr_stability(path, &inspection, expected_team_id))
        }
    }
    atomic_svc.set_bundle_auditor(Box::new(DualCopyAuditor));
    let dual = atomic_svc.perm_audit(&PermAuditRequest {
        host_id: Some("local".into()),
        bundle_paths: Some(vec![
            "/tmp/adhoc/OwO Mux.app".into(),
            "/tmp/prod/OwO Mux.app".into(),
        ]),
        expected_team_id: Some("TEAM123456".into()),
    })?;
    assert_eq!(dual.audited_count, 2);
    assert_eq!(dual.stable_count, 1);
    assert_eq!(dual.unstable_count, 1);
    assert_eq!(dual.items.len(), 1);
    assert!(!dual.items[0].dr_stable);
    assert_eq!(dual.items[0].status, TccStatus::Denied);

    // Tamper with sealed Info.plist -> Security.framework detects invalid signature offline.
    fs::write(
        app_dir.join("Contents").join("Info.plist"),
        "tampered-bundle-plist",
    )?;
    let tampered = svc.perm_audit(&PermAuditRequest {
        host_id: Some("local".into()),
        bundle_paths: Some(vec![app_dir.to_string_lossy().into_owned()]),
        expected_team_id: None,
    })?;
    assert!(!tampered.bundles[0].signature_valid);
    assert!(!tampered.bundles[0].dr_stable);

    // Valid Apple Team-ID DR passes stability evaluator cleanly.
    let valid_team = evaluate_dr_stability(
        &app_dir,
        &BundleSigningInspection {
            bundle_id: "dev.owo.mux".into(),
            signature_valid: true,
            validity_status: 0,
            is_adhoc: false,
            signing_identifier: Some("dev.owo.mux".into()),
            team_identifier: Some("TEAM123456".into()),
            cdhash_bytes: Some(vec![0x01, 0x02, 0x03]),
            designated_requirement: Some(
                "identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"TEAM123456\""
                    .into(),
            ),
        },
        Some("TEAM123456"),
    );
    assert!(valid_team.dr_stable);
    assert!(valid_team.issues.is_empty());

    // StateTable projection stays strictly <= 4096 bytes even with 40+ permission rows.
    for idx in 0..40 {
        svc.perm_report(PermReportRequest {
            host_id: Some("local".into()),
            bundle_id: format!("dev.owo.app{idx}"),
            permission: Some("microphone".into()),
            status: Some(TccStatus::Granted),
            permissions: None,
        })?;
    }
    let pubs = svc.build_state_publications()?;
    let fleet_health = pubs
        .iter()
        .find(|p| p.key == "fleet.health")
        .ok_or("missing fleet.health publication")?;
    fleet_health.validate()?;
    assert!(fleet_health.payload.get("permissions_needing_action").is_some());
    let perm_pub = pubs
        .iter()
        .find(|p| p.key == STATE_KEY_PERMISSIONS_LOCAL)
        .ok_or("missing permissions.local publication")?;
    assert_eq!(perm_pub.summary_state, Some(SummaryState::Alert));
    let payload_bytes = serde_json::to_vec(&perm_pub.payload)?;
    assert!(
        payload_bytes.len() <= owo_ctl::MAX_STATE_PAYLOAD_BYTES,
        "permissions.local payload exceeded 4 KiB: {} bytes",
        payload_bytes.len()
    );
    assert_eq!(perm_pub.payload["items_truncated"], true);
    Ok(())
}

#[test]
fn issue_474_canonical_wire_tiers_and_legacy_tier2_resume_compat(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let db_path = dir.path().join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    for (prov, prof) in [
        (AuthProvider::Gh, "work"),
        (AuthProvider::Claude, "team"),
        (AuthProvider::Kimi, "main"),
        (AuthProvider::Grok, "main"),
    ] {
        svc.upsert_profile(&UpsertProfileInput {
            host_id: "local".into(),
            provider: prov,
            profile: prof.into(),
            account_label: format!("{}-{prof}", prov.as_str()),
            status: ProfileStatus::Fresh,
            expires_at_unix_ms: None,
            config_dir: None,
            keychain_ref: None,
            metadata: None,
            set_active: false,
        })?;
    }

    let (list_map, _) = svc.dispatch_action("list", json!({ "host_id": "local" }))?;
    let profiles = list_map["profiles"].as_array().ok_or("profiles array")?;
    let tier_for = |prov: &str| {
        profiles
            .iter()
            .find(|p| p["provider"].as_str() == Some(prov))
            .and_then(|p| p["tier"].as_str())
    };
    assert_eq!(tier_for("gh"), Some("tier1_instant"));
    assert_eq!(tier_for("claude"), Some("tier2_handoff"));
    assert_eq!(tier_for("kimi"), Some("tier3_handoff"));
    assert_eq!(tier_for("grok"), Some("tier3_handoff"));

    // Tier 3 switch on kimi and grok emits "tier3_handoff" and provider-accurate markdown (not CODEX_HOME).
    for prov in ["kimi", "grok"] {
        let (sw, _) = svc.dispatch_action(
            "switch",
            json!({ "host_id": "local", "provider": prov, "profile": "main" }),
        )?;
        assert_eq!(sw["tier"].as_str(), Some("tier3_handoff"));
        let md = sw["handoff"]["handoff_markdown"]
            .as_str()
            .ok_or("handoff_markdown")?;
        assert!(md.contains("`tier3_handoff`"), "{md}");
        assert!(!md.contains("CODEX_HOME"), "{md}");
    }

    // Legacy persisted SQLite row with tier = 'tier2_resume' loads as SwitchTier::Tier2Handoff.
    let conn = rusqlite::Connection::open(&db_path)?;
    conn.execute(
        "INSERT INTO auth_handoffs (
            handoff_id, host_id, provider, from_profile, to_profile,
            tier, status, handoff_markdown, created_at_unix_ms, resolved_at_unix_ms
        ) VALUES (
            'hnd_legacy_tier2', 'local', 'claude', 'old', 'team',
            'tier2_resume', 'pending_confirm', '# legacy', 1700000000000, NULL
        )",
        [],
    )?;
    drop(conn);

    let pending = svc.store().list_pending_handoffs("local")?;
    let legacy = pending
        .iter()
        .find(|h| h.handoff_id == "hnd_legacy_tier2")
        .ok_or("legacy handoff missing")?;
    assert_eq!(legacy.tier, SwitchTier::Tier2Handoff);
    assert_eq!(serde_json::to_value(legacy.tier)?, json!("tier2_handoff"));

    // Corrupt SQLite tier row must return AuthError::InvalidParams (not AuthError::Ctl) so
    // AuthDaemon::run_reconnecting fails fast instead of looping as a retryable hub error.
    let conn = rusqlite::Connection::open(&db_path)?;
    conn.execute(
        "UPDATE auth_handoffs SET tier = 'corrupt_tier_99' WHERE handoff_id = 'hnd_legacy_tier2'",
        [],
    )?;
    drop(conn);
    assert!(matches!(
        svc.store().list_pending_handoffs("local"),
        Err(AuthError::InvalidParams(_))
    ));
    Ok(())
}

#[test]
fn decoupled_providers_resolve_ref_and_metadata_secret_guard_478(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    let api_key = format!(
        "{}03-DecoupledResolveRefFixture0123456789",
        ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat()
    );
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Anthropic,
        profile: "prod".to_owned(),
        account_label: Some("Anthropic Prod".to_owned()),
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(true),
        metadata: Some(BTreeMap::from([(
            "ANTHROPIC_BASE_URL".to_owned(),
            "https://api.anthropic.com".to_owned(),
        )])),
        credential: Some(CredentialBlob::from_utf8(api_key.clone())?),
    })?;

    // CloudAuth bedrock & vertex + ModelApi local with non-secret metadata.
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Bedrock,
        profile: "corp".to_owned(),
        account_label: Some("Bedrock Corp".to_owned()),
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(true),
        metadata: Some(BTreeMap::from([
            ("aws_profile".to_owned(), "corp-bedrock".to_owned()),
            ("aws_region".to_owned(), "us-west-2".to_owned()),
        ])),
        credential: None,
    })?;
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Vertex,
        profile: "gcp".to_owned(),
        account_label: Some("Vertex GCP".to_owned()),
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(true),
        metadata: Some(BTreeMap::from([
            ("project".to_owned(), "owo-vertex-prod".to_owned()),
            ("location".to_owned(), "us-central1".to_owned()),
        ])),
        credential: None,
    })?;
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Local,
        profile: "ollama".to_owned(),
        account_label: Some("Local Ollama".to_owned()),
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(true),
        metadata: Some(BTreeMap::from([
            (
                "OPENAI_BASE_URL".to_owned(),
                "http://127.0.0.1:11434/v1".to_owned(),
            ),
            ("OLLAMA_HOST".to_owned(), "http://127.0.0.1:11434".to_owned()),
        ])),
        credential: None,
    })?;
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Claude,
        profile: "legacy".to_owned(),
        account_label: Some("Claude Legacy".to_owned()),
        config_dir: Some("~/.claude-legacy".to_owned()),
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(true),
        metadata: None,
        credential: Some(CredentialBlob::from_utf8(api_key.clone())?),
    })?;

    let anth_ref = svc.resolve_ref(&ResolveRefRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Anthropic,
        profile: None,
    })?;
    assert_eq!(anth_ref.provider_kind, ProviderKind::ModelApi);
    assert_eq!(anth_ref.env_var, "ANTHROPIC_API_KEY");
    assert_eq!(
        anth_ref.keychain_ref.as_deref(),
        Some("keychain://dev.owo.authd.local.anthropic/prod")
    );
    assert_eq!(
        anth_ref.non_secret_env.get("ANTHROPIC_BASE_URL").map(String::as_str),
        Some("https://api.anthropic.com")
    );
    assert!(!serde_json::to_string(&anth_ref)?.contains(&api_key));

    let bedrock_ref = svc.resolve_ref(&ResolveRefRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Bedrock,
        profile: None,
    })?;
    assert_eq!(bedrock_ref.provider_kind, ProviderKind::CloudAuth);
    assert_eq!(bedrock_ref.env_var, "AWS_PROFILE");
    assert!(bedrock_ref.keychain_ref.is_none());
    assert_eq!(
        bedrock_ref.non_secret_env.get("AWS_PROFILE").map(String::as_str),
        Some("corp-bedrock")
    );
    assert_eq!(
        bedrock_ref.non_secret_env.get("AWS_REGION").map(String::as_str),
        Some("us-west-2")
    );

    let vertex_ref = svc.resolve_ref(&ResolveRefRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Vertex,
        profile: None,
    })?;
    assert_eq!(vertex_ref.provider_kind, ProviderKind::CloudAuth);
    assert_eq!(vertex_ref.env_var, "GOOGLE_CLOUD_PROJECT");
    assert_eq!(
        vertex_ref
            .non_secret_env
            .get("GOOGLE_CLOUD_PROJECT")
            .map(String::as_str),
        Some("owo-vertex-prod")
    );
    assert_eq!(
        vertex_ref
            .non_secret_env
            .get("GOOGLE_CLOUD_LOCATION")
            .map(String::as_str),
        Some("us-central1")
    );

    let local_ref = svc.resolve_ref(&ResolveRefRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Local,
        profile: None,
    })?;
    assert_eq!(local_ref.provider_kind, ProviderKind::ModelApi);
    assert_eq!(local_ref.env_var, "OPENAI_BASE_URL");
    assert_eq!(
        local_ref
            .non_secret_env
            .get("OPENAI_BASE_URL")
            .map(String::as_str),
        Some("http://127.0.0.1:11434/v1")
    );
    assert_eq!(
        local_ref.non_secret_env.get("OLLAMA_HOST").map(String::as_str),
        Some("http://127.0.0.1:11434")
    );

    // Legacy AgentSession retains 100% unchanged Keychain URI and emits CLAUDE_CONFIG_DIR.
    let claude_ref = svc.resolve_ref(&ResolveRefRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Claude,
        profile: None,
    })?;
    assert_eq!(claude_ref.provider_kind, ProviderKind::AgentSession);
    assert_eq!(
        claude_ref.keychain_ref.as_deref(),
        Some("keychain://dev.owo.authd.local.claude/legacy")
    );
    assert_eq!(
        claude_ref
            .non_secret_env
            .get("CLAUDE_CONFIG_DIR")
            .map(String::as_str),
        Some("~/.claude-legacy")
    );

    // metadata_json secret-guard rejects both secret key names and raw credential values.
    let bad_meta_key = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Bedrock,
        profile: "bad-key".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(false),
        metadata: Some(BTreeMap::from([(
            "AWS_SECRET_ACCESS_KEY".to_owned(),
            "not-a-secret".to_owned(),
        )])),
        credential: None,
    });
    assert!(matches!(bad_meta_key, Err(AuthError::SecretRejected { .. })));

    let bad_meta_val = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Local,
        profile: "bad-val".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(false),
        metadata: Some(BTreeMap::from([(
            "OPENAI_BASE_URL".to_owned(),
            api_key.clone(),
        )])),
        credential: None,
    });
    assert!(matches!(bad_meta_val, Err(AuthError::SecretRejected { .. })));

    // Flush WAL and confirm zero raw API key bytes entered authd.db.
    assert!(svc.store().checkpoint_truncate()?);
    let db_bytes = fs::read(&db_path)?;
    assert!(
        !db_bytes
            .windows(api_key.len())
            .any(|w| w == api_key.as_bytes()),
        "raw credential leaked into authd.db"
    );
    Ok(())
}

#[test]
fn anthropic_rejects_sk_ant_oat_consumer_oauth_with_three_part_fix_478(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    let oauth_token = format!(
        "{}01-ConsumerOAuthBlocked0123456789",
        ["s", "k", "-", "a", "n", "t", "-", "o", "a", "t"].concat()
    );
    let oauth_upper = oauth_token.to_ascii_uppercase();

    for candidate in [&oauth_token, &oauth_upper] {
        let err = match svc.login(&LoginRequest {
            host_id: Some("local".to_owned()),
            provider: ProviderId::Anthropic,
            profile: "consumer".to_owned(),
            account_label: Some("Anthropic Consumer".to_owned()),
            config_dir: None,
            expires_at_unix_ms: None,
            status: None,
            set_active: Some(true),
            metadata: None,
            credential: Some(CredentialBlob::from_utf8(candidate.clone())?),
        }) {
            Err(e) => e,
            Ok(_) => return Err("expected sk-ant-oat* to be rejected for anthropic".into()),
        };
        assert_eq!(err.error_code(), ErrorCode::SecretRejected);
        let msg = err.to_string();
        assert!(!msg.contains(candidate), "raw token echoed in error");
        assert!(msg.contains("sk-ant-api*"), "missing API key fix");
        assert!(msg.contains("bedrock"), "missing bedrock fix");
        assert!(msg.contains("vertex"), "missing vertex fix");
    }

    // Fail-closed: neither Keychain nor SQLite was written.
    assert_eq!(svc.keychain().entry_count()?, 0);
    assert!(svc
        .store()
        .get_profile("local", ProviderId::Anthropic, "consumer")?
        .is_none());

    // Direct store_credential path also rejects sk-ant-oat* for anthropic.
    svc.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: ProviderId::Anthropic,
        profile: "existing".to_owned(),
        account_label: "Existing Anthropic".to_owned(),
        status: ProfileStatus::NeedsLogin,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: true,
    })?;
    let store_err = svc.store_credential(
        "local",
        ProviderId::Anthropic,
        "existing",
        &CredentialBlob::from_utf8(oauth_token.clone())?,
    );
    assert!(matches!(store_err, Err(AuthError::SecretRejected { .. })));
    assert_eq!(svc.keychain().entry_count()?, 0);

    // Standard Anthropic API key (sk-ant-api*) succeeds cleanly.
    let standard_api = format!(
        "{}03-StandardAnthropicKey0123456789",
        ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat()
    );
    let login_ok = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Anthropic,
        profile: "existing".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(true),
        metadata: None,
        credential: Some(CredentialBlob::from_utf8(standard_api)?),
    })?;
    assert!(login_ok.has_credential);
    assert_eq!(login_ok.status, ProfileStatus::Fresh);
    assert_eq!(svc.keychain().entry_count()?, 1);

    Ok(())
}

#[test]
fn model_api_and_cloud_auth_probing_skips_fake_cli_version_and_checks_keychain_and_expiry_478(
) -> Result<(), Box<dyn std::error::Error>> {
    struct CountingProbeExecutor {
        calls: AtomicUsize,
    }
    impl CliProbeExecutor for CountingProbeExecutor {
        fn run_probe(&self, _program: &str, _args: &[&str]) -> CliProbeOutput {
            self.calls.fetch_add(1, Ordering::AcqRel);
            CliProbeOutput {
                exit_ok: true,
                stdout: "1.0.0".to_owned(),
                stderr: String::new(),
            }
        }
    }

    // 1. CLI probe runner MUST NOT spawn fake `<bin> --version` subprocesses for ModelApi or CloudAuth.
    let exec = CountingProbeExecutor {
        calls: AtomicUsize::new(0),
    };
    for prov in [
        ProviderId::Anthropic,
        ProviderId::Openai,
        ProviderId::Google,
        ProviderId::Bedrock,
        ProviderId::Vertex,
        ProviderId::Openrouter,
        ProviderId::Xai,
        ProviderId::Kimi,
        ProviderId::Local,
    ] {
        let obs = probe_provider_with_executor(&exec, prov, &["main".to_owned()], 1_800_000_000_000);
        assert!(obs.is_empty(), "expected zero CLI probes for {prov}");
    }
    assert_eq!(exec.calls.load(Ordering::Acquire), 0);

    // 2. auth.probe evaluates ModelApi strictly by Keychain presence + expires_at_unix_ms.
    let tmp = TempDir::new()?;
    let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    let fresh_exp = now_ms + 7_200_000;
    let expiring_exp = now_ms + 600_000;
    let expired_exp = now_ms.saturating_sub(60_000);

    let sample_key = format!(
        "{}03-ProbeFixtureKey0123456789abcd",
        ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat()
    );
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Anthropic,
        profile: "fresh".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: Some(fresh_exp),
        status: Some(ProfileStatus::Unknown),
        set_active: Some(true),
        metadata: None,
        credential: Some(CredentialBlob::from_utf8(sample_key.clone())?),
    })?;
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Openai,
        profile: "expiring".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: Some(expiring_exp),
        status: Some(ProfileStatus::Fresh),
        set_active: Some(true),
        metadata: None,
        credential: Some(CredentialBlob::from_utf8("openai-fixture-secret-1234")?),
    })?;
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Kimi,
        profile: "expired".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: Some(expired_exp),
        status: Some(ProfileStatus::Fresh),
        set_active: Some(true),
        metadata: None,
        credential: Some(CredentialBlob::from_utf8("moonshot-fixture-secret-1234")?),
    })?;
    // ModelApi profile marked Fresh in SQLite but missing Keychain item must probe NeedsLogin!
    svc.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: ProviderId::Openrouter,
        profile: "missing-kc".to_owned(),
        account_label: "Missing Keychain".to_owned(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: Some(fresh_exp),
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: true,
    })?;
    // Local ModelApi with OPENAI_BASE_URL metadata (no Keychain secret) probes Fresh.
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Local,
        profile: "ollama".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(true),
        metadata: Some(BTreeMap::from([(
            "OPENAI_BASE_URL".to_owned(),
            "http://127.0.0.1:11434/v1".to_owned(),
        )])),
        credential: None,
    })?;
    // CloudAuth Bedrock with AWS_PROFILE/AWS_REGION probes Fresh; empty Vertex probes NeedsLogin.
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Bedrock,
        profile: "prod".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(true),
        metadata: Some(BTreeMap::from([
            ("AWS_PROFILE".to_owned(), "prod".to_owned()),
            ("AWS_REGION".to_owned(), "us-east-1".to_owned()),
        ])),
        credential: None,
    })?;
    svc.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: ProviderId::Vertex,
        profile: "empty".to_owned(),
        account_label: "Empty Vertex".to_owned(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: true,
    })?;

    let probed = svc.probe(&ProbeRequest {
        host_id: Some("local".to_owned()),
        provider: None,
        profile: None,
    })?;
    let status_of = |prov: ProviderId, prof: &str| {
        probed
            .results
            .iter()
            .find(|e| e.provider == prov && e.profile == prof)
            .map(|e| e.status)
    };
    assert_eq!(status_of(ProviderId::Anthropic, "fresh"), Some(ProfileStatus::Fresh));
    assert_eq!(status_of(ProviderId::Openai, "expiring"), Some(ProfileStatus::Expiring));
    assert_eq!(status_of(ProviderId::Kimi, "expired"), Some(ProfileStatus::NeedsLogin));
    assert_eq!(
        status_of(ProviderId::Openrouter, "missing-kc"),
        Some(ProfileStatus::NeedsLogin)
    );
    assert_eq!(status_of(ProviderId::Local, "ollama"), Some(ProfileStatus::Fresh));
    assert_eq!(status_of(ProviderId::Bedrock, "prod"), Some(ProfileStatus::Fresh));
    assert_eq!(status_of(ProviderId::Vertex, "empty"), Some(ProfileStatus::NeedsLogin));
    Ok(())
}

#[test]
fn authd_db_v2_to_v3_migration_and_rollback_preserves_rows_and_permissions_478(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("products").join("authd").join("authd.db");

    // 1. Seed a real v2 authd.db (with #447 host_permissions + auth_profiles).
    let v2_only = &authd_db_migrations()[..2];
    let (mut store_v2, out_v2) = AuthStore::open_with_migrations(&db_path, v2_only)?;
    assert_eq!(out_v2.current_version, 2);
    store_v2.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: ProviderId::Claude,
        profile: "legacy-v2".to_owned(),
        account_label: "Claude v2".to_owned(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: Some("~/.claude-v2".to_owned()),
        keychain_ref: Some("keychain://dev.owo.authd.local.claude/legacy-v2".to_owned()),
        metadata: None,
        set_active: true,
    })?;
    let _ = store_v2.upsert_host_permissions_batch(
        "local",
        "dev.owo.mux",
        &[owo_authd::PermReportEntry {
            permission: "accessibility".to_owned(),
            status: owo_authd::TccStatus::Granted,
        }],
    )?;
    drop(store_v2);

    // 2. Open with v3 binary -> creates 0600 VACUUM INTO .pre-v3.bak with v2 header & updates db-versions.json.
    let (mut store_v3, out_v3) = AuthStore::open(&db_path)?;
    assert_eq!(out_v3.previous_version, 2);
    assert_eq!(out_v3.current_version, 3);
    assert_eq!(out_v3.applied_versions, vec![3]);
    let bak = pre_migration_backup_path(&db_path, 3);
    assert_eq!(out_v3.pre_migration_backup, Some(bak.clone()));
    assert!(bak.exists());
    assert_eq!(fs::metadata(&bak)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(read_sqlite_header_user_version(&bak)?, 2);
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 3);

    // Existing v2 rows + permissions survive; new metadata_json writes work immediately.
    let legacy = store_v3
        .get_profile("local", ProviderId::Claude, "legacy-v2")?
        .ok_or("legacy-v2 profile lost")?;
    assert_eq!(legacy.config_dir.as_deref(), Some("~/.claude-v2"));
    assert!(legacy.metadata.is_empty());
    assert_eq!(store_v3.list_host_permissions("local", None)?.len(), 1);

    let bedrock = store_v3.upsert_profile(&UpsertProfileInput {
        host_id: "local".to_owned(),
        provider: ProviderId::Bedrock,
        profile: "prod".to_owned(),
        account_label: "Bedrock Prod".to_owned(),
        status: ProfileStatus::Fresh,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: Some(BTreeMap::from([
            ("AWS_PROFILE".to_owned(), "prod".to_owned()),
            ("AWS_REGION".to_owned(), "us-east-1".to_owned()),
        ])),
        set_active: true,
    })?;
    assert_eq!(
        bedrock.metadata.get("AWS_REGION").map(String::as_str),
        Some("us-east-1")
    );
    drop(store_v3);

    // 3. Rollback simulation: restore .pre-v3.bak to a clean path and open with v2 binary.
    let rolled_back = tmp.path().join("rollback").join("authd.db");
    fs::create_dir_all(rolled_back.parent().ok_or("missing parent")?)?;
    fs::set_permissions(
        rolled_back.parent().ok_or("missing parent")?,
        fs::Permissions::from_mode(0o700),
    )?;
    fs::copy(&bak, &rolled_back)?;
    fs::set_permissions(&rolled_back, fs::Permissions::from_mode(0o600))?;
    let (restored_v2, out_rb) = AuthStore::open_with_migrations(&rolled_back, v2_only)?;
    assert_eq!(out_rb.current_version, 2);
    assert!(restored_v2
        .get_profile("local", ProviderId::Claude, "legacy-v2")?
        .is_some());
    assert!(restored_v2
        .get_profile("local", ProviderId::Bedrock, "prod")?
        .is_none());
    assert_eq!(restored_v2.list_host_permissions("local", None)?.len(), 1);
    Ok(())
}

#[test]
fn live_owod_resolve_ref_and_decoupled_auth_keeps_zero_secrets_in_wire_state_and_logs_478(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let hub_dir = tmp.path().join("hub");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let db_path = tmp.path().join("authd").join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), svc)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let auth_thread = thread::spawn(move || daemon.run_until(&stop_bg));

    let api_secret = format!(
        "{}03-LiveHubResolveRefFixture0123456789",
        ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat()
    );
    let oauth_secret = format!(
        "{}01-LiveHubOAuthBlocked0123456789",
        ["s", "k", "-", "a", "n", "t", "-", "o", "a", "t"].concat()
    );

    let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-478-test", None)?;

    // 1. Login anthropic ModelApi profile with API key.
    let login_res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": "auth",
            "action": "login",
            "arguments": {
                "host_id": "local",
                "provider": "anthropic",
                "profile": "team",
                "credential": api_secret,
            }
        }))?,
    )?;
    assert_eq!(login_res.get("provider_kind").and_then(Value::as_str), Some("model_api"));
    assert_eq!(login_res.get("has_credential").and_then(Value::as_bool), Some(true));
    assert!(!serde_json::to_string(&login_res)?.contains(&api_secret));

    // 2. Reject sk-ant-oat* over live owod.sock with SecretRejected.
    let oauth_err = cli.call(
        "service.call",
        to_map(json!({
            "service_id": "auth",
            "action": "login",
            "arguments": {
                "host_id": "local",
                "provider": "anthropic",
                "profile": "blocked",
                "credential": oauth_secret,
            }
        }))?,
    );
    match oauth_err {
        Err(err) => {
            assert_eq!(err.error_code(), ErrorCode::SecretRejected);
            let s = err.to_string();
            assert!(!s.contains(&oauth_secret));
            assert!(s.contains("bedrock"));
            assert!(s.contains("vertex"));
        }
        Ok(_) => return Err("expected SecretRejected over owod.sock".into()),
    }

    // 3. Call auth.resolve_ref over live owod.sock and verify metadata-only response.
    let resolved = cli.call(
        "service.call",
        to_map(json!({
            "service_id": "auth",
            "action": "resolve_ref",
            "arguments": {
                "host_id": "local",
                "provider": "anthropic"
            }
        }))?,
    )?;
    assert_eq!(resolved.get("provider").and_then(Value::as_str), Some("anthropic"));
    assert_eq!(resolved.get("profile").and_then(Value::as_str), Some("team"));
    assert_eq!(resolved.get("provider_kind").and_then(Value::as_str), Some("model_api"));
    assert_eq!(resolved.get("env_var").and_then(Value::as_str), Some("ANTHROPIC_API_KEY"));
    assert_eq!(
        resolved.get("keychain_ref").and_then(Value::as_str),
        Some("keychain://dev.owo.authd.local.anthropic/team")
    );
    assert!(!serde_json::to_string(&resolved)?.contains(&api_secret));

    // 4. Inspect StateTable via state.get — zero raw secrets!
    let state = cli.call(
        "state.get",
        to_map(json!({ "service_id": "auth", "key": "host.local" }))?,
    )?;
    let state_str = serde_json::to_string(&state)?;
    assert!(!state_str.contains(&api_secret));
    assert!(!state_str.contains(&oauth_secret));

    drop(cli);
    stop.store(true, Ordering::SeqCst);
    auth_thread
        .join()
        .map_err(|_| "authd thread panicked")??;
    server.stop();

    // 5. Inspect authd.db, owo.db, and owo-log.db bytes on disk: ZERO raw secrets!
    for path in [db_path, hub_dir.join("owo.db"), hub_dir.join("owo-log.db")] {
        if path.exists() {
            let bytes = fs::read(&path)?;
            for secret in [&api_secret, &oauth_secret] {
                assert!(
                    !bytes
                        .windows(secret.len())
                        .any(|w| w == secret.as_bytes()),
                    "raw secret leaked into {}",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

#[test]
fn adversarial_slug_metadata_and_resolve_ref_fuzzing_478() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = TempDir::new()?;
    let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
    let cfg = AuthConfig::from_provider_names(["anthropic", "bedrock"], true)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), cfg);

    // 1. Host wildcard 'all' rejected on resolve_ref.
    assert!(matches!(
        svc.resolve_ref(&ResolveRefRequest {
            host_id: Some("all".to_owned()),
            provider: ProviderId::Anthropic,
            profile: None,
        }),
        Err(AuthError::InvalidParams(_))
    ));

    // 2. Disabled provider rejected fail-closed on resolve_ref.
    assert!(matches!(
        svc.resolve_ref(&ResolveRefRequest {
            host_id: Some("local".to_owned()),
            provider: ProviderId::Openai,
            profile: None,
        }),
        Err(AuthError::ProviderDisabled { .. })
    ));

    // 3. Unknown extra fields rejected by deny_unknown_fields on resolve_ref.
    assert!(matches!(
        svc.dispatch_action(
            "auth.resolve_ref",
            json!({
                "host_id": "local",
                "provider": "anthropic",
                "return_raw_secret": true
            })
        ),
        Err(AuthError::InvalidParams(_))
    ));

    // 4. Adversarial profile slugs (path traversal, leading dash, NUL, raw token markers).
    let raw_gh = synthetic_bearer_fixture("Fuzz");
    let raw_oat = format!(
        "{}01-FuzzOAuthToken0123456789",
        ["s", "k", "-", "a", "n", "t", "-", "o", "a", "t"].concat()
    );
    for (idx, bad_slug) in [
        "",
        "-leading-dash",
        "../etc/passwd",
        "bad\0nul",
        "spaces not allowed",
        &raw_gh,
        &raw_oat,
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            svc.resolve_ref(&ResolveRefRequest {
                host_id: Some("local".to_owned()),
                provider: ProviderId::Anthropic,
                profile: Some(bad_slug.to_owned()),
            })
            .is_err(),
            "expected adversarial slug #{idx} to fail"
        );
    }

    // 5. Adversarial metadata payloads (secret keys, embedded JWT/Bearer/OAuth, oversized >4 KiB).
    let oversized_meta: BTreeMap<String, String> = (0..20)
        .map(|i| (format!("KEY_{i}"), "a".repeat(300)))
        .collect();
    assert!(matches!(
        svc.login(&LoginRequest {
            host_id: Some("local".to_owned()),
            provider: ProviderId::Bedrock,
            profile: "oversize".to_owned(),
            account_label: None,
            config_dir: None,
            expires_at_unix_ms: None,
            status: None,
            set_active: Some(false),
            metadata: Some(oversized_meta),
            credential: None,
        }),
        Err(AuthError::InvalidParams(_))
    ));

    let jwt = format!(
        "{}hbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig",
        ["e", "y", "J"].concat()
    );
    let bearer = format!("{} SuperSecretBearerToken12345", ["B", "e", "a", "r", "e", "r"].concat());
    for secret_val in [jwt, bearer, raw_oat] {
        assert!(matches!(
            svc.login(&LoginRequest {
                host_id: Some("local".to_owned()),
                provider: ProviderId::Bedrock,
                profile: "fuzz-secret".to_owned(),
                account_label: None,
                config_dir: None,
                expires_at_unix_ms: None,
                status: None,
                set_active: Some(false),
                metadata: Some(BTreeMap::from([("AWS_REGION".to_owned(), secret_val)])),
                credential: None,
            }),
            Err(AuthError::SecretRejected { .. })
        ));
    }

    Ok(())
}

#[test]
fn review_ratchet_state_bounds_logout_probe_aliases_and_resolve_ref_ownership_478(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    // 1. All 17 providers active with max-length profile (64B) & account_label (128B)
    // MUST still produce valid <= 4 KiB StateTable publications!
    let long_profile = "p".repeat(64);
    let long_label = "L".repeat(128);
    for prov in ALL_PROVIDERS {
        svc.upsert_profile(&UpsertProfileInput {
            host_id: "local".to_owned(),
            provider: prov,
            profile: long_profile.clone(),
            account_label: long_label.clone(),
            status: ProfileStatus::Fresh,
            expires_at_unix_ms: None,
            config_dir: None,
            keychain_ref: None,
            metadata: None,
            set_active: true,
        })?;
    }
    let pubs = svc.build_state_publications()?;
    assert!(pubs.iter().any(|p| p.key == "host.local"));
    assert!(pubs.iter().any(|p| p.key == "fleet"));
    assert!(pubs.iter().any(|p| p.key == "fleet.health"));
    for p in &pubs {
        p.validate()?;
    }

    // 2. auth.logout followed by auth.probe MUST NOT resurrect CloudAuth/Local back to Fresh.
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Bedrock,
        profile: "logout-check".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(false),
        metadata: Some(BTreeMap::from([
            ("AWS_PROFILE".to_owned(), "prod".to_owned()),
            ("AWS_REGION".to_owned(), "us-east-1".to_owned()),
        ])),
        credential: None,
    })?;
    let _ = svc.logout(&LogoutRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Bedrock,
        profile: Some("logout-check".to_owned()),
    })?;
    let probed_after_logout = svc.probe(&ProbeRequest {
        host_id: Some("local".to_owned()),
        provider: Some(ProviderId::Bedrock),
        profile: Some("logout-check".to_owned()),
    })?;
    assert_eq!(
        probed_after_logout.results[0].status,
        ProfileStatus::NeedsLogin
    );

    // 3. Conflicting canonical vs alias metadata keys fail closed on login & upsert_profile.
    let alias_conflict = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Bedrock,
        profile: "alias-conflict".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(false),
        metadata: Some(BTreeMap::from([
            ("AWS_REGION".to_owned(), "us-east-1".to_owned()),
            ("region".to_owned(), "eu-west-1".to_owned()),
        ])),
        credential: None,
    });
    assert!(matches!(alias_conflict, Err(AuthError::InvalidParams(_))));

    // 4. auth.resolve_ref omits stale keychain_ref when Keychain entry is deleted out-of-band,
    // and rejects a tampered cross-profile keychain_ref row fail-closed.
    let api_key = format!(
        "{}03-OwnershipCheckFixture0123456789",
        ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat()
    );
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Anthropic,
        profile: "stale-kc".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(false),
        metadata: None,
        credential: Some(CredentialBlob::from_utf8(api_key.clone())?),
    })?;
    let kc_ref = KeychainRef::for_profile("local", ProviderId::Anthropic, "stale-kc")?;
    assert!(svc.keychain().delete_credential(&kc_ref)?);
    let resolved_stale = svc.resolve_ref(&ResolveRefRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Anthropic,
        profile: Some("stale-kc".to_owned()),
    })?;
    assert!(resolved_stale.keychain_ref.is_none());

    // Tamper DB row to point at another profile's Keychain ref -> resolve_ref rejects fail-closed.
    let conn = rusqlite::Connection::open(&db_path)?;
    conn.execute(
        "UPDATE auth_profiles SET keychain_ref = 'keychain://dev.owo.authd.local.anthropic/other' WHERE host_id = 'local' AND provider = 'anthropic' AND profile = 'stale-kc'",
        [],
    )?;
    drop(conn);
    assert!(matches!(
        svc.resolve_ref(&ResolveRefRequest {
            host_id: Some("local".to_owned()),
            provider: ProviderId::Anthropic,
            profile: Some("stale-kc".to_owned()),
        }),
        Err(AuthError::SecretRejected { .. })
    ));

    // 5. Local provider with optional Keychain secret returns OPENAI_API_KEY (never clobbers OPENAI_BASE_URL).
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Local,
        profile: "vllm-auth".to_owned(),
        account_label: None,
        config_dir: None,
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(false),
        metadata: Some(BTreeMap::from([(
            "OPENAI_BASE_URL".to_owned(),
            "http://127.0.0.1:8000/v1".to_owned(),
        )])),
        credential: Some(CredentialBlob::from_utf8("local-vllm-key-123456")?),
    })?;
    let local_with_key = svc.resolve_ref(&ResolveRefRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Local,
        profile: Some("vllm-auth".to_owned()),
    })?;
    assert_eq!(local_with_key.env_var, "OPENAI_API_KEY");
    assert_eq!(
        local_with_key.keychain_ref.as_deref(),
        Some("keychain://dev.owo.authd.local.local/vllm-auth")
    );
    assert_eq!(
        local_with_key
            .non_secret_env
            .get("OPENAI_BASE_URL")
            .map(String::as_str),
        Some("http://127.0.0.1:8000/v1")
    );

    // 6. Claude profile with 32 metadata entries + config_dir still resolves cleanly.
    let max_meta: BTreeMap<String, String> = (0..32)
        .map(|i| (format!("META_KEY_{i:02}"), format!("val-{i}")))
        .collect();
    let _ = svc.login(&LoginRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Claude,
        profile: "max-meta".to_owned(),
        account_label: None,
        config_dir: Some("~/.claude-max".to_owned()),
        expires_at_unix_ms: None,
        status: None,
        set_active: Some(false),
        metadata: Some(max_meta),
        credential: Some(CredentialBlob::from_utf8(api_key)?),
    })?;
    let max_resolved = svc.resolve_ref(&ResolveRefRequest {
        host_id: Some("local".to_owned()),
        provider: ProviderId::Claude,
        profile: Some("max-meta".to_owned()),
    })?;
    assert_eq!(
        max_resolved
            .non_secret_env
            .get("CLAUDE_CONFIG_DIR")
            .map(String::as_str),
        Some("~/.claude-max")
    );
    assert_eq!(max_resolved.non_secret_env.len(), 33);

    Ok(())
}

#[test]
fn zero_wakeup_event_reactor_idles_without_timer_wakeups_and_wakes_on_pipe(
) -> Result<(), Box<dyn std::error::Error>> {
    struct DaemonJoinGuard {
        stop: Arc<AtomicBool>,
        waker: owo_ctl::WakePipeWaker,
        handle: Option<
            thread::JoinHandle<(
                Result<owo_ctl::SessionExit, owo_authd::AuthError>,
                u64,
            )>,
        >,
    }
    impl Drop for DaemonJoinGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = self.waker.wake();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let db_path = tmp.path().join("authd.db");

    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let (store, _) = AuthStore::open(&db_path)?;
    let auth_svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), auth_svc)?;

    let wake_pipe = owo_ctl::WakePipe::new()?;
    let waker = wake_pipe.waker();
    let wake_read_fd = wake_pipe.read_fd();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    let mut guard = DaemonJoinGuard {
        stop: Arc::clone(&stop),
        waker: waker.clone(),
        handle: Some(thread::spawn(move || {
            let res = daemon.run_session_with_wake(&stop_bg, Some(wake_read_fd));
            (res, daemon.last_session_wakeups())
        })),
    };

    // Exercise one live RPC (`auth.status`), then idle 350ms (previously 3-4 wakeups at 10 Hz).
    // Indefinite kqueue must wake once for the RPC and once for shutdown (0 timer wakeups).
    let mut client = CtlClient::connect(&sock_path, Duration::from_secs(2))?;
    let _ = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: owo_ctl::MIN_PROTOCOL_VERSION,
        spec_version: Some(owo_ctl::PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id().max(1),
            instance_id: format!("authd-zero-wake-{}", std::process::id()),
        },
        capabilities: vec!["commands".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;
    let mut call_params = Map::new();
    call_params.insert("service_id".into(), Value::String("auth".into()));
    call_params.insert("action".into(), Value::String("list".into()));
    call_params.insert("arguments".into(), Value::Object(Map::new()));
    let _ = client.call("service.call", call_params)?;
    drop(client);

    thread::sleep(Duration::from_millis(350));
    let wake_started = std::time::Instant::now();
    stop.store(true, Ordering::Release);
    waker.wake()?;

    let (res, wakeups) = guard
        .handle
        .take()
        .ok_or("missing authd handle")?
        .join()
        .map_err(|_| "authd thread panicked")?;
    assert!(matches!(res?, owo_ctl::SessionExit::Shutdown));
    assert!(
        wake_started.elapsed() < Duration::from_secs(1),
        "WakePipe must wake indefinite kqueue wait promptly"
    );
    assert_eq!(
        wakeups, 2,
        "idle owo-authd must perform 0 timer wakeups (1 RPC + 1 shutdown wake, got {wakeups})"
    );
    drop(wake_pipe);
    server.stop();
    Ok(())
}

#[test]
fn issue_586_print_alias_camera_copy_and_fleet_health_projection(
) -> Result<(), Box<dyn std::error::Error>> {
    use owo_authd::{PermGuideRequest, PermListRequest, PermReportRequest, TccStatus};

    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("authd.db");
    let (mut store, _) = AuthStore::open(&db_path)?;
    store.upsert_host_permissions_batch(
        "local",
        "dev.owo.printd",
        &[owo_authd::PermReportEntry {
            permission: "camera".into(),
            status: TccStatus::Denied,
        }],
    )?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());

    svc.perm_report(PermReportRequest {
        host_id: Some("local".into()),
        bundle_id: "dev.owo.printd".into(),
        permission: Some("local_network".into()),
        status: Some(TccStatus::Denied),
        permissions: None,
    })?;
    svc.perm_report(PermReportRequest {
        host_id: Some("local".into()),
        bundle_id: "dev.owo.speak".into(),
        permission: Some("camera".into()),
        status: Some(TccStatus::Denied),
        permissions: None,
    })?;

    let listed = svc.perm_list(&PermListRequest {
        host_id: Some("local".into()),
        bundle_id: Some("dev.owo.printd".into()),
    })?;
    assert!(listed.items.iter().any(|item| item.permission == "local_network"));
    assert!(listed.items.iter().all(|item| item.bundle_id == "dev.owo.print"));

    let guide = svc.perm_guide(&PermGuideRequest {
        host_id: Some("local".into()),
        bundle_id: "dev.owo.speak".into(),
        permission: "camera".into(),
    })?;
    assert!(guide.why_copy.contains("OwO Speak"), "{}", guide.why_copy);
    assert!(!guide.why_copy.contains("OwO Frame"), "{}", guide.why_copy);

    let pubs = svc.build_state_publications()?;
    let fleet = pubs
        .iter()
        .find(|p| p.key == "fleet.health")
        .ok_or("missing fleet.health")?;
    assert!(
        fleet.payload["permissions_needing_action"]
            .as_u64()
            .unwrap_or(0)
            >= 2
    );

    let unpublished = svc.build_state_publications()?;
    let unpublished_fleet = unpublished
        .iter()
        .find(|p| p.key == "fleet.health")
        .ok_or("missing fleet.health")?;
    assert_eq!(unpublished_fleet.payload["owod_ok"], serde_json::json!(false));

    let listed_legacy = svc.perm_list(&PermListRequest {
        host_id: Some("local".into()),
        bundle_id: Some("dev.owo.print".into()),
    })?;
    assert!(
        listed_legacy
            .items
            .iter()
            .any(|item| item.bundle_id == "dev.owo.print" && item.permission == "camera"),
        "legacy printd rows must list under canonical dev.owo.print"
    );
    svc.perm_report(PermReportRequest {
        host_id: Some("local".into()),
        bundle_id: "dev.owo.print".into(),
        permission: Some("camera".into()),
        status: Some(TccStatus::Granted),
        permissions: None,
    })?;
    let listed_deduped = svc.perm_list(&PermListRequest {
        host_id: Some("local".into()),
        bundle_id: Some("dev.owo.print".into()),
    })?;
    assert_eq!(
        listed_deduped
            .items
            .iter()
            .filter(|item| item.permission == "camera")
            .count(),
        1,
        "legacy printd and canonical print rows must collapse to one camera item"
    );
    Ok(())
}

#[test]
fn issue_586_resolve_ref_keeps_host_local_stable() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("hub")))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let db_path = tmp.path().join("authd").join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), svc)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let auth_thread = thread::spawn(move || daemon.run_until(&stop_bg));

    let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-586-resolve", None)?;
    let api_secret = synthetic_api_fixture("ResolveStable");

    // Repeat the login/observe/resolve_ref sequence so a delayed post-reply rewrite of
    // auth:host.local cannot hide behind a single lucky snapshot.
    for profile in ["work", "work-2", "work-3"] {
        let _ = cli.call(
            "service.call",
            to_map(json!({
                "service_id": "auth",
                "action": "login",
                "arguments": {
                    "host_id": "local",
                    "provider": "anthropic",
                    "profile": profile,
                    "credential": api_secret,
                    "set_active": false,
                }
            }))?,
        )?;
        let host_before = cli.call(
            "state.get",
            to_map(json!({ "service_id": AUTH_SERVICE_ID, "key": "host.local" }))?,
        )?;
        // resolve_ref is read-only and is handled only after the login follow-up finishes.
        let _ = cli.call(
            "service.call",
            to_map(json!({
                "service_id": "auth",
                "action": "resolve_ref",
                "arguments": {
                    "host_id": "local",
                    "provider": "anthropic",
                    "profile": profile
                }
            }))?,
        )?;
        let host_after = cli.call(
            "state.get",
            to_map(json!({ "service_id": AUTH_SERVICE_ID, "key": "host.local" }))?,
        )?;
        assert_eq!(
            host_before, host_after,
            "read-only auth.resolve_ref must not rewrite auth:host.local after login {profile}"
        );
    }

    stop.store(true, Ordering::SeqCst);
    auth_thread.join().map_err(|_| "authd thread panicked")??;
    server.stop();
    Ok(())
}

#[test]
fn startup_auto_audits_code_signing_for_stable_and_adhoc_counterexample()
-> Result<(), Box<dyn std::error::Error>> {
    struct MockStartupAuditor {
        stable: bool,
        fail_with_err: bool,
    }

    impl owo_authd::BundleAuditor for MockStartupAuditor {
        fn audit_bundle(
            &self,
            bundle_path: &Path,
            expected_team_id: Option<&str>,
        ) -> Result<owo_authd::BundleAuditEntry, AuthError> {
            if self.fail_with_err {
                return Err(AuthError::InvalidParams("simulated audit error".into()));
            }
            let name = bundle_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown");
            let bundle_id = match name {
                "OwO Mux.app" => "dev.owo.mux",
                "owo-authd" => "dev.owo.authd",
                "OwO Pty.app" => "dev.owo.ptyd",
                _ => "dev.owo.unknown",
            };
            let inspection = if self.stable {
                owo_authd::BundleSigningInspection {
                    bundle_id: bundle_id.to_owned(),
                    signature_valid: true,
                    validity_status: 0,
                    is_adhoc: false,
                    signing_identifier: Some(bundle_id.to_owned()),
                    team_identifier: Some("TEAM597OK".to_owned()),
                    cdhash_bytes: Some(vec![0xaa, 0xbb, 0xcc, 0xdd]),
                    designated_requirement: Some(format!(
                        "identifier \"{bundle_id}\" and anchor apple generic and certificate leaf[subject.OU] = \"TEAM597OK\""
                    )),
                }
            } else {
                owo_authd::BundleSigningInspection {
                    bundle_id: bundle_id.to_owned(),
                    signature_valid: true,
                    validity_status: 0,
                    is_adhoc: true,
                    signing_identifier: Some(bundle_id.to_owned()),
                    team_identifier: None,
                    cdhash_bytes: Some(vec![0xde, 0xad, 0xbe, 0xef]),
                    designated_requirement: Some(format!(
                        "cdhash H\"deadbeef\" /* {bundle_id} */"
                    )),
                }
            };
            Ok(owo_authd::evaluate_dr_stability(
                bundle_path,
                &inspection,
                expected_team_id,
            ))
        }
    }

    let tmp = TempDir::new()?;
    let apps = tmp.path().join("Apps");
    let libexec = tmp.path().join("libexec");
    let mux_app = apps.join("OwO Mux.app");
    let pty_app = apps.join("OwO Pty.app");
    let authd_bin = libexec.join("owo-authd");
    fs::create_dir_all(&mux_app)?;
    fs::create_dir_all(&pty_app)?;
    fs::create_dir_all(&libexec)?;
    fs::write(&authd_bin, b"stub")?;
    let paths = vec![
        mux_app.to_string_lossy().into_owned(),
        pty_app.to_string_lossy().into_owned(),
        authd_bin.to_string_lossy().into_owned(),
    ];

    // 1. Fresh DB with validly signed bundles auto-audits during AuthDaemon::connect and publishes
    //    `code_signing` rows with `dr_stable == true` before any manual CLI call.
    {
        let sock_path = tmp.path().join("owod-stable.sock");
        let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("hub-stable")))?;
        let mut server = HubServer::bind(&sock_path, hub)?;
        let (store, _) = AuthStore::open(&tmp.path().join("authd-stable.db"))?;
        let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        svc.set_bundle_auditor(Box::new(MockStartupAuditor {
            stable: true,
            fail_with_err: false,
        }));
        svc.set_startup_audit_bundle_paths(Some(paths.clone()));

        let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), svc)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let auth_thread = thread::spawn(move || daemon.run_until(&stop_bg));

        let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-597-stable", None)?;
        let res = cli.call(
            "state.get",
            to_map(json!({
                "service_id": AUTH_SERVICE_ID,
                "key": owo_authd::STATE_KEY_PERMISSIONS_LOCAL
            }))?,
        )?;
        let entry = res
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .ok_or("missing auth:permissions.local on fresh startup")?;
        assert_eq!(
            entry.get("summary_state").and_then(Value::as_str),
            Some("happy")
        );
        let items = entry
            .get("payload")
            .and_then(|p| p.get("items"))
            .and_then(Value::as_array)
            .ok_or("missing items array")?;
        for expected_bid in ["dev.owo.mux", "dev.owo.authd", "dev.owo.ptyd"] {
            assert!(
                items.iter().any(|item| {
                    item.get("bundle_id").and_then(Value::as_str) == Some(expected_bid)
                        && item.get("id").and_then(Value::as_str) == Some("code_signing")
                        && item.get("dr_stable").and_then(Value::as_bool) == Some(true)
                        && item
                            .get("dr_fingerprint")
                            .and_then(Value::as_str)
                            .is_some_and(|fp| !fp.is_empty())
                }),
                "expected stable code_signing row for {expected_bid} in {items:?}"
            );
        }

        stop.store(true, Ordering::SeqCst);
        auth_thread.join().map_err(|_| "authd thread panicked")??;
        server.stop();
    }

    // 2. Counterexample: ad-hoc signed bundles stay strictly fail-closed (`dr_stable: false`,
    //    Alert summary_state, bare_daemon_warnings includes dev.owo.authd, workspace returns dr_unstable).
    {
        let sock_path = tmp.path().join("owod-adhoc.sock");
        let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("hub-adhoc")))?;
        let mut server = HubServer::bind(&sock_path, hub)?;
        let fake_home = tmp.path().join("home-adhoc");
        let docs_repo = fake_home.join("Documents").join("repo");
        fs::create_dir_all(&docs_repo)?;
        let (store, _) = AuthStore::open(&tmp.path().join("authd-adhoc.db"))?;
        let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        svc.set_workspace_tcc_home_override(Some(fake_home));
        svc.set_bundle_auditor(Box::new(MockStartupAuditor {
            stable: false,
            fail_with_err: false,
        }));
        svc.set_startup_audit_bundle_paths(Some(paths.clone()));

        let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), svc)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let auth_thread = thread::spawn(move || daemon.run_until(&stop_bg));

        let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-597-adhoc", None)?;
        let res = cli.call(
            "state.get",
            to_map(json!({
                "service_id": AUTH_SERVICE_ID,
                "key": owo_authd::STATE_KEY_PERMISSIONS_LOCAL
            }))?,
        )?;
        let entry = res
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .ok_or("missing auth:permissions.local for adhoc counterexample")?;
        assert_eq!(
            entry.get("summary_state").and_then(Value::as_str),
            Some("alert")
        );
        let bare_warns = entry
            .get("payload")
            .and_then(|p| p.get("bare_daemon_warnings"))
            .and_then(Value::as_array)
            .ok_or("missing bare_daemon_warnings")?;
        assert!(bare_warns.iter().any(|v| v == "dev.owo.authd"));

        let ws_res = cli.call(
            "service.call",
            to_map(json!({
                "service_id": AUTH_SERVICE_ID,
                "action": "workspace_status",
                "arguments": { "cwd": docs_repo }
            }))?,
        )?;
        assert_eq!(ws_res.get("tcc_paused"), Some(&Value::Bool(true)));
        assert_eq!(
            ws_res.get("tcc_reason"),
            Some(&Value::String("dr_unstable".into()))
        );

        stop.store(true, Ordering::SeqCst);
        auth_thread.join().map_err(|_| "authd thread panicked")??;
        server.stop();
    }

    // 3. Non-fatal startup audit error logs and continues fail-closed (`dr_unaudited`).
    {
        let sock_path = tmp.path().join("owod-err.sock");
        let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("hub-err")))?;
        let mut server = HubServer::bind(&sock_path, hub)?;
        let fake_home = tmp.path().join("home-err");
        let docs_repo = fake_home.join("Documents").join("repo");
        fs::create_dir_all(&docs_repo)?;
        let (store, _) = AuthStore::open(&tmp.path().join("authd-err.db"))?;
        let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        svc.set_workspace_tcc_home_override(Some(fake_home));
        svc.set_bundle_auditor(Box::new(MockStartupAuditor {
            stable: false,
            fail_with_err: true,
        }));
        svc.set_startup_audit_bundle_paths(Some(paths));

        let mut daemon = AuthDaemon::connect(&sock_path, Duration::from_secs(2), svc)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let auth_thread = thread::spawn(move || daemon.run_until(&stop_bg));

        let mut cli = connect_client(&sock_path, PeerRole::Client, "cli-597-err", None)?;
        let ws_res = cli.call(
            "service.call",
            to_map(json!({
                "service_id": AUTH_SERVICE_ID,
                "action": "workspace_status",
                "arguments": { "cwd": docs_repo }
            }))?,
        )?;
        assert_eq!(ws_res.get("tcc_paused"), Some(&Value::Bool(true)));
        assert_eq!(
            ws_res.get("tcc_reason"),
            Some(&Value::String("dr_unaudited".into()))
        );

        stop.store(true, Ordering::SeqCst);
        auth_thread.join().map_err(|_| "authd thread panicked")??;
        server.stop();
    }

    Ok(())
}

