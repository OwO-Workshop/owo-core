//! Zero-async, handrolled `owo-ctl` v2 (SemVer 2.0.0) bidirectional control protocol and
//! hardened UDS client/server crate for OwO products and `owod`.

pub mod agent_profile;
pub mod agent_registry;
pub mod artifacts;
pub mod auth_ref;
pub mod capture;
pub mod client;
pub mod clock;
pub mod codec;
pub mod contracts;
pub mod error;
#[cfg(any(test, feature = "sim"))]
pub mod fuzz;
pub mod hash;
pub mod helper;
pub mod host;
pub mod hw_display;
pub mod io_poll;
#[cfg(feature = "keychain")]
pub mod keychain;
pub mod legacy_toml;
pub mod logging;
pub mod manifest;
pub mod metrics;
pub mod model;
pub mod operate;
pub mod owor;
pub mod peer;
pub mod qos;
pub mod reconnect;
pub mod server;
pub mod session_presets;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
pub mod sqlite_fs;
pub mod stream;
pub mod tcc_gate;
#[cfg(feature = "tokio")]
pub mod tokio_host;
pub mod transport;
pub mod umask;
pub mod version;

/// Canonical protocol identifier negotiated during `hello`.
pub const PROTOCOL_NAME: &str = "owo-ctl";

/// Current `owo-ctl` SemVer 2.0.0 wire protocol version string.
pub const PROTOCOL_VERSION_STR: &str = "2.0.0";

/// Minimum supported `owo-ctl` SemVer 2.0.0 wire protocol version string.
pub const MIN_PROTOCOL_VERSION_STR: &str = "2.0.0";

/// Current `owo-ctl` wire protocol version (`2.0.0`).
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::new(2, 0, 0);

/// Minimum supported `owo-ctl` wire protocol version (`2.0.0`).
pub const MIN_PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::new(2, 0, 0);

/// Maximum `sockaddr_un.sun_path` length minus trailing NUL byte (`SPEC.md` §2.1).
pub const MAX_SUN_PATH_BYTES: usize = 103;

/// Maximum control-plane frame payload size in bytes (`256 KiB`, `SPEC.md` §3.1).
pub const MAX_FRAME_BYTES: usize = 262_144;

/// Maximum `event.emit` payload size in bytes (`4 KiB`, `SPEC.md` §6.7).
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 4_096;

/// Maximum `state.publish` / `state.delta` payload size in bytes (`4 KiB`, `SPEC.md` §6.8).
pub const MAX_STATE_PAYLOAD_BYTES: usize = 4_096;

/// Maximum JSON nesting depth enforced before invoking `serde_json` (`SPEC.md` §3.1).
pub const MAX_JSON_DEPTH: usize = 64;

/// Mandatory frame #1 `hello` handshake deadline in milliseconds (`SPEC.md` §8).
pub const HANDSHAKE_TIMEOUT_MS: u64 = 2_000;

/// Per-frame write deadline in milliseconds (`SPEC.md` §8).
pub const WRITE_TIMEOUT_MS: u64 = 2_000;

/// Default keepalive ping interval in milliseconds (`SPEC.md` §8).
pub const PING_INTERVAL_MS: u64 = 15_000;

/// macOS App Nap keepalive interval (`0` disables idle pings, `CHARTER.md` §10.6).
pub const APP_NAP_PING_INTERVAL_MS: u64 = 0;

/// Default liveness deadline (3 missed pongs) in milliseconds (`SPEC.md` §8).
pub const LIVENESS_TIMEOUT_MS: u64 = 45_000;

/// Maximum concurrent in-flight requests per direction (`SPEC.md` §8).
pub const MAX_INFLIGHT_REQUESTS: usize = 32;

/// Maximum concurrent connections on `owod` (plus 4 reserved health slots, `SPEC.md` §8).
pub const MAX_CONNECTIONS: usize = 64;

/// Reserved health-probe connection overflow slots (`SPEC.md` §8).
pub const RESERVED_HEALTH_SLOTS: usize = 4;

