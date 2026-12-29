//! Layer 4 stateful sequence fuzzer for `owo-authd` (`CHARTER.md` Pillar 4, Almanac Ch 1 & Ch 3):
//! replaces static invalid-string arrays with seeded randomized sequences of profile login, Tier 1
//! instant switches, Tier 2/3 confirmation-gated handoffs, logout, `resolve_ref`, `perm_report`,
//! adversarial slugs/raw-secret injections, disabled-provider denials, and `IdempotencyTable`
//! replays — verified against an independent direct-SQLite `authd.db` + `SwitchExecutor` +
//! zero-raw-secret-on-disk oracle with `ddmin` shrinking and fault-injected checker self-tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use owo_authd::{
    AuthConfig, AuthError, AuthService, AuthStore, CredentialBlob, LoginRequest, LogoutRequest,
    MemoryKeychainBackend, PermListRequest, PermReportEntry, PermReportRequest, ProviderId,
    ResolveRefRequest, SwitchCommandOutput, SwitchConfirmRequest, SwitchExecutor, SwitchRequest,
    TccStatus,
};
use owo_ctl::fuzz::{
    run_stateful_fuzzer, shrink_failing_sequence, EffectCounter, FuzzBudget, FuzzTempDir,
    SplitMix64,
};
use owo_ctl::{
    CallerIdentity, Clock, ErrorCode, ForwardedServiceCall, IdempotencyTable, PeerRole, SimClock,
    DEFAULT_IDEMPOTENCY_TTL_MS,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Deterministic Tier 1 `SwitchExecutor` counting real external switch executions independently.
struct CountingSwitchExecutor {
    calls: Arc<AtomicUsize>,
}

impl SwitchExecutor for CountingSwitchExecutor {
    fn run(&self, _program: &str, _args: &[String]) -> Result<SwitchCommandOutput, AuthError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(SwitchCommandOutput {
            status_code: 0,
            stdout: "switched\n".to_owned(),
            stderr: String::new(),
        })
    }
}

/// Independent SQLite reader verifying committed `profiles` and `handoffs` directly in `authd.db`.
fn read_db_profile_count(db_path: &Path) -> Result<u64, String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("open authd.db ro: {e}"))?;
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM auth_profiles", [], |r| r.get(0))
        .map_err(|e| format!("count auth_profiles: {e}"))?;
    u64::try_from(count).map_err(|_| format!("negative profile count {count}"))
}

fn read_db_profile_status_and_active(
    db_path: &Path,
    provider: ProviderId,
    profile: &str,
) -> Result<Option<(String, i64, Option<String>)>, String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("open authd.db ro: {e}"))?;
    let row = conn
        .query_row(
            "SELECT status, is_active, keychain_ref FROM auth_profiles WHERE host_id = 'local' AND provider = ?1 AND profile = ?2",
            rusqlite::params![provider.as_str(), profile],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?)),
        )
        .ok();
    Ok(row)
}

