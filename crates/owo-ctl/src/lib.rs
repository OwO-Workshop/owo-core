//! Zero-async, handrolled `owo-ctl` v2 (SemVer 2.0.0) bidirectional control protocol and
//! hardened UDS client/server crate for OwO products and `owod`.

pub mod agent_profile;
pub mod artifacts;
pub mod helper;
pub mod session_presets;
pub mod client;
pub mod clock;
pub mod codec;
pub mod error;
pub mod io_poll;
pub mod legacy_toml;
pub mod logging;
pub mod metrics;
pub mod model;
pub mod peer;
pub mod reconnect;
pub mod server;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
pub mod stream;
pub mod transport;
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

pub use client::{CtlClient, PeerReverifyFn};
pub use clock::{Clock, UptimeClock};
pub use codec::{
    BorrowedRawEnvelope, FRAME_HEADER_LEN, FrameDecoder, RawEnvelope, RawWireFrame, WireFrame,
    check_json_depth, decode_borrowed_raw_payload, decode_frame, decode_payload, decode_raw_frame,
    decode_raw_payload, decode_raw_wire_frame, decode_wire_frame, encode_borrowed_raw_frame,
    encode_frame, encode_raw_frame, encode_wire_frame, read_frame, read_raw_frame,
    read_raw_wire_frame, read_wire_frame, validate_frame_len, write_frame, write_raw_frame,
    write_wire_frame,
};
pub use error::{CtlError, ErrorCode, ErrorObject, is_valid_approval_id};
pub use io_poll::{DirWatcher, PollInterest, PollReady, SplitStream, wait_ready};
pub use legacy_toml::{
    LEGACY_TOML_IMPORT_TAG, LegacyTomlParseResult, RejectedSecretKey, is_legacy_secret_key,
    parse_legacy_owo_toml,
};
pub use logging::{
    DEFAULT_MAX_FILE_MB, DEFAULT_MAX_ROTATED_FILES, LogContext, LogLevel, LoggerConfig,
    MAX_MAX_FILE_MB, MAX_MAX_ROTATED_FILES, MIN_MAX_FILE_MB, MIN_MAX_ROTATED_FILES, OwoLogger,
    REDACTED, default_log_dir, default_log_dir_with, format_rfc3339_utc, parse_owo_log_env,
    redact_fields, strip_ansi,
};
pub use metrics::{
    DEBUG_METRICS_ENABLED, MetricRollup, MetricSample, MetricSink, MetricSpan, MetricValue,
};
pub use model::{
    AbilitiesGet, AbilitiesGetParams, AbilitiesGetResult, AbilityManifest, ApprovalCancel,
    ApprovalCancelParams, ApprovalCancelResult, ApprovalState, ApprovalStatus,
    ApprovalStatusParams, ApprovalStatusResult, ArtifactKind, ArtifactRef, AsyncOp, AsyncOpState,
    AudioCmd, CAPABILITY_LIFECYCLE, CaptureRequest, CaptureResult, ClientIdentity, CommandInvoke,
    CommandInvokeParams, CommandInvokeResult, CommandSpec, ComponentActionParams,
    ComponentActionResult, ComponentInfo, ComponentList, ComponentListParams, ComponentListResult,
    ComponentRestartParams, ComponentStartParams, ComponentState, ComponentStopParams,
    ComponentUpdateRecord, ConfigChanged, ConfigChangedParams, ConfigGet, ConfigGetParams,
    ConfigGetResult, ConfigSet, ConfigSetEntry, ConfigSetParams, ConfigSetResult, ConfigValidate,
    ConfigValidateParams, ConfigValidateResult, ConfigValidationIssue, DrawCmd, Envelope,
    EventEmit, EventEmitParams, EventLaggedParams, EventSpec, EventSubscribe,
    EventSubscribeParams, EventSubscribeResult, FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL,
    FEATURE_SCM_RIGHTS, FEATURE_STREAM_CREDIT, FleetHealthEntry, FleetHealthStatus,
    HealthGetParams, HealthGetResult,
    HealthReport, HealthReportParams, Hello, HelloParams, HelloResult, HelloSnapshot, HubDraining,
    HubDrainingParams, HubDrainingReason, HubHandoffMode, InjectBatchParams, InjectEvent,
    JobCancel, JobCancelParams, JobCancelResult, JobProgress, JobProgressParams, JobState,
    JobStatus, JobStatusParams, JobStatusResult, LastError, LayoutRect, LifecycleCloseWindows,
    LifecycleCloseWindowsParams, LifecycleCloseWindowsResult, LifecycleQuit, LifecycleQuitParams,
    LifecycleQuitResult, MAX_CALL_STACK_DEPTH, MAX_CONNS_PER_SERVICE, MAX_CREDIT_WINDOW_BYTES,
    MAX_NOTIFICATION_HOP_COUNT, MAX_STATE_KEYS_PER_SERVICE, METHOD_STREAM_CLOSE,
    METHOD_STREAM_CREDIT, MIN_NEGOTIATED_FRAME_BYTES, MacroLayerSpec, MacroLayerTrigger,
    PeerRole, ProductAbilitiesRecord, RESERVED_HOST_ALL, RESERVED_HOST_LOCAL, ReadinessState,
    Register, RegisterParams, RegisterResult, ReplayCursor, Reversibility, RiskTier, RpcCancel,
    RpcCancelParams, RpcCancelResult, ServiceCall, ServiceCallParams, ServiceHealthStatus,
    StateDelta, StateDeltaParams, StateEntry, StateGet, StateGetParams, StateGetResult,
    StatePublish, StatePublishParams, StateWatch, StateWatchParams, StateWatchResult,
    StreamCloseParams, StreamCreditParams, StreamOpen, StreamOpenParams, StreamOpenResult,
    SubsystemHealth, SummaryState, SurfaceSpec, ThemePreset,
    ThemeSet, ThemeSetParams, ThemeSetResult, UiActiveSurface, UiActiveSurfaceParams,
    UiActiveSurfaceResult, UiClose, UiCloseParams, UiCloseResult, UiMode, UiOpen, UiOpenParams,
    UiOpenResult, UpdateApply, UpdateApplyOutcome, UpdateApplyParams, UpdateApplyResult,
    UpdateApplyServiceResult, UpdateChannel, UpdateCheck, UpdateCheckMode, UpdateCheckParams,
    UpdateCheckResult, UpdateDrain, UpdateDrainParams, UpdateDrainResult, UpdatePrepare,
    UpdatePrepareParams, UpdatePrepareResult, UpdateReadinessParams, UpdateServiceDiff,
    UpdateSource, UpdateStatus, UpdateStatusParams, UpdateStatusResult, enforce_call_deadline,
    event_topic_matches_service, is_async_op_worker_crashed, is_canonical_noop_config_value,
    is_circuit_breaker_fault, is_reserved_host_id, is_reserved_owo_service_id, is_valid_accent_hex,
    is_valid_artifact_id, is_valid_blake3_hex, is_valid_command_name, is_valid_config_file,
    is_valid_config_key, is_valid_event_topic, is_valid_feature_name, is_valid_host_id,
    is_valid_job_id, is_valid_job_progress_topic, is_valid_method_name, is_valid_mime_type,
    is_valid_owo_prefixed_name, is_valid_remote_host_id, is_valid_service_id, is_valid_sha256_hex,
    is_valid_state_key, is_valid_surface_id, is_valid_third_party_service_id,
    is_valid_topic_pattern, is_valid_update_plan_id, validate_artifact_path, validate_call_stack,
    validate_host_id, validate_peering_notification, validate_product_write_scope,
    validate_secret_config_write, validate_service_namespace_registration, validate_service_quotas,
    validate_third_party_service_id, verify_approval_peer_scope,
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
pub use reconnect::{
    BackoffConfig, ReconnectMachine, ReconnectState, WAKE_JITTER_MAX_MS, WAKE_JITTER_MIN_MS,
    is_security_error,
};
pub use server::{
    CtlServerSession, InflightTracker, ServerConfig, negotiate_features, negotiate_hello,
};
#[cfg(any(test, feature = "sim"))]
pub use sim::{
    CtlListener, CtlTransport, InMemoryListener, InMemoryTransport, PeerAuth, SimClock, SimPeerAuth,
};
pub use stream::{
    CBOR_RESERVED_BIT, FRAME_LEN_MASK, FrameHeaderKind, INBAND_FRAME_BIT, INBAND_STREAM_ID_LEN,
    InbandFrame, MAX_OPEN_STREAMS_PER_PEER, MAX_SHM_BYTES, SHM_HEADER_BYTES, ShmRegion,
    ShmSeqlockHeader, StreamFdKind, StreamTransport, decode_inband_frame, encode_inband_frame,
    parse_wire_header, read_inband_frame, recv_stream_fd, send_stream_fd, set_fd_cloexec,
    verify_fd_kind, write_inband_frame,
};
pub use transport::{
    CtlUnixListener, DEFAULT_LOCK_NAME, DEFAULT_SOCKET_NAME, connect_verified,
    connect_verified_with_policy, darwin_user_temp_dir, ensure_socket_dir, resolve_socket_path,
    resolve_socket_path_with, resolve_socket_path_with_home, set_nosigpipe, validate_socket_path,
    verify_socket_dir, verify_socket_file,
};
pub use version::{
    DEFAULT_UPGRADE_CMD, LEGACY_V1_VERSION_STR, ProtocolCompat, ProtocolTransport, ProtocolVersion,
    ProtocolVersionParseError, UnsupportedVersionData, classify_compat, is_valid_semver_or_legacy,
    negotiate,
};