pub use auth_ref::{
    AuthRefError, FORBIDDEN_INJECTED_ENV_VARS, ResolvedAuthRef, validate_injected_env_var_name,
    validate_resolved_profile_slug,
};
pub use capture::{
    CAPTURE_MAX_PNG_BYTES, CAPTURE_MAX_PNG_DIM, CAPTURE_PNG_MAGIC, CaptureError,
    CapturesDirHealth, StagedCaptureGuard, ValidatedPng, allocate_staged_capture_path,
    ensure_captures_dir, inspect_captures_dir, promote_staged_png,
    read_and_validate_png_file_with_max_dim, stage_validate_and_promote_png,
    strip_trailing_slashes, validate_capture_out_path, validate_png_bytes,
    validate_png_bytes_with_max_dim, write_atomic_0600_nofollow,
};
pub use client::{CtlClient, DaemonSession, PeerReverifyFn, SyncCursor, SyncStep};
pub use clock::{Clock, UptimeClock};
pub use codec::{
    BorrowedRawEnvelope, FRAME_HEADER_LEN, FrameDecoder, RawEnvelope, RawWireFrame, WireFrame,
    check_json_depth, decode_borrowed_raw_payload, decode_frame, decode_payload, decode_raw_frame,
    decode_raw_payload, decode_raw_wire_frame, decode_wire_frame, encode_borrowed_raw_frame,
    encode_frame, encode_raw_frame, encode_wire_frame, read_frame, read_raw_frame,
    read_raw_wire_frame, read_wire_frame, validate_frame_len, write_frame, write_raw_frame,
    write_wire_frame,
};
pub use contracts::{
    DEFAULT_CAMERA_FRAME_MAX_BYTES, MAX_CAMERA_FRAME_BYTES, MuxStageProjection,
    PRINT_CAMERA_SHM_REQUEST_BYTES, PRINT_STATUS_MAX_BYTES, PrintStatusAmsSlot,
    PrintStatusHmsAlert, PrintStatusProjection, shed_print_status_budget,
};
pub use error::{
    CtlError, ErrorCode, ErrorObject, ErrorReason, MAX_ERROR_REASON_BYTES, is_valid_approval_id,
};
pub use hash::{
    Sha256, blake3_hash, blake3_hex, bytes_to_lower_hex, crc32, rgb8_to_rgb565, sha256_hash,
    sha256_hex,
};
pub use host::{
    DaemonHost, DaemonSessionState, EventSubscribeSyncOutcome, HostEvent, HostRpcSlot, HostStep,
    PendingStreamOpen, ReactorFd, ReactorOptions, ReactorOutcome, ReactorStep, ResyncSnapshot,
    StateWatchSyncOutcome, StepAction, resolve_stream_fd_kind,
};
pub use hw_display::{
    AssetUploadParams, AudioPolicy, DEFAULT_HW_LEASE_TTL_MS, DisplayClientGate, DisplayGateState,
    DrawRequestParams, FALLBACK_LEASE_RENEW_MARGIN_MS, FALLBACK_LEASE_TTL_MS, FALLBACK_TIER,
    HW_LEASE_ERR_BACKOFF_MS, HW_LEASE_INFLIGHT_TIMEOUT_MS, HW_LEASE_RENEW_AFTER_MS,
    HwDisplayClient, HwDisplayIntent, LeaseAcquireParams, LeaseReleaseParams,
    compute_hw_asset_blake3,
};
pub use io_poll::{
    DirWatcher, EventReactor, FdPoller, FdPollerWaker, PollEvent, PollInterest, PollReady,
    SignalWake, SplitStream, WakePipe, WakePipeWaker, drain_wake_fd, wait_ready, wake_raw_fd,
};
pub use legacy_toml::{
    LEGACY_TOML_IMPORT_TAG, LegacyTomlParseResult, RejectedSecretKey, is_legacy_secret_key,
    parse_legacy_owo_toml,
};
pub use logging::{
    DEFAULT_MAX_FILE_MB, DEFAULT_MAX_ROTATED_FILES, LogContext, LogLevel, LoggerConfig,
    MAX_MAX_FILE_MB, MAX_MAX_ROTATED_FILES, MIN_MAX_FILE_MB, MIN_MAX_ROTATED_FILES, OwoLogger,
    REDACTED, contains_raw_secret, default_log_dir, default_log_dir_with, format_rfc3339_utc,
    parse_owo_log_env, redact_fields, redact_text, strip_ansi,
};
pub use metrics::{
    DEBUG_METRICS_ENABLED, MetricRollup, MetricSample, MetricSink, MetricSpan, MetricValue,
};
pub use model::{
    AbilitiesGet, AbilitiesGetParams, AbilitiesGetResult, AbilityManifest, ArtifactKind,
    ArtifactRef, AudioCmd, CaptureRequest, CaptureResult, ClientIdentity, CommandSpec,
    ComponentInfo, ComponentList, ComponentListParams, ComponentListResult, ComponentState,
    ConfigChanged, ConfigChangedParams, ConfigGet, ConfigGetParams, ConfigGetResult, ConfigSet,
    ConfigSetEntry, ConfigSetParams, ConfigSetResult, DrawCmd, EXTRA_BUILD_COMMIT_KEY, Envelope,
    EventEmit, EventEmitParams, EventLaggedParams, EventSpec, EventSubscribe, EventSubscribeParams,
    EventSubscribeResult, FEATURE_CALLER_IDENTITY, FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL,
    FEATURE_SCM_RIGHTS, FEATURE_STREAM_CREDIT, FleetHealthEntry, FleetHealthStatus, HealthGetParams, HealthGetResult,
    HealthReport, HealthReportParams, Hello, HelloParams, HelloResult, HelloSnapshot, HubDraining,
    HubDrainingParams, HubDrainingReason, HubHandoffMode, InjectBatchParams, InjectEvent,
    JournalPolicy, KernelTrust, LastError, LayoutRect, MAX_BUILD_COMMIT_LEN, MAX_CALL_STACK_DEPTH,
    MAX_CONNS_PER_SERVICE, MAX_CREDIT_WINDOW_BYTES, MAX_NOTIFICATION_HOP_COUNT, MAX_REDACT_ARGS,
    MAX_STATE_KEYS_PER_SERVICE, MAX_STREAM_OPEN_EXTRA_BYTES, MAX_STREAM_OPEN_EXTRA_KEY_LEN,
    MAX_STREAM_OPEN_EXTRA_KEYS, METHOD_STREAM_CLOSE, METHOD_STREAM_CREDIT,
    MIN_NEGOTIATED_FRAME_BYTES, MacroLayerSpec, MacroLayerTrigger, PeerRole,
    ProductAbilitiesRecord, RESERVED_HOST_ALL, RESERVED_HOST_LOCAL, Register, RegisterParams,
    RegisterResult, Reversibility, RiskTier, RpcCancel, RpcCancelParams, RpcCancelResult,
    ServiceCall, ServiceCallParams, ServiceHealthStatus, StateDelta, StateDeltaParams, StateEntry,
    StateGet, StateGetParams, StateGetResult, StatePublish, StatePublishParams, StateWatch,
    StateWatchParams, StateWatchResult, StreamCloseParams, StreamCreditParams, StreamOpen,
    StreamOpenNotify, StreamOpenParams, StreamOpenResult, SubsystemHealth, SummaryState,
    SurfaceSpec, ThemePreset, compiled_build_commit, enforce_call_deadline,
    event_topic_matches_service, is_canonical_noop_config_value, is_circuit_breaker_fault,
    is_reserved_host_id, is_reserved_owo_service_id, is_valid_artifact_id, is_valid_blake3_hex,
    is_valid_build_commit, is_valid_command_name, is_valid_config_file, is_valid_config_key,
    is_valid_event_topic, is_valid_feature_name, is_valid_host_id, is_valid_job_id,
    is_valid_method_name, is_valid_mime_type, is_valid_owo_prefixed_name, is_valid_remote_host_id,
    is_valid_service_id, is_valid_sha256_hex, is_valid_state_key, is_valid_surface_id,
    is_valid_third_party_service_id, is_valid_topic_pattern, validate_artifact_path,
    validate_call_stack, validate_host_id, validate_peering_notification,
    validate_product_write_scope, validate_secret_config_write,
    validate_service_namespace_registration, validate_service_quotas,
    validate_third_party_service_id,
};
pub use operate::{
    APPLIED_CONFIG_STATE_SUFFIX, APPROVALS_DIR_NAME, ApprovalRecord, ApprovalStatus,
    CallerIdentity, ConfigApplyTracker, DEFAULT_APPROVAL_TTL_MS, DEFAULT_IDEMPOTENCY_CAPACITY,
    DEFAULT_IDEMPOTENCY_TTL_MS, ForwardedServiceCall, IdempotencyAbortGuard, IdempotencyDecision,
    IdempotencyReservation, IdempotencyTable, MAX_CONFIG_APPLY_ERROR_BYTES,
    applied_config_state_key, approvals_dir_for_owo_home, approve_pending_record,
    canonical_args_digest, canonical_config_entries_binding, canonical_json_bytes,
    canonical_raw_args_digest, deny_pending_record, extract_config_changed_payload,
    generate_idempotency_key, mint_approval_id, read_approval_record, remove_approval_record,
    validate_idempotency_key, write_approval_record,
};
pub use owor::{
    MAX_OWOR_DIM, MAX_OWOR_FRAMEBUFFER_BYTES, OWOR_FORMAT_RGBA8, OWOR_HEADER_BYTES, OWOR_MAGIC,
    OWOR_VERSION, OworRgba8Frame, decode_owor_rgba8_frame, encode_owor_header,
    encode_owor_rgba8_frame,
};
pub use peer::{
    AuditToken, COMPILED_TEAM_ID, CallerOrigin, ENV_ALLOW_ADHOC_PEER_AUTH,
    ENV_ENFORCE_CODE_SIGNING, INVALID_AUDIT_TOKEN, LaunchdActivationOutcome, MAX_PID_ANCESTRY_HOPS,
    PeerAuthPolicy, PeerCodeSigningIdentity, ResolvedPeerAuth, VerifiedPeer,
    is_launchd_socket_activation_peer, is_pid_descendant_of, parent_pid, query_self_code_signing,
    resolve_current_build_peer_auth, resolve_peer_auth_for_build, validate_audit_token_fields,
    validate_launchd_activation_peer, validate_peer_code_signing, verify_client_peer_with_policy,
    verify_peer, verify_peer_with_policy,
};
pub use qos::{ThreadQos, set_current_thread_qos};
pub use reconnect::{
    BackoffConfig, DEFAULT_DRAIN_RECONNECT_MS, DaemonStepError, ProductDaemonRunner,
    ReconnectMachine, ReconnectState, RunnerExit, SessionExit, WAKE_JITTER_MAX_MS,
    WAKE_JITTER_MIN_MS, is_conflict_error, is_security_error, parse_hub_draining_reconnect_ms,
};
pub use server::{
    CtlServerSession, HelloHandshakeAccepted, HelloHandshakeOutcome, HelloHandshakeRejected,
    InflightTracker, ServerConfig, accept_hello_frame, negotiate_features, negotiate_hello,
};
#[cfg(any(test, feature = "sim"))]
pub use sim::SimClock;
pub use sqlite_fs::{
    DB_VERSIONS_FILENAME, O_NOFOLLOW, SQLITE_HEADER_MIN_LEN, SQLITE_MAGIC,
    SQLITE_USER_VERSION_OFFSET, TempPathGuard, append_suffix, check_not_symlink, copy_atomic_0600,
    ensure_dir_0700, ensure_external_dir, fsync_dir, harden_regular_file_0600,
    harden_regular_file_0600_if_exists, open_regular_nofollow, read_sqlite_header_user_version,
    refresh_lkg_from_db_file, remove_sqlite_sidecars, stage_and_commit_0600, unique_tmp_path,
    write_atomic_0600, write_atomic_0600_external,
};
pub use stream::{
    CBOR_RESERVED_BIT, FRAME_LEN_MASK, FrameHeaderKind, INBAND_FRAME_BIT, INBAND_STREAM_ID_LEN,
    InbandFrame, MAX_OPEN_STREAMS_PER_PEER, MAX_SHM_BYTES, SHM_HEADER_BYTES, ShmRegion,
    ShmSeqlockHeader, StreamFdKind, StreamTransport, decode_inband_frame, drain_stream_fd,
    encode_inband_frame, parse_wire_header, read_inband_frame, recv_stream_fd, send_stream_fd,
    set_fd_cloexec, verify_fd_kind, write_inband_frame,
};
pub use tcc_gate::{
    TccDrState, TccGateBlockReason, TccGateDecision, TccProtectedFolder, TccScopeGate,
    TccScopePermission, aggregate_scope_permission, is_permission_denied_io_error,
    is_permission_denied_message, normalize_lexical_path,
};
pub use transport::{
    CtlUnixListener, DEFAULT_LOCK_NAME, DEFAULT_SOCKET_NAME, ServiceInstanceLock, connect_verified,
    connect_verified_with_policy, darwin_user_temp_dir, ensure_socket_dir, resolve_socket_path,
    resolve_socket_path_with, resolve_socket_path_with_home, set_nosigpipe, validate_socket_path,
    verify_socket_dir, verify_socket_file,
};
pub use umask::UmaskGuard;
pub use version::{
    DEFAULT_UPGRADE_CMD, LEGACY_V1_VERSION_STR, ProtocolCompat, ProtocolTransport, ProtocolVersion,
    ProtocolVersionParseError, UnsupportedVersionData, classify_compat, is_valid_semver_or_legacy,
    negotiate,
};
