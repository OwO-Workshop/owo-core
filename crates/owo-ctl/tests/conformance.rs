//! Conformance, security, transport, and simulation tests for `owo-ctl`.
//!
//! Strictly adheres to `RULE-025`: zero `unwrap()`, `expect()`, or `panic!()`.

use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use owo_ctl::{
    AbilitiesGetParams, AbilitiesGetResult, AbilityManifest, AuditToken, BackoffConfig,
    ClientIdentity, CommandSpec, ConfigChangedParams, ConfigGetParams, ConfigGetResult,
    ConfigSetParams, ConfigSetResult, CtlClient, CtlError, CtlServerSession, CtlUnixListener,
    DirWatcher, Envelope, ErrorCode, ErrorObject, EventEmitParams, EventSubscribeParams,
    FrameDecoder, HealthGetParams, HealthGetResult, HealthReportParams, HelloParams, HelloResult,
    HelloSnapshot, HubDrainingParams, HubDrainingReason, HubHandoffMode, INVALID_AUDIT_TOKEN,
    LEGACY_V1_VERSION_STR, LaunchdActivationOutcome, MAX_FRAME_BYTES, MAX_JSON_DEPTH,
    MAX_STATE_PAYLOAD_BYTES, MAX_SUN_PATH_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PeerAuthPolicy, PeerCodeSigningIdentity, PeerRole, PollInterest,
    ProductAbilitiesRecord, ProtocolCompat, ProtocolTransport, ProtocolVersion, ReconnectMachine,
    ReconnectState, RegisterParams, ResolvedPeerAuth, RiskTier, ServerConfig, ServiceHealthStatus,
    SplitStream, StateDeltaParams, StateEntry, StateGetParams, StateGetResult, StatePublishParams,
    StateWatchParams, StateWatchResult, SummaryState, ThemePreset, check_json_depth,
    classify_compat, decode_frame, encode_frame, ensure_socket_dir, event_topic_matches_service,
    is_pid_descendant_of, is_valid_config_file, is_valid_event_topic, is_valid_state_key,
    is_valid_surface_id, negotiate, query_self_code_signing, resolve_peer_auth_for_build, resolve_socket_path_with,
    validate_audit_token_fields, validate_launchd_activation_peer, validate_peer_code_signing,
    validate_socket_path, verify_socket_file, wait_ready,
};
use serde_json::{Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempTestDir {
    path: PathBuf,
}

fn is_forbidden_temp_path(path: &Path) -> bool {
    path.starts_with(Path::new("/tmp")) || path.starts_with(Path::new("/private/tmp"))
}

fn reject_forbidden_temp_base(base: &Path) -> TestResult {
    if base
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return Err(
            format!("refusing temp directory with '..' traversal: {}", base.display()).into(),
        );
    }
    let resolved = if base.is_absolute() {
        base.to_path_buf()
    } else {
        std::env::current_dir()?.join(base)
    };
    if is_forbidden_temp_path(&resolved) {
        return Err(format!("refusing shared temp directory: {}", base.display()).into());
    }
    for ancestor in resolved.ancestors() {
        if let Ok(canon) = fs::canonicalize(ancestor) {
            if is_forbidden_temp_path(&canon) {
                return Err(format!(
                    "refusing temp directory resolving under shared tmp: {} -> {}",
                    base.display(),
                    canon.display()
                )
                .into());
            }
            break;
        }
    }
    Ok(())
}

fn resolve_test_temp_base(
    owo_test_tmpdir: Option<PathBuf>,
    darwin_user_tmpdir: Option<PathBuf>,
    tmpdir: Option<PathBuf>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    owo_test_tmpdir
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| darwin_user_tmpdir.filter(|p| !p.as_os_str().is_empty()))
        .or_else(|| tmpdir.filter(|p| !p.as_os_str().is_empty()))
        .ok_or_else(|| {
            "none of OWO_TEST_TMPDIR, _CS_DARWIN_USER_TEMP_DIR, or TMPDIR is set".into()
        })
}

impl TempTestDir {
    fn create(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let base = resolve_test_temp_base(
            std::env::var_os("OWO_TEST_TMPDIR").map(PathBuf::from),
            owo_ctl::darwin_user_temp_dir(),
            std::env::var_os("TMPDIR").map(PathBuf::from),
        )?;
        Self::create_in(&base, prefix)
    }