fn read_db_active_profile(db_path: &Path, provider: ProviderId) -> Result<Option<String>, String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("open authd.db ro: {e}"))?;
    let active: Option<String> = conn
        .query_row(
            "SELECT profile FROM auth_profiles WHERE host_id = 'local' AND provider = ?1 AND is_active = 1 LIMIT 1",
            [provider.as_str()],
            |r| r.get(0),
        )
        .ok();
    Ok(active)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AuthFuzzOp {
    /// Permitted login of a valid profile on an enabled provider (with optional Keychain secret).
    LoginValid {
        provider_slot: u8,
        profile_slot: u8,
        with_secret: bool,
    },
    /// Tier 1 switch (`gh`) routed through `IdempotencyTable` with optional duplicate replay.
    Tier1SwitchIdempotent {
        profile_slot: u8,
        replay_same_key: bool,
        conflict_retry: bool,
    },
    /// Tier 2/3 switch (`anthropic`) requiring confirmation handoff + optional confirm.
    Tier2SwitchAndConfirm {
        profile_slot: u8,
        confirm_with_valid_id: bool,
    },
    /// Logout an existing or missing profile.
    Logout { provider_slot: u8, profile_slot: u8 },
    /// Read-only `resolve_ref` (valid profile vs wildcard `host_id="all"` vs disabled provider).
    ResolveRef { mode: u8, profile_slot: u8 },
    /// Adversarial slug or raw-secret injection into metadata (must fail closed with 0 DB effects).
    AdversarialRejectedInput { kind: u8, seed: u64 },
    /// Report host permissions & read back `perm_list`.
    PermissionReport { status_idx: u8 },
    /// Advance `SimClock` for idempotency table TTL transitions.
    AdvanceClock { delta_ms: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthFaultMode {
    None,
    /// Deliberate fault for checker self-test: runs the Tier 1 `SwitchExecutor` a SECOND time on
    /// an idempotent replay while leaving the final active profile in `authd.db` identical!
    DuplicateTier1SwitchOnReplay,
    /// Deliberate fault for checker self-test: writes an unauthorized profile on a denied
    /// disabled-provider call.
    MutateDbOnDeniedCall,
}

fn generate_auth_sequence(rng: &mut SplitMix64, len: usize) -> Vec<AuthFuzzOp> {
    let mut ops = Vec::with_capacity(len);
    for _ in 0..len {
        let op = match rng.next_usize(8) {
            0 => AuthFuzzOp::LoginValid {
                provider_slot: (rng.next_u64() % 2) as u8,
                profile_slot: (rng.next_u64() % 3) as u8,
                with_secret: rng.next_bool(),
            },
            1 => AuthFuzzOp::Tier1SwitchIdempotent {
                profile_slot: (rng.next_u64() % 3) as u8,
                replay_same_key: rng.next_bool(),
                conflict_retry: rng.next_bool(),
            },
            2 => AuthFuzzOp::Tier2SwitchAndConfirm {
                profile_slot: (rng.next_u64() % 3) as u8,
                confirm_with_valid_id: rng.next_bool(),
            },
            3 => AuthFuzzOp::Logout {
                provider_slot: (rng.next_u64() % 2) as u8,
                profile_slot: (rng.next_u64() % 3) as u8,
            },
            4 => AuthFuzzOp::ResolveRef {
                mode: (rng.next_u64() % 3) as u8,
                profile_slot: (rng.next_u64() % 3) as u8,
            },
            5 => AuthFuzzOp::AdversarialRejectedInput {
                kind: (rng.next_u64() % 6) as u8,
                seed: rng.next_u64(),
            },
            6 => AuthFuzzOp::PermissionReport {
                status_idx: (rng.next_u64() % 3) as u8,
            },
            _ => AuthFuzzOp::AdvanceClock {
                delta_ms: [1_000, 60_000, 310_000][rng.next_usize(3)],
            },
        };
        ops.push(op);
    }
    ops
}

fn bucket_auth_op(op: &AuthFuzzOp) -> usize {
    match op {
        AuthFuzzOp::LoginValid { .. } => 0,
        AuthFuzzOp::Tier1SwitchIdempotent { .. } => 1,
        AuthFuzzOp::Tier2SwitchAndConfirm { .. } => 2,
        AuthFuzzOp::Logout { .. } => 3,
        AuthFuzzOp::ResolveRef { .. } => 4,
        AuthFuzzOp::AdversarialRejectedInput { .. } => 5,
        AuthFuzzOp::PermissionReport { .. } => 6,
        AuthFuzzOp::AdvanceClock { .. } => 7,
    }
}

fn profile_slug(slot: u8) -> &'static str {
    match slot % 3 {
        0 => "work",
        1 => "personal",
        _ => "staging",
    }
}

fn enabled_provider(slot: u8) -> ProviderId {
    if slot.is_multiple_of(2) {
        ProviderId::Gh
    } else {
        ProviderId::Anthropic
    }
}

fn run_auth_sequence(ops: &[AuthFuzzOp], fault_mode: AuthFaultMode) -> Result<(), String> {
    let tmp = FuzzTempDir::new("authd-seq")?;
    let db_path = tmp.path().join("authd.db");
    let (store, _) = AuthStore::open(&db_path).map_err(|e| format!("open store: {e}"))?;
    // Enable `gh` (Tier 1) and `anthropic` (Tier 2/3); leave `openai` disabled for deny tests.
    let cfg = AuthConfig::from_provider_names(["gh", "anthropic"], true)
        .map_err(|e| format!("auth cfg: {e}"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), cfg);
    let exec_calls = Arc::new(AtomicUsize::new(0));
    svc.set_switch_executor(Box::new(CountingSwitchExecutor {
        calls: Arc::clone(&exec_calls),
    }));

    let clock = SimClock::new(10_000);
    let mut idempotency = IdempotencyTable::default();
    let caller = CallerIdentity {
        pid: Some(4242),
        service_id: None,
        role: Some(PeerRole::Client),
    };

    let mut switch_oracle = EffectCounter::new(0);
    let mut expected_profiles: BTreeSet<(ProviderId, String)> = BTreeSet::new();
    let mut secret_fixtures: Vec<String> = Vec::new();
    let mut last_switch_call: Option<(ForwardedServiceCall, u64)> = None;
    let mut key_seq: u64 = 1;

    for (step_idx, op) in ops.iter().enumerate() {
        match op {
            AuthFuzzOp::LoginValid {
                provider_slot,
                profile_slot,
                with_secret,
            } => {
                let provider = enabled_provider(*provider_slot);
                let slug = profile_slug(*profile_slot);
                let secret_marker = format!("owo_fuzz_secret_blob_{step_idx}_{slug}");
                let credential = if *with_secret {
                    secret_fixtures.push(secret_marker.clone());
                    Some(
                        CredentialBlob::from_utf8(secret_marker)
                            .map_err(|e| format!("step {step_idx} cred blob: {e}"))?,
                    )
                } else {
                    None
                };
                let res = svc
                    .login(&LoginRequest {
                        host_id: Some("local".to_owned()),
                        provider,
                        profile: slug.to_owned(),
                        account_label: Some(format!("{slug}@example.invalid")),
                        config_dir: None,
                        expires_at_unix_ms: None,
                        status: None,
                        set_active: Some(false),
                        metadata: Some(BTreeMap::from([("ENV_HINT".to_owned(), "clean".to_owned())])),
                        credential,
                    })
                    .map_err(|e| format!("step {step_idx} valid login: {e}"))?;
                if res.profile != slug {
                    return Err(format!("step {step_idx}: login returned wrong profile slug"));
                }
                expected_profiles.insert((provider, slug.to_owned()));
                let db_count = read_db_profile_count(&db_path)?;
                if db_count != expected_profiles.len() as u64 {
                    return Err(format!(
                        "step {step_idx} login DB count mismatch: observed={db_count}, expected={}",
                        expected_profiles.len()
                    ));
                }
            }
            AuthFuzzOp::Tier1SwitchIdempotent {
                profile_slot,
                replay_same_key,
                conflict_retry,
            } => {
                let slug = profile_slug(*profile_slot);
                let exists = expected_profiles.contains(&(ProviderId::Gh, slug.to_owned()));
                let ik = format!("ik_auth_sw_{key_seq}");
                key_seq += 1;

                let mut args = Map::new();
                args.insert("host_id".into(), json!("local"));
                args.insert("provider".into(), json!("gh"));
                args.insert("profile".into(), json!(slug));
                let call = ForwardedServiceCall {
                    service_id: "auth".into(),
                    action: "switch".into(),
                    arguments: args,
                    timeout_ms: None,
                    call_stack: Vec::new(),
                    deadline_unix_ms: None,
                    idempotency_key: Some(ik.clone()),
                    target_host: None,
                    approval_token: None,
                    caller_pid: caller.pid,
                    caller_service_id: caller.service_id.clone(),
                    caller_role: caller.role,
                };

                let before_exec = exec_calls.load(Ordering::SeqCst) as u64;
                let first = idempotency.run_call_with_clock(&call, &clock, |c| {
                    svc.dispatch_action(&c.action, Value::Object(c.arguments.clone()))
                        .map(|(m, _)| m)
                        .map_err(|e| e.to_error_object())
                });

                if exists {
                    let ok_map = first.map_err(|e| {
                        format!("step {step_idx}: valid Tier 1 switch failed: {e:?}")
                    })?;
                    if ok_map.get("applied") != Some(&Value::Bool(true)) {
                        return Err(format!(
                            "step {step_idx}: Tier 1 switch did not report applied=true"
                        ));
                    }
                    switch_oracle.record_committed(1);
                    switch_oracle.verify_owner_effects(
                        &format!("step {step_idx} tier1 switch"),
                        exec_calls.load(Ordering::SeqCst) as u64,
                    )?;
                    let active = read_db_active_profile(&db_path, ProviderId::Gh)?;
                    if active.as_deref() != Some(slug) {
                        return Err(format!(
                            "step {step_idx}: authd.db active gh profile={active:?}, expected {slug}"
                        ));
                    }

                    if *replay_same_key {
                        let before_replay = exec_calls.load(Ordering::SeqCst) as u64;
                        if fault_mode == AuthFaultMode::DuplicateTier1SwitchOnReplay {
                            // Deliberate fault: bypasses IdempotencyTable and re-executes the real
                            // Tier 1 switch (leaving `active == Some(slug)` IDENTICAL in authd.db,
                            // while SwitchExecutor ran twice!).
                            let _ = svc.switch(&SwitchRequest {
                                host_id: Some("local".to_owned()),
                                provider: ProviderId::Gh,
                                profile: slug.to_owned(),
                                active_sessions: Vec::new(),
                                require_immediate: false,
                            });
                        } else {
                            let replay = idempotency
                                .run_call_with_clock(&call, &clock, |c| {
                                    svc.dispatch_action(
                                        &c.action,
                                        Value::Object(c.arguments.clone()),
                                    )
                                    .map(|(m, _)| m)
                                    .map_err(|e| e.to_error_object())
                                })
                                .map_err(|e| {
                                    format!("step {step_idx}: idempotent switch replay failed: {e:?}")
                                })?;
                            if replay != ok_map {
                                return Err(format!(
                                    "step {step_idx}: switch replay returned divergent payload"
                                ));
                            }
                        }
                        switch_oracle.record_replayed();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} switch replay"),
                            before_replay,
                            exec_calls.load(Ordering::SeqCst) as u64,
                        )?;
                    }

                    if *conflict_retry {
                        let other_slug = profile_slug(profile_slot.wrapping_add(1));
                        let mut bad_args = Map::new();
                        bad_args.insert("host_id".into(), json!("local"));
                        bad_args.insert("provider".into(), json!("gh"));
                        bad_args.insert("profile".into(), json!(other_slug));
                        let conflict_call = ForwardedServiceCall {
                            arguments: bad_args,
                            ..call.clone()
                        };
                        let before_conflict = exec_calls.load(Ordering::SeqCst) as u64;
                        let err = idempotency.run_call_with_clock(&conflict_call, &clock, |c| {
                            svc.dispatch_action(&c.action, Value::Object(c.arguments.clone()))
                                .map(|(m, _)| m)
                                .map_err(|e| e.to_error_object())
                        });
                        match err {
                            Err(obj) if obj.code == ErrorCode::Conflict => {}
                            other => {
                                return Err(format!(
                                    "step {step_idx}: conflicting switch idempotency_key must fail with Conflict, got {other:?}"
                                ));
                            }
                        }
                        switch_oracle.record_denied();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} switch conflict"),
                            before_conflict,
                            exec_calls.load(Ordering::SeqCst) as u64,
                        )?;
                    }
                    last_switch_call = Some((call, clock.now_ms()));
                } else {
                    if first.is_ok() {
                        return Err(format!(
                            "step {step_idx}: switch on missing profile '{slug}' failed OPEN"
                        ));
                    }
                    switch_oracle.record_denied();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} missing profile switch"),
                        before_exec,
                        exec_calls.load(Ordering::SeqCst) as u64,
                    )?;
                }
            }
            AuthFuzzOp::Tier2SwitchAndConfirm {
                profile_slot,
                confirm_with_valid_id,
            } => {
                let slug = profile_slug(*profile_slot);
                let exists = expected_profiles.contains(&(ProviderId::Anthropic, slug.to_owned()));
                let before_active = read_db_active_profile(&db_path, ProviderId::Anthropic)?;
                let sw = svc.switch(&SwitchRequest {
                    host_id: Some("local".to_owned()),
                    provider: ProviderId::Anthropic,
                    profile: slug.to_owned(),
                    active_sessions: vec!["sess-active".to_owned()],
                    require_immediate: false,
                });
                if !exists {
                    if sw.is_ok() {
                        return Err(format!(
                            "step {step_idx}: Tier 2 switch on missing profile '{slug}' failed OPEN"
                        ));
                    }
                    switch_oracle.record_denied();
                    continue;
                }
                let sw_res = sw.map_err(|e| format!("step {step_idx} tier2 switch: {e}"))?;
                if !sw_res.requires_confirm || sw_res.applied {
                    return Err(format!(
                        "step {step_idx}: Tier 2/3 switch must require confirmation without immediately applying"
                    ));
                }
                // Active profile MUST remain unchanged before explicit confirmation.
                let during_active = read_db_active_profile(&db_path, ProviderId::Anthropic)?;
                if during_active != before_active {
                    return Err(format!(
                        "step {step_idx}: unconfirmed Tier 2/3 switch mutated active profile prematurely"
                    ));
                }
                let handoff_id = sw_res
                    .handoff
                    .as_ref()
                    .map(|h| h.handoff_id.clone())
                    .ok_or_else(|| format!("step {step_idx}: missing handoff_id"))?;
                if *confirm_with_valid_id {
                    let confirmed = svc
                        .switch_confirm(&SwitchConfirmRequest {
                            handoff_id,
                            host_id: Some("local".to_owned()),
                            approve: true,
                        })
                        .map_err(|e| format!("step {step_idx} switch_confirm: {e}"))?;
                    if !confirmed.applied {
                        return Err(format!(
                            "step {step_idx}: switch_confirm did not apply active profile"
                        ));
                    }
                    let after_active = read_db_active_profile(&db_path, ProviderId::Anthropic)?;
                    if after_active.as_deref() != Some(slug) {
                        return Err(format!(
                            "step {step_idx}: authd.db active anthropic profile={after_active:?}, expected {slug}"
                        ));
                    }
                } else {
                    // Forged handoff_id MUST fail closed and leave active profile untouched.
                    if svc
                        .switch_confirm(&SwitchConfirmRequest {
                            handoff_id: "ho_forged_nonexistent_id".to_owned(),
                            host_id: Some("local".to_owned()),
                            approve: true,
                        })
                        .is_ok()
                    {
                        return Err(format!(
                            "step {step_idx}: forged switch_confirm failed OPEN"
                        ));
                    }
                    switch_oracle.record_denied();
                    if read_db_active_profile(&db_path, ProviderId::Anthropic)? != before_active {
                        return Err(format!(
                            "step {step_idx}: forged switch_confirm mutated active profile"
                        ));
                    }
                }
            }
            AuthFuzzOp::Logout {
                provider_slot,
                profile_slot,
            } => {
                let provider = enabled_provider(*provider_slot);
                let slug = profile_slug(*profile_slot);
                let existed = expected_profiles.contains(&(provider, slug.to_owned()));
                let res = svc.logout(&LogoutRequest {
                    host_id: Some("local".to_owned()),
                    provider,
                    profile: Some(slug.to_owned()),
                });
                if existed {
                    let _ = res.map_err(|e| format!("step {step_idx} valid logout: {e}"))?;
                    // Logout clears Keychain ref & active flag and sets status = 'needs_login'
                    // while retaining the profile metadata row in `auth_profiles`.
                    let row = read_db_profile_status_and_active(&db_path, provider, slug)?;
                    match row {
                        Some((status, is_active, keychain_ref))
                            if status == "needs_login"
                                && is_active == 0
                                && keychain_ref.is_none() => {}
                        other => {
                            return Err(format!(
                                "step {step_idx}: post-logout auth_profiles row mismatch: {other:?}"
                            ));
                        }
                    }
                } else if res.is_ok() {
                    return Err(format!(
                        "step {step_idx}: logout on missing profile '{slug}' failed OPEN"
                    ));
                }
                let db_count = read_db_profile_count(&db_path)?;
                if db_count != expected_profiles.len() as u64 {
                    return Err(format!(
                        "step {step_idx}: logout DB profile count mismatch ({db_count} != {})",
                        expected_profiles.len()
                    ));
                }
            }
            AuthFuzzOp::ResolveRef { mode, profile_slot } => {
                let before_profiles = read_db_profile_count(&db_path)?;
                let before_exec = exec_calls.load(Ordering::SeqCst) as u64;
                match mode % 3 {
                    0 => {
                        // Wildcard `host_id = "all"` MUST fail closed.
                        if svc
                            .resolve_ref(&ResolveRefRequest {
                                host_id: Some("all".to_owned()),
                                provider: ProviderId::Anthropic,
                                profile: None,
                            })
                            .is_ok()
                        {
                            return Err(format!(
                                "step {step_idx}: resolve_ref(host_id='all') failed OPEN"
                            ));
                        }
                        switch_oracle.record_denied();
                    }
                    1 => {
                        // Disabled provider (`openai`) MUST fail closed.
                        if svc
                            .resolve_ref(&ResolveRefRequest {
                                host_id: Some("local".to_owned()),
                                provider: ProviderId::Openai,
                                profile: None,
                            })
                            .is_ok()
                        {
                            return Err(format!(
                                "step {step_idx}: resolve_ref on disabled openai failed OPEN"
                            ));
                        }
                        if fault_mode == AuthFaultMode::MutateDbOnDeniedCall {
                            let _ = svc.login(&LoginRequest {
                                host_id: Some("local".to_owned()),
                                provider: ProviderId::Gh,
                                profile: "rogue-injected".to_owned(),
                                account_label: None,
                                config_dir: None,
                                expires_at_unix_ms: None,
                                status: None,
                                set_active: Some(false),
                                metadata: None,
                                credential: None,
                            });
                        }
                        switch_oracle.record_denied();
                    }
                    _ => {
                        let slug = profile_slug(*profile_slot);
                        let res = svc.resolve_ref(&ResolveRefRequest {
                            host_id: Some("local".to_owned()),
                            provider: ProviderId::Gh,
                            profile: Some(slug.to_owned()),
                        });
                        let exists =
                            expected_profiles.contains(&(ProviderId::Gh, slug.to_owned()));
                        if exists {
                            let resolved =
                                res.map_err(|e| format!("step {step_idx} resolve_ref: {e}"))?;
                            if resolved.profile != slug {
                                return Err(format!(
                                    "step {step_idx}: resolve_ref returned wrong profile"
                                ));
                            }
                        } else if res.is_ok() {
                            return Err(format!(
                                "step {step_idx}: resolve_ref on missing profile failed OPEN"
                            ));
                        }
                    }
                }
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} resolve_ref db"),
                    before_profiles,
                    read_db_profile_count(&db_path)?,
                )?;
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} resolve_ref exec"),
                    before_exec,
                    exec_calls.load(Ordering::SeqCst) as u64,
                )?;
            }
            AuthFuzzOp::AdversarialRejectedInput { kind, seed } => {
                let before_profiles = read_db_profile_count(&db_path)?;
                let before_exec = exec_calls.load(Ordering::SeqCst) as u64;
                match kind % 6 {
                    0 => {
                        // Randomized adversarial slug (path traversal / NUL / leading dash).
                        let bad_slug = match seed % 4 {
                            0 => format!("../escape_{seed}"),
                            1 => format!("-dash_{seed}"),
                            2 => format!("nul\0byte_{seed}"),
                            _ => "a".repeat(120),
                        };
                        if svc
                            .login(&LoginRequest {
                                host_id: Some("local".to_owned()),
                                provider: ProviderId::Gh,
                                profile: bad_slug.clone(),
                                account_label: None,
                                config_dir: None,
                                expires_at_unix_ms: None,
                                status: None,
                                set_active: Some(false),
                                metadata: None,
                                credential: None,
                            })
                            .is_ok()
                        {
                            return Err(format!(
                                "step {step_idx}: adversarial slug '{bad_slug:?}' failed OPEN"
                            ));
                        }
                    }
                    1 => {
                        // Raw Bearer token in metadata MUST fail closed with SecretRejected.
                        let bearer =
                            format!("{} FuzzToken{seed:016x}", ["B", "e", "a", "r", "e", "r"].concat());
                        match svc.login(&LoginRequest {
                            host_id: Some("local".to_owned()),
                            provider: ProviderId::Gh,
                            profile: "secret-meta".to_owned(),
                            account_label: None,
                            config_dir: None,
                            expires_at_unix_ms: None,
                            status: None,
                            set_active: Some(false),
                            metadata: Some(BTreeMap::from([("HINT".to_owned(), bearer)])),
                            credential: None,
                        }) {
                            Err(AuthError::SecretRejected { .. }) => {}
                            other => {
                                return Err(format!(
                                    "step {step_idx}: raw Bearer in metadata must fail with SecretRejected, got {other:?}"
                                ));
                            }
                        }
                    }
                    2 => {
                        // Disabled provider login MUST fail closed.
                        match svc.login(&LoginRequest {
                            host_id: Some("local".to_owned()),
                            provider: ProviderId::Openai,
                            profile: "blocked".to_owned(),
                            account_label: None,
                            config_dir: None,
                            expires_at_unix_ms: None,
                            status: None,
                            set_active: Some(false),
                            metadata: None,
                            credential: None,
                        }) {
                            Err(AuthError::ProviderDisabled { .. }) => {}
                            other => {
                                return Err(format!(
                                    "step {step_idx}: disabled provider login failed OPEN: {other:?}"
                                ));
                            }
                        }
                    }
                    3 => {
                        // Extra unknown field on resolve_ref MUST be rejected by deny_unknown_fields.
                        if svc
                            .dispatch_action(
                                "auth.resolve_ref",
                                json!({
                                    "host_id": "local",
                                    "provider": "gh",
                                    "return_raw_secret": true
                                }),
                            )
                            .is_ok()
                        {
                            return Err(format!(
                                "step {step_idx}: unknown resolve_ref field failed OPEN"
                            ));
                        }
                    }
                    4 => {
                        // Oversized metadata (>4 KiB) MUST fail closed.
                        let huge: BTreeMap<String, String> = (0..18)
                            .map(|i| (format!("K_{i}"), "x".repeat(300)))
                            .collect();
                        if svc
                            .login(&LoginRequest {
                                host_id: Some("local".to_owned()),
                                provider: ProviderId::Anthropic,
                                profile: "oversized".to_owned(),
                                account_label: None,
                                config_dir: None,
                                expires_at_unix_ms: None,
                                status: None,
                                set_active: Some(false),
                                metadata: Some(huge),
                                credential: None,
                            })
                            .is_ok()
                        {
                            return Err(format!(
                                "step {step_idx}: oversized metadata failed OPEN"
                            ));
                        }
                    }
                    _ => {
                        // Unknown action MUST fail closed.
                        if svc.dispatch_action("auth.nonexistent_backdoor", json!({})).is_ok() {
                            return Err(format!(
                                "step {step_idx}: unknown auth action failed OPEN"
                            ));
                        }
                    }
                }
                switch_oracle.record_denied();
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} adversarial db"),
                    before_profiles,
                    read_db_profile_count(&db_path)?,
                )?;
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} adversarial exec"),
                    before_exec,
                    exec_calls.load(Ordering::SeqCst) as u64,
                )?;
            }
            AuthFuzzOp::PermissionReport { status_idx } => {
                let status = match status_idx % 3 {
                    0 => TccStatus::Granted,
                    1 => TccStatus::Denied,
                    _ => TccStatus::NotDetermined,
                };
                let _ = svc
                    .perm_report(PermReportRequest {
                        host_id: Some("local".to_owned()),
                        bundle_id: "dev.owo.hw-broker".to_owned(),
                        permission: None,
                        status: None,
                        permissions: Some(vec![PermReportEntry {
                            permission: "input_monitoring".to_owned(),
                            status,
                        }]),
                    })
                    .map_err(|e| format!("step {step_idx} perm_report: {e}"))?;
                let listed = svc
                    .perm_list(&PermListRequest {
                        host_id: Some("local".to_owned()),
                        bundle_id: Some("dev.owo.hw-broker".to_owned()),
                    })
                    .map_err(|e| format!("step {step_idx} perm_list: {e}"))?;
                let found = listed
                    .items
                    .iter()
                    .find(|item| item.permission == "input_monitoring")
                    .map(|item| item.status);
                if found != Some(status) {
                    return Err(format!(
                        "step {step_idx}: perm_list returned {found:?} after reporting {status:?}"
                    ));
                }
            }
            AuthFuzzOp::AdvanceClock { delta_ms } => {
                clock.advance_ms(*delta_ms);
                // Exercise cross-step IdempotencyTable TTL behavior when a previous switch exists.
                if let Some((ref prev_call, committed_at)) = last_switch_call {
                    let age = clock.now_ms().saturating_sub(committed_at);
                    let before_exec = exec_calls.load(Ordering::SeqCst) as u64;
                    let res = idempotency.run_call_with_clock(prev_call, &clock, |c| {
                        svc.dispatch_action(&c.action, Value::Object(c.arguments.clone()))
                            .map(|(m, _)| m)
                            .map_err(|e| e.to_error_object())
                    });
                    if age < DEFAULT_IDEMPOTENCY_TTL_MS {
                        let _ = res.map_err(|e| {
                            format!("step {step_idx}: in-TTL switch replay failed: {e:?}")
                        })?;
                        switch_oracle.record_replayed();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} in-TTL cross-step replay"),
                            before_exec,
                            exec_calls.load(Ordering::SeqCst) as u64,
                        )?;
                    } else if res.is_ok() {
                        // Expired key re-executed cleanly once.
                        switch_oracle.record_committed(1);
                        switch_oracle.verify_owner_effects(
                            &format!("step {step_idx} expired cross-step switch"),
                            exec_calls.load(Ordering::SeqCst) as u64,
                        )?;
                        last_switch_call = Some((prev_call.clone(), clock.now_ms()));
                    } else {
                        // Profile may have been logged out after original switch; failed retry must
                        // still record zero SwitchExecutor invocations.
                        switch_oracle.record_denied();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} expired logged-out switch"),
                            before_exec,
                            exec_calls.load(Ordering::SeqCst) as u64,
                        )?;
                        last_switch_call = None;
                    }
                }
            }
        }
    }

    // Independent security invariant: ZERO raw credential bytes ever persist inside `authd.db`!
    if !secret_fixtures.is_empty() && db_path.exists() {
        let raw_db = fs::read(&db_path).map_err(|e| format!("read authd.db bytes: {e}"))?;
        for secret in &secret_fixtures {
            if raw_db
                .windows(secret.len())
                .any(|w| w == secret.as_bytes())
            {
                return Err("raw credential secret leaked into authd.db on disk!".to_owned());
            }
        }
    }

    switch_oracle.verify_owner_effects(
        "final authd SwitchExecutor count",
        exec_calls.load(Ordering::SeqCst) as u64,
    )?;
    let final_db_profiles = read_db_profile_count(&db_path)?;
    if final_db_profiles != expected_profiles.len() as u64 {
        return Err(format!(
            "final authd.db profile count mismatch ({final_db_profiles} != {})",
            expected_profiles.len()
        ));
    }
    Ok(())
}

#[test]
fn layer4_owo_authd_stateful_profile_switch_and_secret_boundary_fuzzer() -> TestResult {
    let budget = FuzzBudget::from_env(0x0628_0003_0001, 40, 12, 22);
    let report = run_stateful_fuzzer(
        "owo-authd",
        "profile_switch_handoff_permissions_and_idempotency",
        budget,
        8,
        generate_auth_sequence,
        bucket_auth_op,
        |ops| run_auth_sequence(ops, AuthFaultMode::None),
    )
    .map_err(|fail| fail.to_string())?;
    assert!(report.total_ops >= budget.sequences * budget.min_len);
    println!("{}", report.to_json());
    Ok(())
}

#[test]
fn layer4_owo_authd_fault_injected_oracle_catches_duplicate_switch_and_denied_write() -> TestResult
{
    let mut rng = SplitMix64::new(0x0628_DEAD_0003);

    // 1. Duplicate Tier 1 switch execution on idempotent replay (identical final active profile).
    let mut noisy_sw = generate_auth_sequence(&mut rng, 10);
    noisy_sw.push(AuthFuzzOp::LoginValid {
        provider_slot: 0,
        profile_slot: 1,
        with_secret: false,
    });
    noisy_sw.push(AuthFuzzOp::Tier1SwitchIdempotent {
        profile_slot: 1,
        replay_same_key: true,
        conflict_retry: false,
    });
    let sw_err = run_auth_sequence(&noisy_sw, AuthFaultMode::DuplicateTier1SwitchOnReplay)
        .err()
        .ok_or("independent SwitchExecutor oracle MUST catch duplicate switch execution on replay")?;
    assert!(
        sw_err.contains("forbidden mutation on denied/replayed call"),
        "expected switch replay diagnostic, got: {sw_err}"
    );
    let shrunk_sw = shrink_failing_sequence(&noisy_sw, |cand| {
        run_auth_sequence(cand, AuthFaultMode::DuplicateTier1SwitchOnReplay).is_err()
    });
    assert!(
        shrunk_sw.len() <= 2,
        "shrinker must reduce 12-op duplicate-switch fault to <= 2 ops; got {shrunk_sw:?}"
    );

    // 2. Unauthorized DB mutation during a denied disabled-provider resolve_ref.
    let mut noisy_deny = generate_auth_sequence(&mut rng, 10);
    noisy_deny.push(AuthFuzzOp::ResolveRef {
        mode: 1,
        profile_slot: 0,
    });
    let deny_err = run_auth_sequence(&noisy_deny, AuthFaultMode::MutateDbOnDeniedCall)
        .err()
        .ok_or("independent authd.db oracle MUST catch unauthorized mutation on denied call")?;
    assert!(
        deny_err.contains("forbidden mutation on denied/replayed call"),
        "expected denied DB mutation diagnostic, got: {deny_err}"
    );
    let shrunk_deny = shrink_failing_sequence(&noisy_deny, |cand| {
        run_auth_sequence(cand, AuthFaultMode::MutateDbOnDeniedCall).is_err()
    });
    assert_eq!(
        shrunk_deny.len(),
        1,
        "shrinker must reduce 11-op denied-mutation fault to 1 op; got {shrunk_deny:?}"
    );
    println!(
        "{}",
        json!({
            "tier": 4,
            "crate": "owo-authd",
            "self_test": "duplicate_switch_and_denied_db_mutation_caught_and_shrunk",
            "switch_shrunk_len": shrunk_sw.len(),
            "deny_shrunk_len": shrunk_deny.len(),
            "status": "verified"
        })
    );
    Ok(())
}