    fn create_in(base: &Path, prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        reject_forbidden_temp_base(base)?;
        fs::create_dir_all(base)?;
        if is_forbidden_temp_path(&fs::canonicalize(base)?) {
            return Err(
                format!("refusing canonical shared temp directory: {}", base.display()).into(),
            );
        }
        let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("protocols")
        .join("owo-ctl")
        .join("v1")
        .join("fixtures")
}

fn decode_hex(hex: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if !hex.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for idx in (0..bytes.len()).step_by(2) {
        let s = std::str::from_utf8(&bytes[idx..idx + 2])?;
        out.push(u8::from_str_radix(s, 16)?);
    }
    Ok(out)
}

#[test]
fn golden_valid_frames_roundtrip_and_typed_models() -> TestResult {
    let raw = fs::read_to_string(fixtures_dir().join("valid-frames.json"))?;
    let doc: Value = serde_json::from_str(&raw)?;
    let vectors = doc
        .get("vectors")
        .and_then(Value::as_array)
        .ok_or("missing vectors array")?;
    if vectors.len() < 12 {
        return Err(format!("expected >= 12 valid vectors, got {}", vectors.len()).into());
    }

    for vec in vectors {
        let id = vec
            .get("id")
            .and_then(Value::as_str)
            .ok_or("vector missing id")?;
        let frame_hex = vec
            .get("frame_hex")
            .and_then(Value::as_str)
            .ok_or("vector missing frame_hex")?;
        let expected_env_val = vec.get("envelope").ok_or("vector missing envelope")?;

        let wire = decode_hex(frame_hex)?;
        let decoded = decode_frame(&wire, MAX_FRAME_BYTES)?;
        let re_encoded = encode_frame(&decoded, MAX_FRAME_BYTES)?;
        let re_decoded = decode_frame(&re_encoded, MAX_FRAME_BYTES)?;
        if decoded != re_decoded {
            return Err(format!("vector '{id}' roundtrip mismatch").into());
        }

        let roundtrip_val = serde_json::to_value(&decoded)?;
        if &roundtrip_val != expected_env_val {
            return Err(format!("vector '{id}' JSON mismatch").into());
        }

        // Validate strongly typed payload models for each vector.
        if let Some(schema) = vec.get("payload_schema").and_then(Value::as_str) {
            let field = vec
                .get("payload_field")
                .and_then(Value::as_str)
                .unwrap_or("params");
            let payload_val = expected_env_val
                .get(field)
                .ok_or("missing payload_field")?
                .clone();
            match schema {
                "hello.schema.json#/$defs/helloParams" => {
                    let parsed: HelloParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "hello.schema.json#/$defs/helloResult" => {
                    let parsed: HelloResult = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "hello.schema.json#/$defs/registerParams" => {
                    let parsed: RegisterParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "abilities.schema.json#/$defs/abilitiesGetParams" => {
                    let parsed: AbilitiesGetParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "abilities.schema.json#/$defs/abilitiesGetResult" => {
                    let parsed: AbilitiesGetResult = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "error.schema.json" => {
                    let parsed: ErrorObject = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "health.schema.json#/$defs/healthReportParams" => {
                    let parsed: HealthReportParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "health.schema.json#/$defs/healthGetResult" => {
                    let _parsed: HealthGetResult = serde_json::from_value(payload_val)?;
                }
                "theme-config.schema.json#/$defs/configGetParams" => {
                    let parsed: ConfigGetParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "theme-config.schema.json#/$defs/configGetResult" => {
                    let parsed: ConfigGetResult = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "theme-config.schema.json#/$defs/configChangedParams" => {
                    let parsed: ConfigChangedParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "state.schema.json#/$defs/statePublishParams" => {
                    let parsed: StatePublishParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "state.schema.json#/$defs/stateGetParams" => {
                    let parsed: StateGetParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "state.schema.json#/$defs/stateGetResult" => {
                    let parsed: StateGetResult = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "state.schema.json#/$defs/stateWatchParams" => {
                    let parsed: StateWatchParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "state.schema.json#/$defs/stateWatchResult" => {
                    let parsed: StateWatchResult = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "state.schema.json#/$defs/stateDeltaParams" => {
                    let parsed: StateDeltaParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "update.schema.json#/$defs/hubDrainingParams" => {
                    let parsed: HubDrainingParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "event.schema.json#/$defs/eventSubscribeParams" => {
                    let parsed: EventSubscribeParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "event.schema.json#/$defs/eventEmitParams" => {
                    let parsed: EventEmitParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "theme-config.schema.json#/$defs/configSetParams" => {
                    let parsed: ConfigSetParams = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                "theme-config.schema.json#/$defs/configSetResult" => {
                    let parsed: ConfigSetResult = serde_json::from_value(payload_val)?;
                    parsed.validate()?;
                }
                // Retired pre-microkernel schemas: envelope wire framing was already verified above.
                "command.schema.json#/$defs/commandInvokeParams"
                | "command.schema.json#/$defs/commandInvokeResult"
                | "theme-config.schema.json#/$defs/themeSetParams"
                | "theme-config.schema.json#/$defs/configValidateParams"
                | "update.schema.json#/$defs/updateCheckParams"
                | "update.schema.json#/$defs/updateCheckResult"
                | "update.schema.json#/$defs/updatePrepareParams"
                | "update.schema.json#/$defs/updatePrepareResult"
                | "update.schema.json#/$defs/updateDrainParams"
                | "update.schema.json#/$defs/updateDrainResult"
                | "update.schema.json#/$defs/updateApplyParams"
                | "update.schema.json#/$defs/updateApplyResult"
                | "job.schema.json#/$defs/jobStatusParams"
                | "job.schema.json#/$defs/jobProgressParams"
                | "job.schema.json#/$defs/jobCancelParams"
                | "ui.schema.json#/$defs/uiOpenParams"
                | "ui.schema.json#/$defs/uiCloseParams"
                | "ui.schema.json#/$defs/uiCloseResult"
                | "ui.schema.json#/$defs/uiActiveSurfaceResult"
                | "lifecycle.schema.json#/$defs/lifecycleCloseWindowsParams"
                | "lifecycle.schema.json#/$defs/lifecycleCloseWindowsResult"
                | "lifecycle.schema.json#/$defs/lifecycleQuitParams"
                | "lifecycle.schema.json#/$defs/lifecycleQuitResult"
                | "component.schema.json#/$defs/componentActionParams"
                | "approval.schema.json#/$defs/approvalStatusParams"
                | "approval.schema.json#/$defs/approvalStatusResult"
                | "approval.schema.json#/$defs/approvalCancelParams" => {}
                other => return Err(format!("unhandled payload_schema '{other}'").into()),
            }
        }
    }
    Ok(())
}

#[test]
fn golden_invalid_frames_all_rejected() -> TestResult {
    let raw = fs::read_to_string(fixtures_dir().join("invalid-frames.json"))?;
    let doc: Value = serde_json::from_str(&raw)?;
    let vectors = doc
        .get("vectors")
        .and_then(Value::as_array)
        .ok_or("missing vectors array")?;
    if vectors.len() < 10 {
        return Err(format!("expected >= 10 invalid vectors, got {}", vectors.len()).into());
    }

    for vec in vectors {
        let id = vec
            .get("id")
            .and_then(Value::as_str)
            .ok_or("vector missing id")?;
        let kind = vec
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("vector missing kind")?;
        let expected_error = vec
            .get("expected_error")
            .and_then(Value::as_str)
            .ok_or("vector missing expected_error")?;

        match kind {
            "wire" => {
                let bytes = if let Some(hex) = vec.get("frame_hex").and_then(Value::as_str) {
                    decode_hex(hex)?
                } else if let Some(decl) = vec.get("declared_length").and_then(Value::as_u64) {
                    let decl_u32 = u32::try_from(decl)?;
                    let payload = vec
                        .get("payload_utf8")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut buf = Vec::with_capacity(4 + payload.len());
                    buf.extend_from_slice(&decl_u32.to_be_bytes());
                    buf.extend_from_slice(payload.as_bytes());
                    buf
                } else if let Some(depth) = vec.get("nested_depth").and_then(Value::as_u64) {
                    let d = usize::try_from(depth)?;
                    let mut payload = Vec::with_capacity(d * 2 + 1);
                    payload.resize(d, b'[');
                    payload.push(b'0');
                    payload.resize(d * 2 + 1, b']');
                    let mut buf = Vec::with_capacity(4 + payload.len());
                    buf.extend_from_slice(&u32::try_from(payload.len())?.to_be_bytes());
                    buf.extend_from_slice(&payload);
                    buf
                } else if let Some(raw_utf8) = vec.get("raw_utf8").and_then(Value::as_str) {
                    raw_utf8.as_bytes().to_vec()
                } else {
                    return Err(format!("unsupported wire vector '{id}'").into());
                };

                match decode_frame(&bytes, MAX_FRAME_BYTES) {
                    Ok(_) => return Err(format!("wire vector '{id}' unexpectedly passed").into()),
                    Err(err) => {
                        if err.error_code().as_str() != expected_error {
                            return Err(format!(
                                "wire vector '{id}': expected {expected_error}, got {}",
                                err.error_code()
                            )
                            .into());
                        }
                    }
                }
            }
            "schema" => {
                let env_val = vec.get("envelope").ok_or("missing envelope")?.clone();
                let env_res = serde_json::from_value::<Envelope>(env_val.clone());

                if let Some(payload_schema) = vec.get("payload_schema").and_then(Value::as_str) {
                    let field = vec
                        .get("payload_field")
                        .and_then(Value::as_str)
                        .unwrap_or("params");
                    let payload_val = env_val.get(field).ok_or("missing payload_field")?.clone();
                    let payload_res: Result<(), CtlError> = match payload_schema {
                        "error.schema.json" => {
                            serde_json::from_value::<ErrorObject>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "hello.schema.json#/$defs/helloParams" => {
                            serde_json::from_value::<HelloParams>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "hello.schema.json#/$defs/registerParams" => {
                            serde_json::from_value::<RegisterParams>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "abilities.schema.json#/$defs/abilitiesGetResult" => {
                            serde_json::from_value::<AbilitiesGetResult>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "health.schema.json#/$defs/healthGetParams" => {
                            serde_json::from_value::<HealthGetParams>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "theme-config.schema.json#/$defs/configGetParams" => {
                            serde_json::from_value::<ConfigGetParams>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "theme-config.schema.json#/$defs/configChangedParams" => {
                            serde_json::from_value::<ConfigChangedParams>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "state.schema.json#/$defs/statePublishParams" => {
                            serde_json::from_value::<StatePublishParams>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "state.schema.json#/$defs/stateDeltaParams" => {
                            serde_json::from_value::<StateDeltaParams>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "event.schema.json#/$defs/eventEmitParams" => {
                            serde_json::from_value::<EventEmitParams>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "update.schema.json#/$defs/hubDrainingParams" => {
                            serde_json::from_value::<HubDrainingParams>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        "theme-config.schema.json#/$defs/configSetParams" => {
                            serde_json::from_value::<ConfigSetParams>(payload_val)
                                .map_err(|e| CtlError::InvalidParams(e.to_string()))
                                .and_then(|p| p.validate())
                        }
                        // Retired pre-microkernel payload schemas.
                        "command.schema.json#/$defs/commandInvokeParams"
                        | "theme-config.schema.json#/$defs/themeSetParams"
                        | "update.schema.json#/$defs/updateCheckParams"
                        | "update.schema.json#/$defs/updateCheckResult"
                        | "update.schema.json#/$defs/updateDrainParams"
                        | "update.schema.json#/$defs/updateApplyParams"
                        | "job.schema.json#/$defs/jobProgressParams"
                        | "approval.schema.json#/$defs/approvalStatusParams"
                        | "ui.schema.json#/$defs/uiCloseParams"
                        | "lifecycle.schema.json#/$defs/lifecycleCloseWindowsParams"
                        | "lifecycle.schema.json#/$defs/lifecycleQuitParams"
                        | "lifecycle.schema.json#/$defs/lifecycleQuitResult" => continue,
                        other => return Err(format!("unhandled schema '{other}'").into()),
                    };

                    match payload_res {
                        Ok(()) => {
                            return Err(format!(
                                "schema vector '{id}' unexpectedly passed payload validation"
                            )
                            .into());
                        }
                        Err(err) if expected_error == "FRAME_TOO_LARGE" => {
                            if err.error_code() != ErrorCode::FrameTooLarge {
                                return Err(format!(
                                    "schema vector '{id}': expected FRAME_TOO_LARGE, got {}",
                                    err.error_code()
                                )
                                .into());
                            }
                        }
                        Err(_) => {}
                    }
                } else if env_res.is_ok() {
                    return Err(format!("schema vector '{id}' unexpectedly parsed as Envelope").into());
                }
            }
            other => return Err(format!("unknown kind '{other}'").into()),
        }
    }
    Ok(())
}

#[test]
fn incremental_decoder_handles_chunking_and_prealloc_rejection() -> TestResult {
    let f1 = encode_frame(&Envelope::Ping { ts_ms: 10 }, MAX_FRAME_BYTES)?;
    let f2 = encode_frame(&Envelope::Pong { ts_ms: 20 }, MAX_FRAME_BYTES)?;
    let mut combined = Vec::new();
    combined.extend_from_slice(&f1);
    combined.extend_from_slice(&f2);

    let mut dec = FrameDecoder::new(MAX_FRAME_BYTES);
    let mut out = Vec::new();
    for byte in combined {
        dec.push(&[byte])?;
        while let Some(env) = dec.next_frame()? {
            out.push(env);
        }
    }
    if out != vec![Envelope::Ping { ts_ms: 10 }, Envelope::Pong { ts_ms: 20 }] {
        return Err("unexpected incremental decode output".into());
    }

    // Oversized header rejected immediately before buffering payload.
    let mut bad_dec = FrameDecoder::new(MAX_FRAME_BYTES);
    let oversized_hdr = ((MAX_FRAME_BYTES as u32) + 1).to_be_bytes();
    match bad_dec.push(&oversized_hdr) {
        Err(CtlError::FrameTooLarge { .. }) => {}
        other => return Err(format!("expected FrameTooLarge, got {other:?}").into()),
    }
    // Poisoned decoder refuses subsequent pushes.
    if bad_dec.push(&f1).is_ok() {
        return Err("poisoned decoder must fail closed".into());
    }
    Ok(())
}

#[test]
fn json_depth_boundary_and_string_escapes() -> TestResult {
    let mut depth_64 = Vec::new();
    depth_64.resize(MAX_JSON_DEPTH, b'[');
    depth_64.push(b'0');
    depth_64.resize(MAX_JSON_DEPTH * 2 + 1, b']');
    check_json_depth(&depth_64, MAX_JSON_DEPTH)?;

    let mut depth_65 = Vec::new();
    depth_65.resize(MAX_JSON_DEPTH + 1, b'[');
    depth_65.push(b'0');
    depth_65.resize((MAX_JSON_DEPTH + 1) * 2 + 1, b']');
    match check_json_depth(&depth_65, MAX_JSON_DEPTH) {
        Err(CtlError::JsonDepthExceeded { max_depth: 64 }) => {}
        other => return Err(format!("expected JsonDepthExceeded, got {other:?}").into()),
    }

    // Brackets inside quoted strings (including escaped quotes) must not count toward depth.
    let quoted = format!(r#"{{"text":"{}\\\"\\\\"}}"#, "[".repeat(100));
    check_json_depth(quoted.as_bytes(), MAX_JSON_DEPTH)?;
    Ok(())
}

#[test]
fn sun_len_and_socket_path_resolution() -> TestResult {
    let exact_103 = format!("/{}", "a".repeat(MAX_SUN_PATH_BYTES - 1));
    validate_socket_path(Path::new(&exact_103))?;

    let over_104 = format!("/{}", "a".repeat(MAX_SUN_PATH_BYTES));
    if validate_socket_path(Path::new(&over_104)).is_ok() {
        return Err("104-byte sun_path must be rejected".into());
    }
    if validate_socket_path(Path::new("/var/run/../owod.sock")).is_ok() {
        return Err(".. traversal must be rejected".into());
    }
    if validate_socket_path(Path::new("/var/run/bad\n.sock")).is_ok() {
        return Err("control character must be rejected".into());
    }

    // Explicit OWO_CTL_SOCK wins.
    let explicit = resolve_socket_path_with(
        Some(Path::new("/var/run/custom.sock")),
        Some(Path::new("/var/run/owo")),
        Some(Path::new("/home/short")),
        Some(Path::new("/var/folders/xx/T")),
    )?;
    if explicit != Path::new("/var/run/custom.sock") {
        return Err(format!("unexpected explicit path: {}", explicit.display()).into());
    }

    // Long HOME overflows 103 bytes -> falls back to _CS_DARWIN_USER_TEMP_DIR.
    let long_home = PathBuf::from(format!("/home/{}", "u".repeat(80)));
    let fallback = resolve_socket_path_with(
        None,
        None,
        Some(&long_home),
        Some(Path::new("/var/folders/ab/cd/T")),
    )?;
    if fallback != Path::new("/var/folders/ab/cd/T/owo/owod.sock") {
        return Err(format!("unexpected fallback path: {}", fallback.display()).into());
    }

    // Without fallback, long HOME fails closed.
    if resolve_socket_path_with(None, None, Some(&long_home), None).is_ok() {
        return Err("expected failure when HOME overflows and no darwin temp dir exists".into());
    }
    Ok(())
}

#[test]
fn peer_auth_audit_token_and_code_signing_validators() -> TestResult {
    // Reject all-zero and INVALID_AUDIT_TOKEN ([u32::MAX; 8]).
    if validate_audit_token_fields(&[0u32; 8], 501, Some(20), Some(100)).is_ok() {
        return Err("all-zero audit token must fail".into());
    }
    if validate_audit_token_fields(&INVALID_AUDIT_TOKEN, 501, Some(20), Some(100)).is_ok() {
        return Err("INVALID_AUDIT_TOKEN must fail".into());
    }

    let valid: AuditToken = [501, 501, 20, 501, 20, 4242, 1, 7];
    validate_audit_token_fields(&valid, 501, Some(20), Some(4242))?;
    if validate_audit_token_fields(&valid, 502, Some(20), Some(4242)).is_ok() {
        return Err("euid mismatch must fail".into());
    }
    if validate_audit_token_fields(&valid, 501, Some(20), Some(9999)).is_ok() {
        return Err("pid mismatch must fail".into());
    }

    let dev_self = PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.owod".into()),
        team_identifier: Some("TEAM123456".into()),
        is_adhoc: false,
        is_valid: true,
    };
    let matching_peer = PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.mux".into()),
        team_identifier: Some("TEAM123456".into()),
        is_adhoc: false,
        is_valid: true,
    };
    let adhoc_peer = PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.mux".into()),
        team_identifier: None,
        is_adhoc: true,
        is_valid: true,
    };
    validate_peer_code_signing(&dev_self, &matching_peer, Some("TEAM123456"))?;
    if validate_peer_code_signing(&dev_self, &adhoc_peer, Some("TEAM123456")).is_ok() {
        return Err("ad-hoc peer must be rejected against Developer ID build".into());
    }

    let my_pid = i32::try_from(std::process::id())?;
    if !is_pid_descendant_of(my_pid, my_pid)? {
        return Err("process must be descendant of itself".into());
    }
    Ok(())
}

#[test]
fn uds_hardened_listener_handshake_and_bidirectional_flow() -> TestResult {
    let dir = TempTestDir::create("ctl")?;
    // Verify 0755 dir is auto-tightened to 0700 by ensure_socket_dir.
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755))?;
    ensure_socket_dir(dir.path())?;
    let tightened_mode = fs::symlink_metadata(dir.path())?.permissions().mode() & 0o777;
    if tightened_mode != 0o700 {
        return Err(format!("expected 0700 after tighten, got {tightened_mode:#o}").into());
    }

    let sock_path = dir.path().join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;
    verify_socket_file(&sock_path)?;

    // Second bind on active socket must fail closed (flock + live check).
    if CtlUnixListener::bind(&sock_path).is_ok() {
        return Err("second bind on live socket must fail".into());
    }

    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let server_handle = thread::spawn(move || -> Result<(), String> {
        let (stream, peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        let mut session = CtlServerSession::new(stream, peer);
        let cfg = ServerConfig::default();
        let snap = HelloSnapshot {
            theme_preset: Some(ThemePreset::OwoBrass),
            config_rev: 3,
        };
        let hello = session
            .accept_hello(&cfg, "ses_0123456789abcdef".into(), snap)
            .map_err(|e| e.to_string())?;
        if hello.role != PeerRole::Product {
            return Err("unexpected peer role".into());
        }
        // Receive client ping, reply with pong.
        match session.recv_envelope().map_err(|e| e.to_string())? {
            Envelope::Ping { ts_ms } => {
                session.send_pong(ts_ms).map_err(|e| e.to_string())?;
            }
            other => return Err(format!("expected ping, got {other:?}")),
        }
        // Send daemon-initiated request (even ID = 2).
        let daemon_req_id = session
            .send_request("update.drain", Map::new())
            .map_err(|e| e.to_string())?;
        if daemon_req_id != 2 {
            return Err(format!("expected even daemon id 2, got {daemon_req_id}"));
        }
        // Keep the accepted stream open until the client finishes split/read verification.
        let _ = done_rx.recv();
        Ok(())
    });

    let mut client = CtlClient::connect_with_policy(
        &sock_path,
        Duration::from_secs(2),
        &PeerAuthPolicy::default(),
    )?;
    let hello_res = client.handshake(&HelloParams {
        protocol: "owo-ctl".into(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some("2.0.0".into()),
        max_frame_bytes: 131_072,
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some("mux".into()),
            version: "0.4.0".into(),
            pid: std::process::id(),
            instance_id: "mux-test".into(),
        },
        capabilities: vec!["theme.apply".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;
    if hello_res.negotiated_protocol_version != PROTOCOL_VERSION
        || hello_res.max_frame_bytes != 131_072
    {
        return Err(format!("unexpected hello result: {hello_res:?}").into());
    }

    client.send_ping(42_000)?;
    let pong = client.recv_envelope()?;
    if pong != (Envelope::Pong { ts_ms: 42_000 }) {
        return Err(format!("expected pong 42000, got {pong:?}").into());
    }

    // Verify readiness helper + SplitStream on connected stream.
    let split = SplitStream::split(client.into_inner())?;
    let ready = wait_ready(
        split.reader.as_raw_fd(),
        PollInterest::Readable,
        Duration::from_secs(2),
    )?;
    if !ready.readable {
        return Err("expected readable daemon request on split stream".into());
    }
    let mut reader = split.reader;
    let daemon_env = owo_ctl::read_frame(&mut reader, 131_072)?;
    match daemon_env {
        Envelope::Req { id: 2, method, .. } if method == "update.drain" => {}
        other => return Err(format!("unexpected daemon frame: {other:?}").into()),
    }

    let _ = done_tx.send(());
    server_handle
        .join()
        .map_err(|_| "server thread panicked")?
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    // Verify to_error_object truncates multi-byte UTF-8 safely without panicking.
    let multibyte = "é".repeat(600);
    let err_obj = CtlError::InvalidFrame(multibyte).to_error_object();
    if err_obj.message.len() > 1024 {
        return Err("truncated error message exceeded 1024 bytes".into());
    }

    // Verify broken symlink at dir returns SymlinkRefused.
    let broken_link = dir.path().join("broken-link");
    std::os::unix::fs::symlink(dir.path().join("nonexistent-target"), &broken_link)?;
    if !matches!(
        ensure_socket_dir(&broken_link),
        Err(CtlError::SymlinkRefused(_))
    ) {
        return Err("broken symlink dir must return SymlinkRefused".into());
    }
    let _ = fs::remove_file(&broken_link);

    Ok(())
}

#[test]
fn hub_draining_params_enforce_validation_boundaries() -> TestResult {
    // HubDrainingParams enforces deadline_ms (500..=30000) and reconnect_after_ms (50..=10000).
    let hub_drain = HubDrainingParams {
        target_version: "0.2.0".into(),
        reason: HubDrainingReason::SelfUpdate,
        deadline_ms: 2_000,
        reconnect_after_ms: 150,
        handoff_mode: HubHandoffMode::LaunchdFd,
        hub_epoch: None,
        seq: None,
    };
    hub_drain.validate()?;
    let bad_hub_drain = HubDrainingParams {
        reconnect_after_ms: 49,
        ..hub_drain
    };
    if bad_hub_drain.validate().is_ok() {
        return Err("hub.draining reconnect_after_ms < 50 must be rejected".into());
    }

    Ok(())
}

#[test]
fn one_cli_abilities_and_command_invoke_validation_boundaries() -> TestResult {
    let valid_cmd = CommandSpec {
        name: "print.slice_model".into(),
        description: "Slice a local 3D model into printer-ready G-code.".into(),
        input_schema: serde_json::from_value(serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["input_path"],
            "properties": {
                "input_path": { "type": "string", "minLength": 1 },
                "supports_enabled": { "type": "boolean", "default": false }
            }
        }))?,
        output_schema: Map::new(),
        risk_tier: RiskTier::ReadOnly,
        requires_approval: false,
        async_job: false,
        idempotent: true,
        deprecated: false,
        since_version: Some("2.0.0".into()),
        reversibility: None,
        extra: Map::new(),
    };
    let valid_record = ProductAbilitiesRecord {
        service_id: "print".into(),
        version: "0.2.0".into(),
        online: true,
        pid: Some(6120),
        protocol_version: Some("2.0.0".into()),
        negotiated_protocol_version: Some("2.0.0".into()),
        transport: Some(ProtocolTransport::Owod),
        protocol_compat: Some(ProtocolCompat::Current),
        capabilities: vec!["commands".into()],
        abilities: AbilityManifest {
            commands: vec![valid_cmd.clone()],
            ..AbilityManifest::default()
        },
        kernel_trust: owo_ctl::KernelTrust::ThirdParty,
    };
    AbilitiesGetResult {
        products: vec![valid_record.clone()],
    }
    .validate()?;

    let empty_desc = CommandSpec {
        description: String::new(),
        ..valid_cmd.clone()
    };
    if (AbilityManifest {
        commands: vec![empty_desc],
        ..AbilityManifest::default()
    })
    .validate()
    .is_ok()
    {
        return Err("empty CommandSpec.description must be rejected".into());
    }

    let oversized_desc = CommandSpec {
        description: "a".repeat(513),
        ..valid_cmd
    };
    if (AbilityManifest {
        commands: vec![oversized_desc],
        ..AbilityManifest::default()
    })
    .validate()
    .is_ok()
    {
        return Err("CommandSpec.description > 512 chars must be rejected".into());
    }

    let zero_pid = ProductAbilitiesRecord {
        pid: Some(0),
        ..valid_record
    };
    if zero_pid.validate().is_ok() {
        return Err("ProductAbilitiesRecord pid == 0 must be rejected".into());
    }

    Ok(())
}

#[test]
fn reconnect_backoff_determinism_bounds_and_dir_watcher() -> TestResult {
    let cfg = BackoffConfig::default();
    let mut m1 = ReconnectMachine::new(cfg, 0xDEAD_BEEF);
    let mut m2 = ReconnectMachine::new(cfg, 0xDEAD_BEEF);

    for _ in 0..16 {
        let d1 = m1.on_failure();
        let d2 = m2.on_failure();
        if d1 != d2 {
            return Err("same seed must produce identical backoff sequence".into());
        }
        if d1 < Duration::from_millis(1) || d1 > Duration::from_millis(cfg.max_ms) {
            return Err(format!("backoff out of bounds: {d1:?}").into());
        }
    }
    m1.on_dir_event();
    if m1.state() != ReconnectState::Disconnected {
        return Err("dir event must cancel backoff wait".into());
    }
    m1.on_handshake_complete();
    if m1.attempt() != 0 || m1.state() != ReconnectState::Connected {
        return Err("handshake complete must reset attempt counter".into());
    }

    // Smoke test DirWatcher detecting a new file in the watched directory.
    let dir = TempTestDir::create("watch")?;
    let mut watcher = DirWatcher::new(dir.path())?;
    let trigger_path = dir.path().join("owod.sock");
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        if let Ok(mut f) = fs::File::create(&trigger_path) {
            let _ = f.write_all(b"x");
        }
    });
    let changed = watcher.wait_change(Duration::from_secs(2))?;
    let _ = writer.join();
    if !changed {
        return Err("expected DirWatcher to report directory mutation".into());
    }
    Ok(())
}

#[cfg(feature = "sim")]
#[test]
fn sim_clock_and_handshake_error_paths() -> TestResult {
    use owo_ctl::sim::{Clock, SimClock};
    use owo_ctl::{CallerOrigin, VerifiedPeer, negotiate_hello};
    use std::os::unix::net::UnixStream;

    let clock = SimClock::new(1_000);
    clock.sleep(Duration::from_millis(250));
    if clock.now_ms() != 1_250 {
        return Err("SimClock did not advance deterministically".into());
    }

    let peer = VerifiedPeer {
        euid: 501,
        egid: 501,
        pid: 1000,
        pidversion: 1,
        audit_token: [501, 501, 501, 501, 501, 1000, 0, 1],
        code_signing: None,
        origin: CallerOrigin::LocalCli,
    };

    // Test HANDSHAKE_REQUIRED when client sends non-hello frame #1 over a UnixStream pair.
    let (client_end, server_end) = UnixStream::pair()?;
    let mut client = CtlClient::from_stream(client_end, peer.clone());
    let mut server = CtlServerSession::new(server_end, peer);

    let req_id = client.send_request("health.get", Map::new())?;
    if req_id != 1 {
        return Err(format!("expected first client id 1, got {req_id}").into());
    }
    let err = server.accept_hello(
        &ServerConfig::default(),
        "ses_aaaaaaaaaaaaaaaa".into(),
        HelloSnapshot {
            theme_preset: Some(ThemePreset::OwoBrass),
            config_rev: 0,
        },
    );
    if !matches!(err, Err(CtlError::HandshakeRequired)) {
        return Err(format!("expected HandshakeRequired, got {err:?}").into());
    }
    match client.recv_envelope()? {
        Envelope::ResErr { id: 1, error } if error.code == ErrorCode::HandshakeRequired => {}
        other => return Err(format!("expected ResErr HANDSHAKE_REQUIRED, got {other:?}").into()),
    }

    // Test UNSUPPORTED_VERSION negotiation failure.
    let cfg = ServerConfig {
        protocol_version: ProtocolVersion::new(2, 0, 0),
        min_protocol_version: ProtocolVersion::new(2, 0, 0),
        ..ServerConfig::default()
    };
    let old_hello = HelloParams {
        protocol: "owo-ctl".into(),
        protocol_version: ProtocolVersion::new(1, 0, 0),
        min_protocol_version: ProtocolVersion::new(1, 0, 0),
        spec_version: None,
        max_frame_bytes: 65_536,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "0.1.0".into(),
            pid: 42,
            instance_id: "cli-42".into(),
        },
        capabilities: Vec::new(),
        features: Vec::new(),
        required_features: Vec::new(),
    };
    match negotiate_hello(
        &cfg,
        &old_hello,
        "ses_bbbbbbbbbbbbbbbb".into(),
        HelloSnapshot {
            theme_preset: Some(ThemePreset::OwoBrass),
            config_rev: 0,
        },
    ) {
        Err(CtlError::UnsupportedVersion(data)) => {
            if data.server_version != "2.0.0"
                || data.server_min_version != "2.0.0"
                || data.client_version != "1.0.0"
                || data.upgrade_cmd.is_empty()
            {
                return Err(format!("unexpected UnsupportedVersionData: {data:?}").into());
            }
        }
        other => return Err(format!("expected UnsupportedVersion, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn open_world_validators_accept_valid_and_reject_adversarial_inputs() -> TestResult {
    for good in ["owo.toml", "mcp-policy.toml", "synth.toml", "a.toml", "a_b-1.toml"] {
        if !is_valid_config_file(good) {
            return Err(format!("expected valid config file '{good}'").into());
        }
    }
    for bad in [
        "",
        ".toml",
        "../etc/passwd",
        "foo.json",
        "Owo.toml",
        "-bad.toml",
        "a/b.toml",
        &format!("{}.toml", "a".repeat(33)),
    ] {
        if is_valid_config_file(bad) {
            return Err(format!("expected invalid config file '{bad}'").into());
        }
    }

    for good in [
        "synth.state.changed",
        "ctl.evicted",
        "registry.changed",
        "config.synth.changed",
        "a.b.c.d",
    ] {
        if !is_valid_event_topic(good) {
            return Err(format!("expected valid event topic '{good}'").into());
        }
    }
    for bad in [
        "",
        "single",
        "a.b.c.d.e",
        "Mux.Bad-Topic",
        "speak.*",
        "1num.topic",
        &format!("a.{}", "b".repeat(63)),
    ] {
        if is_valid_event_topic(bad) {
            return Err(format!("expected invalid event topic '{bad}'").into());
        }
    }

    for good in ["config", "synth", "my_plugin-2", "0surface"] {
        if !is_valid_surface_id(good) {
            return Err(format!("expected valid surface_id '{good}'").into());
        }
    }
    for bad in ["", "../bad", "Bad", "-dash", "a/b", &"s".repeat(33)] {
        if is_valid_surface_id(bad) {
            return Err(format!("expected invalid surface_id '{bad}'").into());
        }
    }

    for good in ["engine.status", "job-1_state", "a", &"k".repeat(64)] {
        if !is_valid_state_key(good) {
            return Err(format!("expected valid state key '{good}'").into());
        }
    }
    for bad in ["", ".leading", "-leading", "Upper.Key", "a/b", &"k".repeat(65)] {
        if is_valid_state_key(bad) {
            return Err(format!("expected invalid state key '{bad}'").into());
        }
    }

    // Namespace ownership: product X may only emit X.*; hub (owod/control) may emit ctl.*, registry.*, config.*.
    for (topic, svc) in [
        ("synth.state.changed", "synth"),
        ("ctl.evicted", "owod"),
        ("registry.changed", "owod"),
        ("config.synth.changed", "owod"),
        ("ctl.evicted", "control"),
        ("registry.changed", "control"),
        ("config.owo.changed", "control"),
    ] {
        if !event_topic_matches_service(topic, svc) {
            return Err(format!("expected '{svc}' to own topic '{topic}'").into());
        }
    }
    for (topic, svc) in [
        ("speak.state.changed", "synth"),
        ("ctl.evicted", "synth"),
        ("registry.changed", "mux"),
        ("config.synth.changed", "synth"),
        ("Mux.Bad-Topic", "mux"),
        ("synth.state.changed", "../bad"),
    ] {
        if event_topic_matches_service(topic, svc) {
            return Err(format!("expected '{svc}' NOT to own topic '{topic}'").into());
        }
    }
    Ok(())
}

#[test]
fn state_publish_and_delta_enforce_4kib_payload_cap() -> TestResult {
    // Exact 4_096 B serialized payload: {"k":"<4088 bytes>"} => 6 + 4088 + 2 = 4096 bytes.
    let mut exact_payload = Map::new();
    exact_payload.insert("k".into(), Value::String("a".repeat(MAX_STATE_PAYLOAD_BYTES - 8)));
    let ok_publish = StatePublishParams {
        service_id: "synth".into(),
        key: "engine.status".into(),
        summary_state: Some(SummaryState::Working),
        payload: exact_payload.clone(),
        host_id: None,
    };
    ok_publish.validate()?;

    let mut over_payload = Map::new();
    over_payload.insert("k".into(), Value::String("a".repeat(MAX_STATE_PAYLOAD_BYTES - 7)));
    let bad_publish = StatePublishParams {
        service_id: "synth".into(),
        key: "engine.status".into(),
        summary_state: Some(SummaryState::Alert),
        payload: over_payload.clone(),
        host_id: None,
    };
    match bad_publish.validate() {
        Err(CtlError::FrameTooLarge { len, max })
            if len == MAX_STATE_PAYLOAD_BYTES + 1 && max == MAX_STATE_PAYLOAD_BYTES => {}
        other => return Err(format!("expected FrameTooLarge on state.publish, got {other:?}").into()),
    }

    let bad_delta = StateDeltaParams {
        service_id: "synth".into(),
        key: "engine.status".into(),
        removed: false,
        summary_state: Some(SummaryState::Thinking),
        payload: Some(over_payload),
        updated_at_unix_ms: 1_765_225_260_000,
        host_id: None,
        hub_epoch: None,
        seq: None,
        origin_client_id: None,
        origin_host: None,
        hop_count: None,
    };
    match bad_delta.validate() {
        Err(CtlError::FrameTooLarge { .. }) => {}
        other => return Err(format!("expected FrameTooLarge on state.delta, got {other:?}").into()),
    }

    let removed_delta = StateDeltaParams {
        service_id: "synth".into(),
        key: "engine.status".into(),
        removed: true,
        summary_state: None,
        payload: None,
        updated_at_unix_ms: 1_765_225_261_000,
        host_id: None,
        hub_epoch: None,
        seq: None,
        origin_client_id: None,
        origin_host: None,
        hop_count: None,
    };
    removed_delta.validate()?;

    let entry = StateEntry {
        service_id: "synth".into(),
        key: "engine.status".into(),
        summary_state: Some(SummaryState::Sleeping),
        payload: exact_payload,
        updated_at_unix_ms: 1_765_225_262_000,
        host_id: None,
    };
    entry.validate()?;

    let too_many_entries = StateGetResult {
        entries: vec![entry; 257],
    };
    if too_many_entries.validate().is_ok() {
        return Err("expected StateGetResult with 257 entries to fail validation".into());
    }
    Ok(())
}

#[test]
fn temp_test_dir_prefers_darwin_user_temp_dir_and_refuses_shared_tmp() -> TestResult {
    let owo = PathBuf::from("/var/folders/aa/bb/T/owo-override");
    let darwin = PathBuf::from("/var/folders/aa/bb/T");
    let tmpdir = PathBuf::from("/var/folders/cc/dd/T");

    if resolve_test_temp_base(Some(owo.clone()), Some(darwin.clone()), Some(tmpdir.clone()))? != owo
    {
        return Err("expected OWO_TEST_TMPDIR to take precedence".into());
    }
    if resolve_test_temp_base(None, Some(darwin.clone()), Some(tmpdir.clone()))? != darwin {
        return Err("expected darwin_user_temp_dir() to take precedence over TMPDIR".into());
    }
    if resolve_test_temp_base(None, None, Some(tmpdir.clone()))? != tmpdir {
        return Err("expected TMPDIR fallback when OWO_TEST_TMPDIR and darwin_user_temp_dir() are unset".into());
    }
    if resolve_test_temp_base(None, None, None).is_ok() {
        return Err("expected error when no temp base is available".into());
    }

    for forbidden in ["/tmp", "/tmp/owo-test", "/private/tmp", "/private/tmp/owo-test"] {
        if TempTestDir::create_in(Path::new(forbidden), "forbidden").is_ok() {
            return Err(format!("expected TempTestDir to refuse '{forbidden}'").into());
        }
    }

    let safe = TempTestDir::create("symlink-guard")?;
    let link_to_tmp = safe.path().join("tmp-link");
    std::os::unix::fs::symlink("/tmp", &link_to_tmp)?;
    if TempTestDir::create_in(&link_to_tmp, "symlink").is_ok() {
        return Err("expected TempTestDir to refuse symlink resolving to /tmp".into());
    }
    if TempTestDir::create_in(&link_to_tmp.join("nested"), "symlink-nested").is_ok() {
        return Err("expected TempTestDir to refuse nested path under symlink to /tmp".into());
    }
    let traversal = safe.path().join("nonexistent/../../../../tmp/owo-escape");
    if TempTestDir::create_in(&traversal, "traversal").is_ok() {
        return Err("expected TempTestDir to refuse '..' parent traversal".into());
    }

    Ok(())
}

#[test]
fn semver_parsing_and_negotiation_matrix_unit() -> TestResult {
    // Valid strict SemVer strings
    for (raw, expected) in [
        ("0.0.0", ProtocolVersion::new(0, 0, 0)),
        ("2.0.0", ProtocolVersion::new(2, 0, 0)),
        ("2.1.3", ProtocolVersion::new(2, 1, 3)),
        ("65535.65535.65535", ProtocolVersion::new(65535, 65535, 65535)),
    ] {
        let parsed = ProtocolVersion::parse(raw)?;
        if parsed != expected || parsed.to_string() != raw {
            return Err(format!("unexpected parse result for '{raw}': {parsed}").into());
        }
    }

    // Invalid strict SemVer strings (leading zeros, pre-release, overflow, empty, garbage)
    for bad in [
        "",
        "2",
        "2.0",
        "2.0.0.0",
        "02.0.0",
        "2.00.0",
        "2.0.01",
        "2.0.0-alpha",
        "2.0.0+build.1",
        "v2.0.0",
        " 2.0.0",
        "2.0.0 ",
        "-1.0.0",
        "2.-1.0",
        "65536.0.0",
        "2.99999.0",
        "1.0.0-legacy",
        &"9".repeat(64),
    ] {
        if ProtocolVersion::parse(bad).is_ok() {
            return Err(format!("invalid SemVer '{bad}' unexpectedly parsed").into());
        }
    }

    let v20 = ProtocolVersion::new(2, 0, 0);
    let v20_1 = ProtocolVersion::new(2, 0, 1);
    let v21 = ProtocolVersion::new(2, 1, 0);
    let v22 = ProtocolVersion::new(2, 2, 0);
    let v10 = ProtocolVersion::new(1, 0, 0);
    let v30 = ProtocolVersion::new(3, 0, 0);

    // Same MAJOR.MINOR -> Current (even with patch diff)
    let (neg, compat) = negotiate(v20_1, v20, v20, v20)
        .map_err(|e| format!("unexpected failure: {e:?}"))?;
    if neg != v20 || compat != ProtocolCompat::Current {
        return Err(format!("expected (2.0.0, Current), got ({neg}, {compat})").into());
    }

    // Client minor behind server within server_min -> MinorBehind
    let (neg, compat) = negotiate(v20, v20, v21, v20)
        .map_err(|e| format!("unexpected failure: {e:?}"))?;
    if neg != v20 || compat != ProtocolCompat::MinorBehind {
        return Err(format!("expected (2.0.0, MinorBehind), got ({neg}, {compat})").into());
    }

    // Client minor ahead of server within client_min -> MinorAhead
    let (neg, compat) = negotiate(v21, v20, v20, v20)
        .map_err(|e| format!("unexpected failure: {e:?}"))?;
    if neg != v20 || compat != ProtocolCompat::MinorAhead {
        return Err(format!("expected (2.0.0, MinorAhead), got ({neg}, {compat})").into());
    }

    // Below server_min -> Incompatible (Err)
    if negotiate(v20, v20, v22, v21).is_ok() {
        return Err("expected client 2.0.0 < server_min 2.1.0 to fail".into());
    }
    // MAJOR mismatch -> Incompatible (Err)
    if negotiate(v10, v10, v20, v20).is_ok() {
        return Err("expected 1.0.0 vs 2.0.0 MAJOR mismatch to fail".into());
    }
    if negotiate(v30, v30, v20, v20).is_ok() {
        return Err("expected 3.0.0 vs 2.0.0 MAJOR mismatch to fail".into());
    }

    // classify_compat covers all 6 verdicts + fails closed on inverted server range
    if classify_compat(Some("2.0.0"), v20, v20) != ProtocolCompat::Current
        || classify_compat(Some("2.0.0"), v21, v20) != ProtocolCompat::MinorBehind
        || classify_compat(Some("2.1.0"), v20, v20) != ProtocolCompat::MinorAhead
        || classify_compat(Some(LEGACY_V1_VERSION_STR), v20, v20) != ProtocolCompat::LegacyV1
        || classify_compat(Some("1.0.0"), v20, v20) != ProtocolCompat::Incompatible
        || classify_compat(Some("2.0.0"), v20, v21) != ProtocolCompat::Incompatible
        || classify_compat(None, v20, v20) != ProtocolCompat::Unknown
    {
        return Err("classify_compat failed to emit expected verdicts".into());
    }

    // Default ServerConfig capabilities stay in sync with SPEC.md
    let default_cfg = ServerConfig::default();
    for cap in ["registry", "theme.fanout", "config.fanout", "config.get", "state", "updates", "events"] {
        if !default_cfg.capabilities.iter().any(|c| c == cap) {
            return Err(format!("ServerConfig::default().capabilities missing '{cap}'").into());
        }
    }
    Ok(())
}

#[test]
fn evolving_payloads_tolerate_unknown_fields_while_security_frames_reject_them() -> TestResult {
    // 1. Evolving payloads MUST deserialize cleanly with hypothetical 2.1.0 unknown optional fields.
    let hello_res_val = serde_json::json!({
        "protocol": "owo-ctl",
        "negotiated_protocol_version": "2.0.0",
        "server_protocol_version": "2.1.0",
        "server_min_protocol_version": "2.0.0",
        "protocol_compat": "minor_behind",
        "daemon_version": "2.1.0",
        "session_id": "ses_0123456789abcdef",
        "max_frame_bytes": 262144,
        "ping_interval_ms": 15000,
        "idle_timeout_ms": 45000,
        "capabilities": ["registry", "state", "config.get"],
        "snapshot": { "theme_preset": "owo_brass", "config_rev": 1, "future_snap": 42 },
        "future_hello_field": "ignored_by_2_0_0"
    });
    let parsed_hello: HelloResult = serde_json::from_value(hello_res_val)?;
    parsed_hello.validate()?;

    let cmd_spec_val = serde_json::json!({
        "name": "print.slice_model",
        "description": "Slice model.",
        "input_schema": { "type": "object" },
        "output_schema": { "type": "object" },
        "risk_tier": "read_only",
        "requires_approval": false,
        "cli_alias_v21": "sm"
    });
    let _cmd: CommandSpec = serde_json::from_value(cmd_spec_val)?;

    let manifest_val = serde_json::json!({
        "commands": [],
        "events": [],
        "surfaces": [],
        "future_manifest_meta": { "experimental": true }
    });
    let _manifest: AbilityManifest = serde_json::from_value(manifest_val)?;

    let register_val = serde_json::json!({
        "service_id": "mux",
        "version": "2.1.0",
        "pid": 1234,
        "capabilities": ["commands"],
        "abilities": { "commands": [], "events": [], "surfaces": [] },
        "future_reg_field": true
    });
    let _reg: RegisterParams = serde_json::from_value(register_val)?;

    let health_res_val = serde_json::json!({
        "daemon_status": "healthy",
        "daemon_uptime_secs": 100,
        "daemon_version": "2.1.0",
        "daemon_protocol_version": "2.1.0",
        "daemon_min_protocol_version": "2.0.0",
        "future_daemon_metric": 99,
        "services": [{
            "service_id": "speak",
            "status": "healthy",
            "version": "2.1.0",
            "protocol_version": "2.1.0",
            "negotiated_protocol_version": "2.0.0",
            "transport": "owod",
            "protocol_compat": "minor_ahead",
            "uptime_secs": 50,
            "subsystems": [],
            "future_service_tag": "canary"
        }]
    });
    let _health: HealthGetResult = serde_json::from_value(health_res_val)?;

    let prod_ab_val = serde_json::json!({
        "service_id": "speak",
        "version": "2.1.0",
        "online": true,
        "pid": 42,
        "protocol_version": "2.1.0",
        "negotiated_protocol_version": "2.0.0",
        "transport": "owod",
        "protocol_compat": "minor_ahead",
        "capabilities": ["commands"],
        "abilities": { "commands": [], "events": [], "surfaces": [] },
        "future_abilities_hint": ["fast"]
    });
    let parsed_prod: ProductAbilitiesRecord = serde_json::from_value(prod_ab_val)?;
    parsed_prod.validate()?;

    // 2. Security-critical outer Envelope MUST reject unknown fields,
    //    while v2 ErrorObject preserves unknown fields via #[serde(flatten)] extra.
    if serde_json::from_value::<Envelope>(serde_json::json!({
        "type": "ping",
        "ts_ms": 1,
        "smuggled": true
    }))
    .is_ok()
    {
        return Err("Envelope must reject unknown fields".into());
    }
    let ext_err: ErrorObject = serde_json::from_value(serde_json::json!({
        "code": "UNSUPPORTED_VERSION",
        "message": "bad",
        "future_error_hint": true
    }))?;
    ext_err.validate()?;
    if ext_err.extra.get("future_error_hint") != Some(&Value::Bool(true)) {
        return Err("ErrorObject must preserve unknown fields in extra".into());
    }

    Ok(())
}

#[test]
fn uds_handshake_semver_negotiation_and_legacy_v1_bridge() -> TestResult {
    let tmp = TempTestDir::create("semver-uds")?;
    let sock_path = tmp.path().join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;

    let snap = || HelloSnapshot {
        theme_preset: Some(ThemePreset::OwoBrass),
        config_rev: 1,
    };

    // Case A: 2.0.0 <-> 2.1.0 (minor_ahead client with extra unknown optional field)
    let sock_a = sock_path.clone();
    let client_a = thread::spawn(move || -> Result<HelloResult, String> {
        let mut c = CtlClient::connect(&sock_a, Duration::from_secs(2))
            .map_err(|e| format!("connect: {e}"))?;
        let mut raw_params = serde_json::json!({
            "protocol": "owo-ctl",
            "protocol_version": "2.1.0",
            "min_protocol_version": "2.0.0",
            "role": "product",
            "client": {
                "service_id": "mux",
                "version": "2.1.0",
                "pid": std::process::id(),
                "instance_id": "mux-210",
                "future_client_field": true
            },
            "capabilities": ["commands"],
            "future_hello_opt": "v2.1"
        });
        let map = raw_params
            .as_object_mut()
            .ok_or_else(|| "not obj".to_owned())?
            .clone();
        let id = c.send_request("hello", map).map_err(|e| format!("send: {e}"))?;
        match c.recv_envelope().map_err(|e| format!("recv: {e}"))? {
            Envelope::ResOk { id: rid, result } if rid == id => {
                serde_json::from_value(Value::Object(result)).map_err(|e| format!("de: {e}"))
            }
            other => Err(format!("unexpected response: {other:?}")),
        }
    });
    let (stream, peer) = listener.accept_verified()?;
    let mut sess = CtlServerSession::new(stream, peer);
    sess.accept_hello(&ServerConfig::default(), "ses_1111111111111111".into(), snap())?;
    if sess.protocol_compat() != ProtocolCompat::MinorAhead
        || sess.negotiated_protocol_version() != Some("2.0.0")
    {
        return Err(format!("unexpected session state: {:?}", sess.protocol_compat()).into());
    }
    let res_a = client_a
        .join()
        .map_err(|_| "client_a panicked")?
        .map_err(|e| format!("client_a failed: {e}"))?;
    if res_a.negotiated_protocol_version != ProtocolVersion::new(2, 0, 0)
        || res_a.protocol_compat != Some(ProtocolCompat::MinorAhead)
    {
        return Err(format!("unexpected hello result A: {res_a:?}").into());
    }

    // Case B: Legacy integer 1 <-> 2.0.0 with allow_legacy_v1 = true -> succeeds as LegacyV1
    let sock_b = sock_path.clone();
    let client_b = thread::spawn(move || -> Result<Map<String, Value>, String> {
        let mut c = CtlClient::connect(&sock_b, Duration::from_secs(2))
            .map_err(|e| format!("connect: {e}"))?;
        let params = serde_json::json!({
            "protocol": "owo-ctl",
            "protocol_version": 1,
            "min_version": 1,
            "role": "product",
            "client": {
                "service_id": "print",
                "version": "0.2.0",
                "pid": std::process::id(),
                "instance_id": "print-legacy"
            },
            "capabilities": ["commands"]
        });
        let map = params.as_object().ok_or_else(|| "not obj".to_owned())?.clone();
        let id = c.send_request("hello", map).map_err(|e| format!("send: {e}"))?;
        match c.recv_envelope().map_err(|e| format!("recv: {e}"))? {
            Envelope::ResOk { id: rid, result } if rid == id => Ok(result),
            other => Err(format!("unexpected response: {other:?}")),
        }
    });
    let (stream, peer) = listener.accept_verified()?;
    let mut sess = CtlServerSession::new(stream, peer);
    let legacy_cfg = ServerConfig {
        allow_legacy_v1: true,
        ..ServerConfig::default()
    };
    sess.accept_hello(&legacy_cfg, "ses_2222222222222222".into(), snap())?;
    if sess.protocol_compat() != ProtocolCompat::LegacyV1
        || sess.peer_protocol_version() != Some(LEGACY_V1_VERSION_STR)
    {
        return Err(format!("expected LegacyV1 session, got {:?}", sess.protocol_compat()).into());
    }
    let res_b = client_b
        .join()
        .map_err(|_| "client_b panicked")?
        .map_err(|e| format!("client_b failed: {e}"))?;
    if res_b.get("negotiated_version").and_then(Value::as_u64) != Some(1) {
        return Err(format!("legacy v1 reply must carry negotiated_version: 1, got {res_b:?}").into());
    }

    // Case C: Legacy integer 1 <-> 2.0.0 with allow_legacy_v1 = false -> UNSUPPORTED_VERSION + error.data
    let sock_c = sock_path.clone();
    let client_c = thread::spawn(move || -> Result<ErrorObject, String> {
        let mut c = CtlClient::connect(&sock_c, Duration::from_secs(2))
            .map_err(|e| format!("connect: {e}"))?;
        let params = serde_json::json!({
            "protocol": "owo-ctl",
            "protocol_version": 1,
            "min_version": 1,
            "role": "product",
            "client": {
                "service_id": "print",
                "version": "0.2.0",
                "pid": std::process::id(),
                "instance_id": "print-legacy-denied"
            }
        });
        let map = params.as_object().ok_or_else(|| "not obj".to_owned())?.clone();
        let id = c.send_request("hello", map).map_err(|e| format!("send: {e}"))?;
        match c.recv_envelope().map_err(|e| format!("recv: {e}"))? {
            Envelope::ResErr { id: rid, error } if rid == id => Ok(error),
            other => Err(format!("expected ResErr, got {other:?}")),
        }
    });
    let (stream, peer) = listener.accept_verified()?;
    let mut sess = CtlServerSession::new(stream, peer);
    if !matches!(
        sess.accept_hello(&ServerConfig::default(), "ses_3333333333333333".into(), snap()),
        Err(CtlError::UnsupportedVersion(_))
    ) {
        return Err("expected UnsupportedVersion when allow_legacy_v1=false".into());
    }
    let err_c = client_c
        .join()
        .map_err(|_| "client_c panicked")?
        .map_err(|e| format!("client_c failed: {e}"))?;
    if err_c.code != ErrorCode::UnsupportedVersion {
        return Err(format!("expected UNSUPPORTED_VERSION, got {:?}", err_c.code).into());
    }
    let data_c = err_c.data.ok_or("missing structured error.data")?;
    for key in ["server_version", "server_min_version", "client_version", "upgrade_cmd"] {
        if !data_c.contains_key(key) {
            return Err(format!("error.data missing '{key}': {data_c:?}").into());
        }
    }

    // Case D: SemVer 3.0.0 <-> 2.0.0 -> UNSUPPORTED_VERSION + error.data + socket close
    let sock_d = sock_path.clone();
    let client_d = thread::spawn(move || -> Result<ErrorObject, String> {
        let mut c = CtlClient::connect(&sock_d, Duration::from_secs(2))
            .map_err(|e| format!("connect: {e}"))?;
        let hello = HelloParams {
            protocol: "owo-ctl".into(),
            protocol_version: ProtocolVersion::new(3, 0, 0),
            min_protocol_version: ProtocolVersion::new(3, 0, 0),
            spec_version: None,
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Client,
            client: ClientIdentity {
                service_id: None,
                version: "3.0.0".into(),
                pid: std::process::id(),
                instance_id: "cli-300".into(),
            },
            capabilities: Vec::new(),
            features: Vec::new(),
            required_features: Vec::new(),
        };
        match c.handshake(&hello) {
            Err(CtlError::Remote(obj)) => Ok(obj),
            other => Err(format!("expected Remote error, got {other:?}")),
        }
    });
    let (stream, peer) = listener.accept_verified()?;
    let mut sess = CtlServerSession::new(stream, peer);
    if !matches!(
        sess.accept_hello(&ServerConfig::default(), "ses_4444444444444444".into(), snap()),
        Err(CtlError::UnsupportedVersion(_))
    ) {
        return Err("expected UnsupportedVersion for 3.0.0 peer".into());
    }
    drop(sess);
    let err_d = client_d
        .join()
        .map_err(|_| "client_d panicked")?
        .map_err(|e| format!("client_d failed: {e}"))?;
    if err_d.code != ErrorCode::UnsupportedVersion {
        return Err(format!("expected UNSUPPORTED_VERSION for 3.0.0, got {:?}", err_d.code).into());
    }

    Ok(())
}

#[test]
fn sim_multi_service_fleet_protocol_compat_matrix() -> TestResult {
    let daemon_ver = ProtocolVersion::new(2, 0, 0);
    let daemon_min = ProtocolVersion::new(2, 0, 0);

    struct FleetSimCase<'a> {
        service_id: &'a str,
        status: owo_ctl::FleetHealthStatus,
        protocol_version: Option<&'a str>,
        negotiated_version: Option<&'a str>,
        transport: ProtocolTransport,
        expected_compat: ProtocolCompat,
    }

    // Simulated fleet: online 2.0.0, online 2.1.0, online legacy_v1, offline 2.0.0, offline 1.0.0, offline unknown
    let specs = [
        FleetSimCase {
            service_id: "mux",
            status: owo_ctl::FleetHealthStatus::Healthy,
            protocol_version: Some("2.0.0"),
            negotiated_version: Some("2.0.0"),
            transport: ProtocolTransport::Owod,
            expected_compat: ProtocolCompat::Current,
        },
        FleetSimCase {
            service_id: "speak",
            status: owo_ctl::FleetHealthStatus::Healthy,
            protocol_version: Some("2.1.0"),
            negotiated_version: Some("2.0.0"),
            transport: ProtocolTransport::Owod,
            expected_compat: ProtocolCompat::MinorAhead,
        },
        FleetSimCase {
            service_id: "print",
            status: owo_ctl::FleetHealthStatus::Healthy,
            protocol_version: Some(LEGACY_V1_VERSION_STR),
            negotiated_version: Some(LEGACY_V1_VERSION_STR),
            transport: ProtocolTransport::Owod,
            expected_compat: ProtocolCompat::LegacyV1,
        },
        FleetSimCase {
            service_id: "maker",
            status: owo_ctl::FleetHealthStatus::Offline,
            protocol_version: Some("2.0.0"),
            negotiated_version: None,
            transport: ProtocolTransport::Offline,
            expected_compat: ProtocolCompat::Current,
        },
        FleetSimCase {
            service_id: "macros",
            status: owo_ctl::FleetHealthStatus::Offline,
            protocol_version: Some("1.0.0"),
            negotiated_version: None,
            transport: ProtocolTransport::Offline,
            expected_compat: ProtocolCompat::Incompatible,
        },
        FleetSimCase {
            service_id: "hardware",
            status: owo_ctl::FleetHealthStatus::Offline,
            protocol_version: None,
            negotiated_version: None,
            transport: ProtocolTransport::Offline,
            expected_compat: ProtocolCompat::Unknown,
        },
    ];

    let mut health_entries = Vec::new();
    let mut ability_records = Vec::new();
    for case in specs {
        let computed = classify_compat(case.protocol_version, daemon_ver, daemon_min);
        if computed != case.expected_compat {
            return Err(format!(
                "service '{}' compat mismatch: got {computed}, expected {}",
                case.service_id, case.expected_compat
            )
            .into());
        }
        health_entries.push(owo_ctl::FleetHealthEntry {
            service_id: case.service_id.into(),
            status: case.status,
            version: "0.5.0".into(),
            protocol_version: case.protocol_version.map(str::to_owned),
            negotiated_protocol_version: case.negotiated_version.map(str::to_owned),
            transport: Some(case.transport),
            protocol_compat: Some(computed),
            uptime_secs: if case.status == owo_ctl::FleetHealthStatus::Offline { 0 } else { 120 },
            heartbeat_age_ms: None,
            ui_hang_count: None,
            subsystems: Vec::new(),
            last_error: None,
        });
        ability_records.push(ProductAbilitiesRecord {
            service_id: case.service_id.into(),
            version: "0.5.0".into(),
            online: case.status != owo_ctl::FleetHealthStatus::Offline,
            pid: if case.status == owo_ctl::FleetHealthStatus::Offline { None } else { Some(1000) },
            protocol_version: case.protocol_version.map(str::to_owned),
            negotiated_protocol_version: case.negotiated_version.map(str::to_owned),
            transport: Some(case.transport),
            protocol_compat: Some(computed),
            capabilities: vec!["commands".into()],
            abilities: AbilityManifest::default(),
            kernel_trust: owo_ctl::KernelTrust::ThirdParty,
        });
    }

    let health_res = HealthGetResult {
        daemon_status: ServiceHealthStatus::Healthy,
        daemon_uptime_secs: 600,
        daemon_version: Some("2.0.0".into()),
        daemon_protocol_version: Some(daemon_ver),
        daemon_min_protocol_version: Some(daemon_min),
        services: health_entries,
    };
    let roundtrip_h: HealthGetResult = serde_json::from_value(serde_json::to_value(&health_res)?)?;
    if roundtrip_h != health_res {
        return Err("HealthGetResult fleet sim roundtrip mismatch".into());
    }

    let abilities_res = AbilitiesGetResult {
        products: ability_records,
    };
    abilities_res.validate()?;
    let roundtrip_a: AbilitiesGetResult =
        serde_json::from_value(serde_json::to_value(&abilities_res)?)?;
    if roundtrip_a != abilities_res {
        return Err("AbilitiesGetResult fleet sim roundtrip mismatch".into());
    }

    Ok(())
}

#[test]
fn adversarial_handshake_frames_fail_closed_without_panic() -> TestResult {
    let tmp = TempTestDir::create("fuzz-hello")?;
    let sock_path = tmp.path().join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;

    let adversarial_params: Vec<Value> = vec![
        // Huge version string (10 KiB)
        serde_json::json!({
            "protocol": "owo-ctl",
            "protocol_version": "2.".repeat(5_000),
            "min_protocol_version": "2.0.0",
            "role": "client",
            "client": { "version": "0.1.0", "pid": 1, "instance_id": "fuzz-1" }
        }),
        // Zero integer
        serde_json::json!({
            "protocol": "owo-ctl",
            "protocol_version": 0,
            "min_version": 0,
            "role": "client",
            "client": { "version": "0.1.0", "pid": 1, "instance_id": "fuzz-2" }
        }),
        // Negative integer
        serde_json::json!({
            "protocol": "owo-ctl",
            "protocol_version": -1,
            "min_version": -1,
            "role": "client",
            "client": { "version": "0.1.0", "pid": 1, "instance_id": "fuzz-3" }
        }),
        // Mixed string protocol_version + int min_protocol_version
        serde_json::json!({
            "protocol": "owo-ctl",
            "protocol_version": "2.0.0",
            "min_protocol_version": 1,
            "role": "client",
            "client": { "version": "0.1.0", "pid": 1, "instance_id": "fuzz-4" }
        }),
        // Mixed int protocol_version + string min_protocol_version
        serde_json::json!({
            "protocol": "owo-ctl",
            "protocol_version": 1,
            "min_protocol_version": "2.0.0",
            "role": "client",
            "client": { "version": "0.1.0", "pid": 1, "instance_id": "fuzz-5" }
        }),
        // Mixed SemVer hello + legacy min_version smuggling
        serde_json::json!({
            "protocol": "owo-ctl",
            "protocol_version": "2.0.0",
            "min_protocol_version": "2.0.0",
            "min_version": 1,
            "role": "client",
            "client": { "version": "0.1.0", "pid": 1, "instance_id": "fuzz-6" }
        }),
        // Legacy v1 hello with smuggled unknown field
        serde_json::json!({
            "protocol": "owo-ctl",
            "protocol_version": 1,
            "min_version": 1,
            "smuggled": true,
            "role": "client",
            "client": { "version": "0.1.0", "pid": 1, "instance_id": "fuzz-7" }
        }),
    ];

    for bad_params in adversarial_params {
        let sock = sock_path.clone();
        let client_handle = thread::spawn(move || -> Result<(), String> {
            let mut c = CtlClient::connect(&sock, Duration::from_secs(2))
                .map_err(|e| format!("connect: {e}"))?;
            let map = bad_params
                .as_object()
                .ok_or_else(|| "not obj".to_owned())?
                .clone();
            let _ = c.send_request("hello", map);
            let _ = c.recv_envelope();
            Ok(())
        });

        let (stream, peer) = listener.accept_verified()?;
        let mut sess = CtlServerSession::new(stream, peer);
        let cfg = ServerConfig {
            allow_legacy_v1: true,
            ..ServerConfig::default()
        };
        if sess
            .accept_hello(
                &cfg,
                "ses_5555555555555555".into(),
                HelloSnapshot {
                    theme_preset: Some(ThemePreset::OwoBrass),
                    config_rev: 0,
                },
            )
            .is_ok()
        {
            return Err("adversarial hello params unexpectedly succeeded".into());
        }
        let _ = client_handle.join();
    }

    // Deeply nested unknown JSON field (> 64 depth) must fail closed with JsonDepthExceeded
    let mut deep = String::from(r#"{"type":"req","id":1,"method":"hello","params":{"x":"#);
    for _ in 0..65 {
        deep.push('[');
    }
    deep.push('0');
    for _ in 0..65 {
        deep.push(']');
    }
    deep.push_str("}}");
    let deep_bytes = deep.as_bytes();
    let mut wire_deep = Vec::with_capacity(4 + deep_bytes.len());
    wire_deep.extend_from_slice(&(deep_bytes.len() as u32).to_be_bytes());
    wire_deep.extend_from_slice(deep_bytes);
    if !matches!(
        decode_frame(&wire_deep, MAX_FRAME_BYTES),
        Err(CtlError::JsonDepthExceeded { .. })
    ) {
        return Err("expected deeply nested unknown field to fail with JsonDepthExceeded".into());
    }

    // > 256 KiB handshake payload must fail closed with FrameTooLarge
    let oversized_len = (MAX_FRAME_BYTES as u32) + 1;
    let mut wire_big = Vec::from(oversized_len.to_be_bytes());
    wire_big.extend_from_slice(b"{}");
    if !matches!(
        decode_frame(&wire_big, MAX_FRAME_BYTES),
        Err(CtlError::FrameTooLarge { .. })
    ) {
        return Err("expected >256 KiB handshake frame to fail with FrameTooLarge".into());
    }

    // Rogue server returning incompatible negotiated_protocol_version (3.0.0) must fail closed on CtlClient::handshake
    let sock_rogue = sock_path.clone();
    let rogue_client = thread::spawn(move || -> Result<(), String> {
        let mut c = CtlClient::connect(&sock_rogue, Duration::from_secs(2))
            .map_err(|e| format!("connect: {e}"))?;
        let hello = HelloParams {
            protocol: "owo-ctl".into(),
            protocol_version: ProtocolVersion::new(2, 0, 0),
            min_protocol_version: ProtocolVersion::new(2, 0, 0),
            spec_version: None,
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Client,
            client: ClientIdentity {
                service_id: None,
                version: "2.0.0".into(),
                pid: std::process::id(),
                instance_id: "cli-rogue-check".into(),
            },
            capabilities: Vec::new(),
            features: Vec::new(),
            required_features: Vec::new(),
        };
        match c.handshake(&hello) {
            Err(CtlError::UnsupportedVersion(_)) if !c.is_handshaken() => Ok(()),
            other => Err(format!("expected UnsupportedVersion from rogue server, got {other:?}")),
        }
    });
    let (mut stream, _peer) = listener.accept_verified()?;
    let req = owo_ctl::read_frame(&mut stream, MAX_FRAME_BYTES)?;
    let req_id = match req {
        Envelope::Req { id, .. } => id,
        other => return Err(format!("expected Req, got {other:?}").into()),
    };
    let forged = serde_json::json!({
        "protocol": "owo-ctl",
        "negotiated_protocol_version": "3.0.0",
        "server_protocol_version": "3.0.0",
        "server_min_protocol_version": "3.0.0",
        "daemon_version": "3.0.0",
        "session_id": "ses_6666666666666666",
        "max_frame_bytes": 262144,
        "ping_interval_ms": 15000,
        "idle_timeout_ms": 45000,
        "capabilities": ["registry"],
        "snapshot": { "theme_preset": "owo_brass", "config_rev": 0 }
    });
    let forged_map = forged.as_object().ok_or("forged not obj")?.clone();
    owo_ctl::write_frame(
        &mut stream,
        &Envelope::ResOk {
            id: req_id,
            result: forged_map,
        },
        MAX_FRAME_BYTES,
    )?;
    rogue_client
        .join()
        .map_err(|_| "rogue_client panicked")?
        .map_err(|e| format!("rogue_client failed: {e}"))?;

    Ok(())
}

#[test]
fn default_open_policy_peer_auth_and_advisory_requires_approval() -> TestResult {
    // PeerAuthPolicy::default() must leave reject_pty_descendants disabled (opt-in via mcp-policy.toml).
    let default_policy = PeerAuthPolicy::default();
    assert!(!default_policy.reject_pty_descendants);

    // CommandSpec.requires_approval is advisory UI metadata only: an AbilityManifest containing
    // requires_approval=true validates cleanly without gating execution.
    let spec = CommandSpec {
        name: "print.start_print".into(),
        description: "Start a 3D print job".into(),
        input_schema: Map::new(),
        output_schema: Map::new(),
        risk_tier: RiskTier::Physical,
        requires_approval: true,
        async_job: false,
        idempotent: false,
        deprecated: false,
        since_version: None,
        reversibility: None,
        extra: Map::new(),
    };
    let manifest = AbilityManifest {
        commands: vec![spec],
        ..AbilityManifest::default()
    };
    manifest.validate()?;

    // Verify PTY descendant connections succeed (tagged CallerOrigin::PtyDescendant) under default
    // PeerAuthPolicy and fail closed with PtyAncestryDenied only when reject_pty_descendants=true.
    let tmp = TempTestDir::create("ctl-open")?;
    let sock_path = tmp.path().join("owod.sock");
    let current_pid = std::process::id() as i32;

    let open_policy = PeerAuthPolicy {
        mux_pids: vec![current_pid],
        ..PeerAuthPolicy::default()
    };
    assert!(!open_policy.reject_pty_descendants);
    let listener = CtlUnixListener::bind_with_policy(&sock_path, open_policy)?;
    let sock_for_client = sock_path.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let client_handle = thread::spawn(move || -> Result<(), String> {
        let _stream = owo_ctl::connect_verified(&sock_for_client, Duration::from_secs(2))
            .map_err(|e| e.to_string())?;
        let _ = done_rx.recv();
        Ok(())
    });
    let (_stream, peer) = listener.accept_verified()?;
    assert_eq!(peer.origin, owo_ctl::CallerOrigin::PtyDescendant);
    let _ = done_tx.send(());
    client_handle
        .join()
        .map_err(|_| "client thread panicked")?
        .map_err(|e| format!("client connect failed: {e}"))?;
    drop(listener);

    let strict_policy = PeerAuthPolicy {
        mux_pids: vec![current_pid],
        reject_pty_descendants: true,
        ..PeerAuthPolicy::default()
    };
    let strict_sock = tmp.path().join("strict.sock");
    let strict_listener = CtlUnixListener::bind_with_policy(&strict_sock, strict_policy)?;
    let strict_sock_client = strict_sock.clone();
    let (strict_tx, strict_rx) = std::sync::mpsc::channel::<()>();
    let strict_client = thread::spawn(move || {
        let _stream = owo_ctl::connect_verified(&strict_sock_client, Duration::from_secs(2));
        let _ = strict_rx.recv();
    });
    match strict_listener.accept_verified() {
        Err(CtlError::PtyAncestryDenied(_)) => {}
        other => {
            let _ = strict_tx.send(());
            strict_client
                .join()
                .map_err(|_| "strict_client thread panicked")?;
            return Err(format!("expected PtyAncestryDenied, got {other:?}").into());
        }
    }
    let _ = strict_tx.send(());
    strict_client
        .join()
        .map_err(|_| "strict_client thread panicked")?;

    Ok(())
}


#[test]
fn launchd_socket_activation_peer_policy_and_connect_fail_closed() -> TestResult {
    // Only macOS launchd (UID 0, PID 1) qualifies for client-side socket-activation peer acceptance.
    assert!(owo_ctl::is_launchd_socket_activation_peer(0, 1));
    assert!(!owo_ctl::is_launchd_socket_activation_peer(0, 2));
    assert!(!owo_ctl::is_launchd_socket_activation_peer(0, 0));
    assert!(!owo_ctl::is_launchd_socket_activation_peer(0, -1));
    assert!(!owo_ctl::is_launchd_socket_activation_peer(501, 1));
    assert!(!owo_ctl::is_launchd_socket_activation_peer(501, 501));

    // Live same-UID 0600 socket in 0700 dir succeeds through connect_verified_with_policy
    // and strict server-side accept_verified.
    let dir = TempTestDir::create("lchd")?;
    let sock_path = dir.path().join("ctl.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let accept_handle = thread::spawn(move || {
        let (_stream, peer) = listener.accept_verified()?;
        // Keep the accepted stream open until the client finishes peer verification.
        let _ = done_rx.recv();
        Ok::<_, CtlError>(peer)
    });

    let (_stream, peer) = owo_ctl::connect_verified_with_policy(
        &sock_path,
        Duration::from_secs(2),
        &PeerAuthPolicy::default(),
    )?;
    // SAFETY: `geteuid()` is thread-safe and infallible.
    let my_uid = unsafe { libc::geteuid() };
    assert_eq!(peer.euid, my_uid);
    assert_eq!(peer.pid, i32::try_from(std::process::id())?);

    let _ = done_tx.send(());
    let accepted_peer = accept_handle
        .join()
        .map_err(|_| "accept thread panicked")??;
    assert_eq!(accepted_peer.euid, my_uid);
    assert_eq!(accepted_peer.pid, i32::try_from(std::process::id())?);

    // Wrong-mode (0644) and symlinked sockets MUST fail closed before connecting.
    let bad_dir = TempTestDir::create("lchdb")?;
    let bad_sock = bad_dir.path().join("bad.sock");
    let _bad_listener = CtlUnixListener::bind(&bad_sock)?;
    fs::set_permissions(&bad_sock, fs::Permissions::from_mode(0o644))?;
    assert!(matches!(
        owo_ctl::connect_verified_with_policy(
            &bad_sock,
            Duration::from_secs(1),
            &PeerAuthPolicy::default(),
        ),
        Err(CtlError::InsecurePermissions { .. })
    ));

    let link_sock = bad_dir.path().join("link.sock");
    std::os::unix::fs::symlink(&bad_sock, &link_sock)?;
    assert!(matches!(
        owo_ctl::connect_verified_with_policy(
            &link_sock,
            Duration::from_secs(1),
            &PeerAuthPolicy::default(),
        ),
        Err(CtlError::SymlinkRefused(_))
    ));

    Ok(())
}

#[test]
fn split_stream_tolerates_peer_closed_and_drains_buffered_frame() -> TestResult {
    let dir = TempTestDir::create("splc")?;
    let sock_path = dir.path().join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;
    let (connected_tx, connected_rx) = std::sync::mpsc::channel::<()>();

    let server_handle = thread::spawn(move || -> Result<(), String> {
        let (mut stream, _peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        // Wait for client peer verification to finish before deliberately closing the peer socket.
        let _ = connected_rx.recv();
        owo_ctl::write_frame(&mut stream, &Envelope::Pong { ts_ms: 99_001 }, 131_072)
            .map_err(|e| e.to_string())?;
        drop(stream);
        Ok(())
    });

    let (client_stream, _peer) = owo_ctl::connect_verified(&sock_path, Duration::from_secs(2))?;
    let _ = connected_tx.send(());
    server_handle
        .join()
        .map_err(|_| "server thread panicked")?
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    // Wait until kernel delivers the buffered frame + peer hangup.
    let ready = wait_ready(
        client_stream.as_raw_fd(),
        PollInterest::Readable,
        Duration::from_secs(2),
    )?;
    if !ready.readable && !ready.hangup {
        return Err("expected readable or hangup after peer close".into());
    }

    let split = SplitStream::split(client_stream)?;
    let mut reader = split.reader;
    let env = owo_ctl::read_frame(&mut reader, 131_072)?;
    assert_eq!(env, Envelope::Pong { ts_ms: 99_001 });
    Ok(())
}

#[test]
fn v2_wire_codec_session_and_red_team_invariants_conformance() -> TestResult {
    // 1. Fail-closed bit 30 CBOR reservation and bit 31 inband dispatch.
    let cbor_word = owo_ctl::CBOR_RESERVED_BIT | 12u32;
    let mut cbor_buf = cbor_word.to_be_bytes().to_vec();
    cbor_buf.extend_from_slice(&[0u8; 12]);
    assert_eq!(
        owo_ctl::decode_wire_frame(&cbor_buf, MAX_FRAME_BYTES)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidFrame)
    );

    // 2. Zero-parse &RawValue forwarding preserves nested payload verbatim.
    let raw_bytes = br#"{"type":"req","id":1,"method":"service.call","params":{"service_id":"synth-pro","action":"ping","arguments":{"b":2,"a":1}}}"#;
    let borrowed = owo_ctl::decode_borrowed_raw_payload(raw_bytes)?;
    let framed = owo_ctl::encode_borrowed_raw_frame(&borrowed, MAX_FRAME_BYTES)?;
    let owned = owo_ctl::decode_raw_frame(&framed, MAX_FRAME_BYTES)?;
    assert_eq!(owo_ctl::encode_raw_frame(&owned, MAX_FRAME_BYTES)?, framed);

    // 3. End-to-end AF_UNIX v2 handshake: features[] intersection, hub_epoch/seq stamping,
    //    inband frame dispatch, and idempotent rpc.cancel.
    let dir = TempTestDir::create("v2conf")?;
    let sock_path = dir.path().join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;

    let srv_handle = thread::spawn(move || -> Result<(), String> {
        let (stream, peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        let mut sess = CtlServerSession::new(stream, peer);
        let cfg = ServerConfig {
            hub_epoch: 11,
            direct_local_socket: true,
            local_host_id: Some("mac-host".into()),
            ..ServerConfig::default()
        };
        let _ = sess
            .accept_hello(
                &cfg,
                "ses_0123456789abcdef".into(),
                HelloSnapshot {
                    theme_preset: Some(ThemePreset::OwoBrass),
                    config_rev: 2,
                },
            )
            .map_err(|e| e.to_string())?;
        if !sess.has_feature(owo_ctl::FEATURE_SCM_RIGHTS)
            || !sess.has_feature(owo_ctl::FEATURE_RPC_CANCEL)
        {
            return Err("expected scm_rights and rpc_cancel negotiated on local socket".into());
        }
        sess.send_inband(9, b"bin-payload").map_err(|e| e.to_string())?;
        let mut note = Map::new();
        note.insert("topic".into(), serde_json::json!("synth-pro.tick"));
        note.insert("source_service".into(), serde_json::json!("synth-pro"));
        note.insert("payload".into(), serde_json::json!({}));
        let seq = sess
            .send_stamped_notify("event.emit", Some(500), note)
            .map_err(|e| e.to_string())?;
        if seq != 1 {
            return Err(format!("expected seq=1, got {seq}"));
        }
        // Receive service.call, track in-flight, then cancel idempotently.
        let req_id = match sess.recv_envelope().map_err(|e| e.to_string())? {
            Envelope::Req { id, .. } => id,
            other => return Err(format!("expected Req, got {other:?}")),
        };
        sess.track_incoming_request(req_id)
            .map_err(|e| e.to_string())?;
        match sess.recv_envelope().map_err(|e| e.to_string())? {
            Envelope::Notify { method, params, .. } if method == "rpc.cancel" => {
                let p: owo_ctl::RpcCancelParams =
                    serde_json::from_value(Value::Object(params)).map_err(|e| e.to_string())?;
                let r1 = sess
                    .cancel_and_respond(p.target_id, p.reason.as_deref())
                    .map_err(|e| e.to_string())?;
                let r2 = sess
                    .cancel_and_respond(p.target_id, p.reason.as_deref())
                    .map_err(|e| e.to_string())?;
                if !r1.cancelled || r2.cancelled || !r2.already_completed {
                    return Err(format!("unexpected cancel states: {r1:?} / {r2:?}"));
                }
            }
            other => return Err(format!("expected rpc.cancel notify, got {other:?}")),
        }
        Ok(())
    });

    let mut client = CtlClient::connect(&sock_path, Duration::from_secs(2))?;
    let hello_res = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.into(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some("2.0.0".into()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some("synth-pro".into()),
            version: "2.0.0".into(),
            pid: std::process::id(),
            instance_id: "synth-pro-conf".into(),
        },
        capabilities: vec!["commands".into()],
        features: vec![
            owo_ctl::FEATURE_SCM_RIGHTS.into(),
            owo_ctl::FEATURE_RPC_CANCEL.into(),
        ],
        required_features: vec![owo_ctl::FEATURE_RPC_CANCEL.into()],
    })?;
    assert_eq!(hello_res.hub_epoch, Some(11));
    assert!(client.has_feature(owo_ctl::FEATURE_SCM_RIGHTS));

    match client.recv_wire_frame()? {
        owo_ctl::WireFrame::Inband(f) => {
            assert_eq!(f.stream_id, 9);
            assert_eq!(f.payload, b"bin-payload");
        }
        other => return Err(format!("expected Inband frame, got {other:?}").into()),
    }
    match client.recv_wire_frame()? {
        owo_ctl::WireFrame::Control(Envelope::Notify {
            method,
            seq,
            params,
            ..
        }) => {
            assert_eq!(method, "event.emit");
            assert_eq!(seq, Some(1));
            assert_eq!(params.get("hub_epoch"), Some(&serde_json::json!(11)));
            assert!(client.observe_notify_seq(11, 1));
        }
        other => return Err(format!("expected stamped Notify, got {other:?}").into()),
    }

    let req_id = client.send_request("service.call", Map::new())?;
    client.send_rpc_cancel(req_id, Some("stop"))?;
    match client.recv_envelope()? {
        Envelope::ResErr { id, error } => {
            assert_eq!(id, req_id);
            assert_eq!(error.code, ErrorCode::Cancelled);
        }
        other => return Err(format!("expected ResErr(Cancelled), got {other:?}").into()),
    }

    // 4. All 9 Red-Team Invariants enforced in conformance.rs:
    // #1: call_stack cycles, depth > 8, deadline expiration, timeout clamping, circuit breaker exclusion.
    let cycle_err = owo_ctl::validate_call_stack(&["mux".into(), "buddy".into()], "mux")
        .err()
        .ok_or("expected cycle error")?;
    assert_eq!(cycle_err.error_code(), ErrorCode::CycleDetected);
    assert!(!owo_ctl::is_circuit_breaker_fault(&cycle_err));
    assert!(!owo_ctl::is_circuit_breaker_fault(&CtlError::InvalidParams("bad".into())));
    assert!(owo_ctl::is_circuit_breaker_fault(&CtlError::Timeout("slow".into())));
    let max_stack: Vec<String> = (0..owo_ctl::MAX_CALL_STACK_DEPTH)
        .map(|i| format!("svc-{i}"))
        .collect();
    assert_eq!(
        owo_ctl::validate_call_stack(&max_stack, "svc-next")
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );
    assert_eq!(
        owo_ctl::enforce_call_deadline(Some(100), 500, 100)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::Timeout)
    );
    assert_eq!(owo_ctl::enforce_call_deadline(Some(250), 500, 100)?, (150, 250));

    // #2 & #7: SCM_RIGHTS gated to local sockets, stream quota & fallback to inband.
    assert!(
        !owo_ctl::negotiate_features(
            &[owo_ctl::FEATURE_SCM_RIGHTS.into()],
            &[],
            &[owo_ctl::FEATURE_SCM_RIGHTS.into()],
            false,
        )?
        .iter()
        .any(|f| f == owo_ctl::FEATURE_SCM_RIGHTS)
    );

    // #3: Echo-free config canonical no-op & distinct client_id self-echo detection.
    assert!(owo_ctl::is_canonical_noop_config_value(
        &serde_json::json!({"a": 1, "b": 2}),
        &serde_json::json!({"b": 2, "a": 1}),
    ));
    assert!(client.is_self_echo(hello_res.client_id.as_deref()));
    assert!(!client.is_self_echo(Some("cli_other")));

    // #5: Forward-tolerant notifications/results vs strict ServiceCallParams.
    let lagged: owo_ctl::EventLaggedParams = serde_json::from_value(serde_json::json!({
        "dropped_count": 3,
        "next_seq": 10,
        "hub_epoch": 11,
        "seq": 9,
        "future_lag_hint": true
    }))?;
    assert_eq!(lagged.dropped_count, 3);
    assert!(serde_json::from_value::<owo_ctl::ServiceCallParams>(serde_json::json!({
        "service_id": "synth-pro",
        "action": "ping",
        "smuggled": true
    }))
    .is_err());

    // #6: Peering loop guard (hop_count <= 1, origin_host, reserved host_id).
    assert_eq!(
        owo_ctl::validate_peering_notification(Some("peer-a"), Some(2), Some("local"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::CycleDetected)
    );
    assert_eq!(
        owo_ctl::validate_peering_notification(Some("all"), Some(0), Some("local"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        owo_ctl::validate_peering_notification(Some("local"), Some(1), Some("mac-host"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    // #8: Secret config write rejects plaintext and allows keychain references.
    assert_eq!(
        owo_ctl::validate_secret_config_write(true, &serde_json::json!("plaintext-val"))
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::SecretRejected)
    );
    owo_ctl::validate_secret_config_write(true, &serde_json::json!("keychain:owo.auth.gh"))?;

    // #9: Namespace reservation, product write scope, and service quotas.
    assert_eq!(
        owo_ctl::validate_service_namespace_registration("owo-ptyd", None, Some("TEAM123"), true)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        owo_ctl::validate_product_write_scope(
            PeerRole::Product,
            Some("synth-pro"),
            Some("synth-pro"),
            Some("buddy.gain")
        )
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        owo_ctl::validate_service_quotas(owo_ctl::MAX_CONNS_PER_SERVICE + 1, 1)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::TooManyInflight)
    );

    // 5. Wave 1 #27 handoff: cold launchd peer without re-verifier fails closed in handshake.
    let (cold_c, cold_s) = std::os::unix::net::UnixStream::pair()?;
    let cold_srv_peer = owo_ctl::VerifiedPeer {
        euid: 501,
        egid: 501,
        pid: 4242,
        pidversion: 1,
        audit_token: [0, 501, 501, 0, 0, 4242, 0, 1],
        code_signing: None,
        origin: owo_ctl::CallerOrigin::LocalCli,
    };
    let cold_srv = thread::spawn(move || -> Result<(), String> {
        let mut s = CtlServerSession::new(cold_s, cold_srv_peer);
        let _ = s
            .accept_hello(
                &ServerConfig::default(),
                "ses_1234567890abcdef".into(),
                HelloSnapshot {
                    theme_preset: Some(ThemePreset::OwoBrass),
                    config_rev: 1,
                },
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    });
    let cold_peer = owo_ctl::VerifiedPeer {
        euid: 0,
        egid: 0,
        pid: 1,
        pidversion: 1,
        audit_token: [0, 0, 0, 0, 0, 1, 0, 1],
        code_signing: None,
        origin: owo_ctl::CallerOrigin::LocalCli,
    };
    let mut cold_client = CtlClient::from_stream(cold_c, cold_peer);
    let cold_err = cold_client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.into(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".into(),
            pid: std::process::id(),
            instance_id: "cold-check".into(),
        },
        capabilities: Vec::new(),
        features: Vec::new(),
        required_features: Vec::new(),
    });
    assert_eq!(
        cold_err.err().map(|e| e.error_code()),
        Some(ErrorCode::Unauthorized)
    );
    assert!(!cold_client.is_handshaken());
    cold_srv
        .join()
        .map_err(|_| "cold_srv thread panicked")?
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    srv_handle
        .join()
        .map_err(|_| "server thread panicked")?
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    Ok(())
}

#[test]
fn fail_closed_on_group_and_world_writable_socket_dir_and_lockfile() -> TestResult {
    // 1. Group/world-writable socket directories (0777, 0775) fail closed without fchmod.
    for bad_dir_mode in [0o777_u32, 0o775_u32] {
        let dir = TempTestDir::create(&format!("bad-sockdir-{bad_dir_mode:o}"))?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(bad_dir_mode))?;

        let err = ensure_socket_dir(dir.path())
            .err()
            .ok_or("ensure_socket_dir must fail closed on group/world-writable dir")?;
        assert!(
            matches!(err, CtlError::InsecurePermissions { mode, .. } if (mode & 0o777) == bad_dir_mode),
            "expected InsecurePermissions({bad_dir_mode:#o}), got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(&dir.path().display().to_string()),
            "missing path in: {msg}"
        );
        assert!(
            msg.contains(&format!("{bad_dir_mode:04o}")),
            "missing octal mode in: {msg}"
        );
        assert!(
            msg.contains("chmod 0700"),
            "missing chmod guidance in: {msg}"
        );

        let after_mode = fs::symlink_metadata(dir.path())?.permissions().mode() & 0o777;
        assert_eq!(
            after_mode, bad_dir_mode,
            "socket dir mode must remain untouched on fail-closed"
        );

        let sock_path = dir.path().join("owod.sock");
        let bind_err = CtlUnixListener::bind(&sock_path)
            .err()
            .ok_or("bind must fail closed on group/world-writable dir")?;
        assert!(matches!(bind_err, CtlError::InsecurePermissions { .. }));
        assert_eq!(
            fs::symlink_metadata(dir.path())?.permissions().mode() & 0o777,
            bad_dir_mode
        );
    }

    // 2. Group/world-writable lockfile (0666, 0660) fails closed without fchmod.
    for bad_lock_mode in [0o666_u32, 0o660_u32] {
        let dir = TempTestDir::create(&format!("bad-lock-{bad_lock_mode:o}"))?;
        let lock_path = dir.path().join(owo_ctl::DEFAULT_LOCK_NAME);
        fs::write(&lock_path, b"")?;
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(bad_lock_mode))?;

        let sock_path = dir.path().join("owod.sock");
        let err = CtlUnixListener::bind(&sock_path)
            .err()
            .ok_or("bind must fail closed on group/world-writable lockfile")?;
        assert!(
            matches!(err, CtlError::InsecurePermissions { mode, .. } if (mode & 0o777) == bad_lock_mode),
            "expected InsecurePermissions({bad_lock_mode:#o}), got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(&lock_path.display().to_string()),
            "missing path in: {msg}"
        );
        assert!(
            msg.contains(&format!("{bad_lock_mode:04o}")),
            "missing octal mode in: {msg}"
        );
        assert!(
            msg.contains("chmod 0600"),
            "missing chmod guidance in: {msg}"
        );

        let after_mode = fs::symlink_metadata(&lock_path)?.permissions().mode() & 0o777;
        assert_eq!(
            after_mode, bad_lock_mode,
            "lockfile mode must remain untouched on fail-closed"
        );
    }

    // 3. Pre-existing stale 0666 socket file fails closed without unlinking or chmod.
    {
        let dir = TempTestDir::create("bad-stale-sock")?;
        let sock_path = dir.path().join("owod.sock");
        let raw = std::os::unix::net::UnixListener::bind(&sock_path)?;
        drop(raw);
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o666))?;

        let err = CtlUnixListener::bind(&sock_path)
            .err()
            .ok_or("bind must fail closed on pre-existing 0666 socket")?;
        assert!(
            matches!(err, CtlError::InsecurePermissions { mode, .. } if (mode & 0o777) == 0o666),
            "expected InsecurePermissions(0666), got {err:?}"
        );
        assert_eq!(
            fs::symlink_metadata(&sock_path)?.permissions().mode() & 0o777,
            0o666,
            "stale 0666 socket must remain untouched on fail-closed"
        );
    }

    // 4. Safe auto-heal regression: read-excessive 0644 lockfile tightens to 0600.
    {
        let dir = TempTestDir::create("safe-lock-0644")?;
        let lock_path = dir.path().join(owo_ctl::DEFAULT_LOCK_NAME);
        fs::write(&lock_path, b"")?;
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644))?;

        let sock_path = dir.path().join("owod.sock");
        let listener = CtlUnixListener::bind(&sock_path)?;
        assert_eq!(
            fs::symlink_metadata(&lock_path)?.permissions().mode() & 0o777,
            0o600
        );
        drop(listener);
    }

    Ok(())
}

fn parse_audit_token_array(
    val: &Value,
    label: &str,
) -> Result<AuditToken, Box<dyn std::error::Error>> {
    let arr = val
        .as_array()
        .ok_or_else(|| format!("{label}: audit_token must be an array"))?;
    if arr.len() != 8 {
        return Err(format!("{label}: audit_token must have 8 words, got {}", arr.len()).into());
    }
    let mut token = [0u32; 8];
    for (idx, word) in arr.iter().enumerate() {
        let num = word
            .as_u64()
            .ok_or_else(|| format!("{label}: audit_token[{idx}] must be an unsigned integer"))?;
        token[idx] = u32::try_from(num)
            .map_err(|_| format!("{label}: audit_token[{idx}] overflows u32: {num}"))?;
    }
    Ok(token)
}

fn parse_code_signing_identity(
    val: &Value,
    label: &str,
) -> Result<PeerCodeSigningIdentity, Box<dyn std::error::Error>> {
    let obj = val
        .as_object()
        .ok_or_else(|| format!("{label}: identity must be an object"))?;
    let signing_identifier = match obj.get("signing_identifier") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        other => return Err(format!("{label}: invalid signing_identifier {other:?}").into()),
    };
    let team_identifier = match obj.get("team_identifier") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        other => return Err(format!("{label}: invalid team_identifier {other:?}").into()),
    };
    let is_adhoc = obj
        .get("is_adhoc")
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("{label}: missing bool is_adhoc"))?;
    let is_valid = obj
        .get("is_valid")
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("{label}: missing bool is_valid"))?;
    Ok(PeerCodeSigningIdentity {
        signing_identifier,
        team_identifier,
        is_adhoc,
        is_valid,
    })
}

fn classify_peer_auth_error(err: &CtlError) -> &'static str {
    match err {
        CtlError::PeerUidMismatch { .. } => "peer_uid_mismatch",
        CtlError::PeerAuth(_) => "peer_auth",
        _ => "other",
    }
}

#[test]
fn golden_peer_auth_vectors_parity_and_build_policy() -> TestResult {
    let raw = fs::read_to_string(fixtures_dir().join("peer-auth-vectors.json"))?;
    let doc: Value = serde_json::from_str(&raw)?;

    // 1. `audit_token_vectors` -> `validate_audit_token_fields`
    let audit_vectors = doc
        .get("audit_token_vectors")
        .and_then(Value::as_array)
        .ok_or("missing audit_token_vectors array")?;
    if audit_vectors.len() < 10 {
        return Err(format!(
            "expected >= 10 audit_token_vectors, got {}",
            audit_vectors.len()
        )
        .into());
    }
    for vec in audit_vectors {
        let id = vec
            .get("id")
            .and_then(Value::as_str)
            .ok_or("vector missing id")?;
        let token =
            parse_audit_token_array(vec.get("audit_token").ok_or("missing audit_token")?, id)?;
        let expected_euid = u32::try_from(
            vec.get("expected_euid")
                .and_then(Value::as_u64)
                .ok_or("missing expected_euid")?,
        )?;
        let expected_egid = match vec.get("expected_egid") {
            Some(Value::Null) | None => None,
            Some(v) => Some(u32::try_from(v.as_u64().ok_or("invalid expected_egid")?)?),
        };
        let expected_pid = match vec.get("expected_pid") {
            Some(Value::Null) | None => None,
            Some(v) => Some(i32::try_from(v.as_i64().ok_or("invalid expected_pid")?)?),
        };
        let expected_ok = vec
            .get("expected_ok")
            .and_then(Value::as_bool)
            .ok_or("missing expected_ok")?;
        let expected_error = vec.get("expected_error").and_then(Value::as_str);

        let res = validate_audit_token_fields(&token, expected_euid, expected_egid, expected_pid);
        match (expected_ok, res) {
            (true, Ok(())) => {}
            (false, Err(err)) => {
                assert_eq!(
                    Some(classify_peer_auth_error(&err)),
                    expected_error,
                    "audit_token vector '{id}' error mismatch: {err:?}"
                );
            }
            (true, Err(err)) => {
                return Err(
                    format!("audit_token vector '{id}' unexpectedly failed: {err:?}").into(),
                );
            }
            (false, Ok(())) => {
                return Err(format!("audit_token vector '{id}' unexpectedly passed").into());
            }
        }
    }

    // 2. `launchd_activation_vectors` -> `validate_launchd_activation_peer`
    let launchd_vectors = doc
        .get("launchd_activation_vectors")
        .and_then(Value::as_array)
        .ok_or("missing launchd_activation_vectors array")?;
    if launchd_vectors.len() < 10 {
        return Err(format!(
            "expected >= 10 launchd_activation_vectors, got {}",
            launchd_vectors.len()
        )
        .into());
    }
    for vec in launchd_vectors {
        let id = vec
            .get("id")
            .and_then(Value::as_str)
            .ok_or("vector missing id")?;
        let peer_uid = u32::try_from(
            vec.get("peer_uid")
                .and_then(Value::as_u64)
                .ok_or("missing peer_uid")?,
        )?;
        let peer_gid = u32::try_from(
            vec.get("peer_gid")
                .and_then(Value::as_u64)
                .ok_or("missing peer_gid")?,
        )?;
        let peer_pid = i32::try_from(
            vec.get("peer_pid")
                .and_then(Value::as_i64)
                .ok_or("missing peer_pid")?,
        )?;
        let expected_uid = u32::try_from(
            vec.get("expected_uid")
                .and_then(Value::as_u64)
                .ok_or("missing expected_uid")?,
        )?;
        let token =
            parse_audit_token_array(vec.get("audit_token").ok_or("missing audit_token")?, id)?;
        let allow_launchd = vec
            .get("allow_launchd_activation")
            .and_then(Value::as_bool)
            .ok_or("missing allow_launchd_activation")?;
        let verify_code_signing = vec
            .get("verify_code_signing")
            .and_then(Value::as_bool)
            .ok_or("missing verify_code_signing")?;
        let expected_ok = vec
            .get("expected_ok")
            .and_then(Value::as_bool)
            .ok_or("missing expected_ok")?;
        let expected_outcome = vec.get("expected_outcome").and_then(Value::as_str);
        let expected_verify = vec
            .get("expected_verify_code_signing")
            .and_then(Value::as_bool);
        let expected_error = vec.get("expected_error").and_then(Value::as_str);

        let policy = PeerAuthPolicy {
            verify_code_signing,
            ..PeerAuthPolicy::default()
        };
        let res = validate_launchd_activation_peer(
            peer_uid,
            peer_gid,
            peer_pid,
            expected_uid,
            &token,
            &policy,
            allow_launchd,
        );
        match (expected_ok, res) {
            (true, Ok(outcome)) => {
                let (actual_name, actual_verify) = match outcome {
                    LaunchdActivationOutcome::DirectSameUid {
                        verify_code_signing,
                    } => ("direct_same_uid", verify_code_signing),
                    LaunchdActivationOutcome::ColdLaunchd => ("cold_launchd", false),
                    LaunchdActivationOutcome::WarmHandoff {
                        verify_code_signing,
                    } => ("warm_handoff", verify_code_signing),
                };
                assert_eq!(
                    Some(actual_name),
                    expected_outcome,
                    "launchd vector '{id}' outcome mismatch"
                );
                assert_eq!(
                    Some(actual_verify),
                    expected_verify,
                    "launchd vector '{id}' verify_code_signing mismatch"
                );
            }
            (false, Err(err)) => {
                assert_eq!(
                    Some(classify_peer_auth_error(&err)),
                    expected_error,
                    "launchd vector '{id}' error mismatch: {err:?}"
                );
            }
            (true, Err(err)) => {
                return Err(format!("launchd vector '{id}' unexpectedly failed: {err:?}").into());
            }
            (false, Ok(outcome)) => {
                return Err(
                    format!("launchd vector '{id}' unexpectedly passed: {outcome:?}").into(),
                );
            }
        }
    }

    // 3. `code_signing_vectors` -> `validate_peer_code_signing`
    let signing_vectors = doc
        .get("code_signing_vectors")
        .and_then(Value::as_array)
        .ok_or("missing code_signing_vectors array")?;
    if signing_vectors.len() < 12 {
        return Err(format!(
            "expected >= 12 code_signing_vectors, got {}",
            signing_vectors.len()
        )
        .into());
    }
    for vec in signing_vectors {
        let id = vec
            .get("id")
            .and_then(Value::as_str)
            .ok_or("vector missing id")?;
        let self_id = parse_code_signing_identity(
            vec.get("self_identity").ok_or("missing self_identity")?,
            id,
        )?;
        let peer_id = parse_code_signing_identity(
            vec.get("peer_identity").ok_or("missing peer_identity")?,
            id,
        )?;
        let required_team_id = vec.get("required_team_id").and_then(Value::as_str);
        let expected_ok = vec
            .get("expected_ok")
            .and_then(Value::as_bool)
            .ok_or("missing expected_ok")?;
        let expected_error = vec.get("expected_error").and_then(Value::as_str);

        let res = validate_peer_code_signing(&self_id, &peer_id, required_team_id);
        match (expected_ok, res) {
            (true, Ok(())) => {}
            (false, Err(err)) => {
                assert_eq!(
                    Some(classify_peer_auth_error(&err)),
                    expected_error,
                    "code_signing vector '{id}' error mismatch: {err:?}"
                );
            }
            (true, Err(err)) => {
                return Err(
                    format!("code_signing vector '{id}' unexpectedly failed: {err:?}").into(),
                );
            }
            (false, Ok(())) => {
                return Err(format!("code_signing vector '{id}' unexpectedly passed").into());
            }
        }
    }

    // 4. `resolve_peer_auth_for_build` covers debug vs release, Team-ID derivation, and fail-closed.
    let dev_id_self = PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.owod".into()),
        team_identifier: Some("TEAM123456".into()),
        is_adhoc: false,
        is_valid: true,
    };
    let dev_id_no_team = PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.owod".into()),
        team_identifier: None,
        is_adhoc: false,
        is_valid: true,
    };
    let adhoc_self = PeerCodeSigningIdentity {
        signing_identifier: Some("owod-local".into()),
        team_identifier: None,
        is_adhoc: true,
        is_valid: true,
    };

    let debug_resolved: ResolvedPeerAuth =
        resolve_peer_auth_for_build(false, None, Some(&dev_id_self), false, false)?;
    assert!(!debug_resolved.peer_policy.verify_code_signing);
    assert!(!debug_resolved.enforce_team_id_for_owo);
    assert_eq!(debug_resolved.peer_policy.required_team_id, None);

    let release_inferred =
        resolve_peer_auth_for_build(true, None, Some(&dev_id_self), false, false)?;
    assert!(release_inferred.peer_policy.verify_code_signing);
    assert!(release_inferred.enforce_team_id_for_owo);
    assert_eq!(
        release_inferred.peer_policy.required_team_id.as_deref(),
        Some("TEAM123456")
    );

    // Signed Developer ID release ignores `allow_adhoc_override`.
    let release_signed_no_downgrade =
        resolve_peer_auth_for_build(true, None, Some(&dev_id_self), false, true)?;
    assert_eq!(release_signed_no_downgrade, release_inferred);

    // Developer ID release lacking Team ID MUST fail closed.
    assert!(matches!(
        resolve_peer_auth_for_build(true, None, Some(&dev_id_no_team), false, false),
        Err(CtlError::PeerAuth(_))
    ));
    // Mismatched compiled OWO_TEAM_ID vs Developer ID self Team ID MUST fail closed.
    assert!(matches!(
        resolve_peer_auth_for_build(true, Some("OTHER99999"), Some(&dev_id_self), false, false),
        Err(CtlError::PeerAuth(_))
    ));
    // Ad-hoc release without override enforces verify_code_signing + enforce_team_id_for_owo.
    let release_adhoc = resolve_peer_auth_for_build(true, None, Some(&adhoc_self), false, false)?;
    assert!(release_adhoc.peer_policy.verify_code_signing);
    assert!(release_adhoc.enforce_team_id_for_owo);
    assert_eq!(release_adhoc.peer_policy.required_team_id, None);

    // Explicit ad-hoc override works ONLY on unsigned/ad-hoc release without OWO_TEAM_ID.
    let release_adhoc_opt_out =
        resolve_peer_auth_for_build(true, None, Some(&adhoc_self), false, true)?;
    assert!(!release_adhoc_opt_out.peer_policy.verify_code_signing);
    assert!(!release_adhoc_opt_out.enforce_team_id_for_owo);

    #[cfg(target_os = "macos")]
    {
        let live_self = query_self_code_signing()?;
        assert!(
            live_self.is_valid,
            "live test binary self signature should be valid"
        );
        assert!(
            live_self
                .signing_identifier
                .as_deref()
                .is_some_and(|s| !s.is_empty()),
            "live test binary should expose kSecCodeInfoIdentifier"
        );
    }

    Ok(())
}
