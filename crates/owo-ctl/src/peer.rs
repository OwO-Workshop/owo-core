//! Unified fail-closed kernel peer authentication (`getpeereid`, `LOCAL_PEERTOKEN`,
//! `Security.framework`, `LOCAL_PEERPID` PTY ancestry, and Linux `SO_PEERCRED` fallback).

use std::os::fd::RawFd;

use crate::error::CtlError;

/// Darwin `audit_token_t` (`unsigned int val[8]`, 32 bytes).
pub type AuditToken = [u32; 8];

/// Sentinel invalid Mach `audit_token_t` (`[u32::MAX; 8]`) that MUST always be rejected.
pub const INVALID_AUDIT_TOKEN: AuditToken = [u32::MAX; 8];

/// Maximum parent-PID walk depth for PTY-ancestry checks.
pub const MAX_PID_ANCESTRY_HOPS: usize = 64;

/// Index of effective UID inside Darwin `audit_token_t.val[8]`.
pub const AUDIT_TOKEN_EUID_INDEX: usize = 1;
/// Index of effective GID inside Darwin `audit_token_t.val[8]`.
pub const AUDIT_TOKEN_EGID_INDEX: usize = 2;
/// Index of PID inside Darwin `audit_token_t.val[8]`.
pub const AUDIT_TOKEN_PID_INDEX: usize = 5;
/// Index of `pidversion` inside Darwin `audit_token_t.val[8]`.
pub const AUDIT_TOKEN_PIDVERSION_INDEX: usize = 7;

/// Kernel-derived trust-boundary origin tag for a verified peer connection.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CallerOrigin {
    Product(String),
    HumanUi,
    LocalCli,
    AgentMcp,
    PtyDescendant,
}

/// Code-signing identity attributes inspected offline via macOS `Security.framework`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerCodeSigningIdentity {
    pub signing_identifier: Option<String>,
    pub team_identifier: Option<String>,
    pub is_adhoc: bool,
    pub is_valid: bool,
}

/// Verified kernel credentials bound to a connection for its entire lifetime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPeer {
    pub euid: u32,
    pub egid: u32,
    pub pid: i32,
    pub pidversion: i32,
    pub audit_token: AuditToken,
    pub code_signing: Option<PeerCodeSigningIdentity>,
    pub origin: CallerOrigin,
}

/// Policy knobs controlling optional `Security.framework` and PTY-ancestry checks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerAuthPolicy {
    /// When `true` on macOS, verifies the peer's code signature offline via `Security.framework`.
    pub verify_code_signing: bool,
    /// When set alongside `verify_code_signing`, requires an exact Developer ID Team ID match.
    pub required_team_id: Option<String>,
    /// Registered `OwO Mux` PIDs used to detect `CallerOrigin::PtyDescendant`.
    pub mux_pids: Vec<i32>,
    /// Opt-in hardening knob (defaults to `false`; enabled only when `deny_pty_descendants = true`
    /// in `~/.config/owo/mcp-policy.toml`). When `true`, fails closed with `PTY_ANCESTRY_DENIED`
    /// if the peer is a descendant of `mux_pids`.
    pub reject_pty_descendants: bool,
}

/// Validates that a raw 32-byte `audit_token_t` is neither all-zero nor `INVALID_AUDIT_TOKEN`
/// (`[u32::MAX; 8]`), and cross-checks its decoded `euid`, `egid`, and `pid`.
pub fn validate_audit_token_fields(
    audit_token: &AuditToken,
    expected_euid: u32,
    expected_egid: Option<u32>,
    expected_pid: Option<i32>,
) -> Result<(), CtlError> {
    if audit_token.iter().all(|&w| w == 0) {
        return Err(CtlError::PeerAuth(
            "rejected all-zero LOCAL_PEERTOKEN audit token".into(),
        ));
    }
    if *audit_token == INVALID_AUDIT_TOKEN {
        return Err(CtlError::PeerAuth(
            "rejected INVALID_AUDIT_TOKEN ([u32::MAX; 8])".into(),
        ));
    }
    let token_euid = audit_token[AUDIT_TOKEN_EUID_INDEX];
    if token_euid != expected_euid {
        return Err(CtlError::PeerUidMismatch {
            peer_uid: token_euid,
            expected_uid: expected_euid,
        });
    }
    if let Some(egid) = expected_egid {
        let token_egid = audit_token[AUDIT_TOKEN_EGID_INDEX];
        if token_egid != egid {
            return Err(CtlError::PeerAuth(format!(
                "LOCAL_PEERTOKEN egid {token_egid} does not match getpeereid egid {egid}"
            )));
        }
    }
    let token_pid = audit_token[AUDIT_TOKEN_PID_INDEX];
    if token_pid == 0 || token_pid > i32::MAX as u32 {
        return Err(CtlError::PeerAuth(format!(
            "LOCAL_PEERTOKEN contains invalid pid {token_pid}"
        )));
    }
    if let Some(pid) = expected_pid
        && (pid <= 0 || token_pid != pid as u32)
    {
        return Err(CtlError::PeerAuth(format!(
            "LOCAL_PEERTOKEN pid {token_pid} does not match LOCAL_PEERPID {pid}"
        )));
    }
    Ok(())
}

/// Evaluates fail-closed `Security.framework` code-signing policy against `self_identity`
/// and optional `required_team_id`.
pub fn validate_peer_code_signing(
    self_identity: &PeerCodeSigningIdentity,
    peer_identity: &PeerCodeSigningIdentity,
    required_team_id: Option<&str>,
) -> Result<(), CtlError> {
    if !self_identity.is_valid {
        return Err(CtlError::PeerAuth(
            "current process code signature is invalid".into(),
        ));
    }
    if !peer_identity.is_valid {
        return Err(CtlError::PeerAuth(
            "rejected peer with invalid or untrusted code signature".into(),
        ));
    }
    if peer_identity
        .signing_identifier
        .as_deref()
        .is_none_or(str::is_empty)
    {
        return Err(CtlError::PeerAuth(
            "rejected unsigned peer without kSecCodeInfoIdentifier".into(),
        ));
    }

    let expected_team = required_team_id.filter(|t| !t.is_empty()).or_else(|| {
        if !self_identity.is_adhoc {
            self_identity
                .team_identifier
                .as_deref()
                .filter(|t| !t.is_empty())
        } else {
            None
        }
    });

    if let Some(team) = expected_team {
        if peer_identity.is_adhoc {
            return Err(CtlError::PeerAuth(format!(
                "rejected ad-hoc peer against Developer ID build (expected team {team})"
            )));
        }
        let peer_team = peer_identity
            .team_identifier
            .as_deref()
            .filter(|t| !t.is_empty());
        if peer_team != Some(team) {
            return Err(CtlError::PeerAuth(format!(
                "rejected peer team identifier {peer_team:?} (expected {team})"
            )));
        }
    } else if !self_identity.is_adhoc {
        return Err(CtlError::PeerAuth(
            "current signed process lacks a Developer ID team identifier (fail-closed)".into(),
        ));
    }

    Ok(())
}

/// Compiled-in Developer ID Team ID (`OWO_TEAM_ID`), when set at build time.
pub const COMPILED_TEAM_ID: Option<&str> = option_env!("OWO_TEAM_ID");

/// Opt-in environment flag (`OWO_ALLOW_ADHOC_PEER_AUTH=1`) permitting ad-hoc local release testing
/// ONLY when neither `OWO_TEAM_ID` nor a Developer ID signature is present.
pub const ENV_ALLOW_ADHOC_PEER_AUTH: &str = "OWO_ALLOW_ADHOC_PEER_AUTH";

/// Opt-in environment flag (`OWO_ENFORCE_CODE_SIGNING=1`) enabling release-mode code-signing
/// enforcement in debug builds.
pub const ENV_ENFORCE_CODE_SIGNING: &str = "OWO_ENFORCE_CODE_SIGNING";

/// Resolved peer authentication settings shared between the UDS listener ([`PeerAuthPolicy`])
/// and `owod`'s [`crate::ServerConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPeerAuth {
    pub peer_policy: PeerAuthPolicy,
    pub enforce_team_id_for_owo: bool,
}

/// Inspects the current process's offline code-signing identity via macOS `Security.framework`
/// (`SecCodeCopySelf` + `SecCodeCheckValidity(kSecCSNoNetworkAccess)`).
pub fn query_self_code_signing() -> Result<PeerCodeSigningIdentity, CtlError> {
    #[cfg(target_os = "macos")]
    {
        macos::query_self_code_signing()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(CtlError::PeerAuth(
            "Security.framework code-signing inspection is only supported on macOS".into(),
        ))
    }
}

/// Pure, testable builder resolving listener [`PeerAuthPolicy`] and `enforce_team_id_for_owo`
/// for debug vs release builds, compiled `OWO_TEAM_ID`, and self code-signing identity.
pub fn resolve_peer_auth_for_build(
    is_release_build: bool,
    compiled_team_id: Option<&str>,
    self_identity: Option<&PeerCodeSigningIdentity>,
    force_enforce_in_debug: bool,
    allow_adhoc_override: bool,
) -> Result<ResolvedPeerAuth, CtlError> {
    if !is_release_build && !force_enforce_in_debug {
        return Ok(ResolvedPeerAuth {
            peer_policy: PeerAuthPolicy::default(),
            enforce_team_id_for_owo: false,
        });
    }

    let configured_team = compiled_team_id.map(str::trim).filter(|t| !t.is_empty());

    if let Some(team) = configured_team {
        if let Some(self_id) = self_identity {
            if !self_id.is_valid {
                return Err(CtlError::PeerAuth(
                    "current process code signature is invalid (fail-closed)".into(),
                ));
            }
            if !self_id.is_adhoc {
                let self_team = self_id
                    .team_identifier
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty());
                if self_team != Some(team) {
                    return Err(CtlError::PeerAuth(format!(
                        "current Developer ID team identifier {self_team:?} does not match compiled OWO_TEAM_ID '{team}' (fail-closed)"
                    )));
                }
            }
        }
        return Ok(ResolvedPeerAuth {
            peer_policy: PeerAuthPolicy {
                verify_code_signing: true,
                required_team_id: Some(team.to_owned()),
                ..PeerAuthPolicy::default()
            },
            enforce_team_id_for_owo: true,
        });
    }

    let Some(self_id) = self_identity else {
        return Err(CtlError::PeerAuth(
            "release build requires OWO_TEAM_ID or verified self code-signing identity (fail-closed)"
                .into(),
        ));
    };
    if !self_id.is_valid {
        return Err(CtlError::PeerAuth(
            "current process code signature is invalid (fail-closed)".into(),
        ));
    }
    if !self_id.is_adhoc {
        let Some(team) = self_id
            .team_identifier
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            return Err(CtlError::PeerAuth(
                "Developer ID release build lacks kSecCodeInfoTeamIdentifier (fail-closed)".into(),
            ));
        };
        return Ok(ResolvedPeerAuth {
            peer_policy: PeerAuthPolicy {
                verify_code_signing: true,
                required_team_id: Some(team.to_owned()),
                ..PeerAuthPolicy::default()
            },
            enforce_team_id_for_owo: true,
        });
    }

    // Explicit ad-hoc local-dev escape hatch applies ONLY when self is ad-hoc and OWO_TEAM_ID is unset.
    if allow_adhoc_override {
        return Ok(ResolvedPeerAuth {
            peer_policy: PeerAuthPolicy::default(),
            enforce_team_id_for_owo: false,
        });
    }
    Ok(ResolvedPeerAuth {
        peer_policy: PeerAuthPolicy {
            verify_code_signing: true,
            required_team_id: None,
            ..PeerAuthPolicy::default()
        },
        enforce_team_id_for_owo: true,
    })
}

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Resolves the active build's [`ResolvedPeerAuth`] policy using `cfg!(not(debug_assertions))`,
/// compiled `OWO_TEAM_ID`, and offline `SecCodeCopySelf` inspection on macOS.
pub fn resolve_current_build_peer_auth() -> Result<ResolvedPeerAuth, CtlError> {
    let is_release = cfg!(not(debug_assertions));
    let force_enforce = env_flag_enabled(ENV_ENFORCE_CODE_SIGNING);
    let allow_adhoc_override = env_flag_enabled(ENV_ALLOW_ADHOC_PEER_AUTH);
    if !is_release && !force_enforce {
        return Ok(ResolvedPeerAuth {
            peer_policy: PeerAuthPolicy::default(),
            enforce_team_id_for_owo: false,
        });
    }

    #[cfg(target_os = "macos")]
    let self_identity = Some(query_self_code_signing()?);
    #[cfg(not(target_os = "macos"))]
    let self_identity: Option<PeerCodeSigningIdentity> = {
        if COMPILED_TEAM_ID
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .is_none()
        {
            return Ok(ResolvedPeerAuth {
                peer_policy: PeerAuthPolicy::default(),
                enforce_team_id_for_owo: false,
            });
        }
        None
    };

    resolve_peer_auth_for_build(
        is_release,
        COMPILED_TEAM_ID,
        self_identity.as_ref(),
        force_enforce,
        allow_adhoc_override,
    )
}

/// Returns `true` iff `(peer_uid, peer_pid)` identifies macOS `launchd` (UID 0, PID 1)
/// owning a LaunchAgent `SockPathName` listening socket on behalf of the user's GUI domain.
#[must_use]
pub const fn is_launchd_socket_activation_peer(peer_uid: u32, peer_pid: i32) -> bool {
    peer_uid == 0 && peer_pid == 1
}

/// Classifies a peer-credential syscall error: transient peer disconnects (`ENOTCONN`,
/// `ECONNRESET`, `EPIPE`) return retryable [`CtlError::Io`] so [`crate::ReconnectMachine`] does
/// not permanently halt during daemon restarts; other errors fail closed as [`CtlError::PeerAuth`].
fn peer_syscall_error(context: &str, err: std::io::Error) -> CtlError {
    if matches!(
        err.raw_os_error(),
        Some(libc::ENOTCONN | libc::ECONNRESET | libc::EPIPE)
    ) {
        CtlError::io(context, err)
    } else {
        CtlError::PeerAuth(format!("{context} failed: {err}"))
    }
}

/// Verified outcome of a macOS `launchd` socket-activation peer policy check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchdActivationOutcome {
    /// Same-UID direct peer (no `launchd` handoff).
    DirectSameUid { verify_code_signing: bool },
    /// Cold `launchd` (`uid == 0, pid == 1`): accepted under both unsigned and signed policies
    /// (Apple's SIP-protected init process holds the pre-verified `0600` socket until `owod` accepts).
    ColdLaunchd,
    /// Warm handoff (`uid == 0, pid > 1`, `audit_token.euid == expected_uid`): caller enforces
    /// `Security.framework` code-signing iff `verify_code_signing` is `true`.
    WarmHandoff { verify_code_signing: bool },
}

/// Pure validation helper for a candidate macOS `launchd` socket-activation peer.
///
/// Permits `(peer_uid, peer_pid)` on the client side (`allow_launchd_activation == true`) in
/// two `launchd` socket-activation cases on a pre-verified user-owned `0600` socket:
/// - Cold `launchd` (`peer_uid == 0`, `peer_pid == 1`): allowed under both unsigned and signed
///   policies when `audit_token` proves `(euid = 0, egid = peer_gid, pid = 1)` (PID 1 is the
///   SIP-protected Apple init binary holding the socket before user-UID `owod` accepts).
/// - Warm `launchd` handoff (`peer_uid == 0`, `peer_pid > 1`): `getpeereid()` remains `0` from
///   `launchd`'s `listen()`, while `audit_token` proves `(euid = expected_uid, pid = peer_pid)`.
///   Callers still enforce `policy.verify_code_signing` against `audit_token` when enabled.
///
/// Server-side callers (`allow_launchd_activation == false`) ALWAYS fail closed with
/// [`CtlError::PeerUidMismatch`] whenever `peer_uid != expected_uid`.
pub fn validate_launchd_activation_peer(
    peer_uid: u32,
    peer_gid: u32,
    peer_pid: i32,
    expected_uid: u32,
    audit_token: &AuditToken,
    policy: &PeerAuthPolicy,
    allow_launchd_activation: bool,
) -> Result<LaunchdActivationOutcome, CtlError> {
    if peer_uid == expected_uid {
        validate_audit_token_fields(audit_token, expected_uid, Some(peer_gid), Some(peer_pid))?;
        return Ok(LaunchdActivationOutcome::DirectSameUid {
            verify_code_signing: policy.verify_code_signing,
        });
    }
    if allow_launchd_activation && peer_uid == 0 {
        if is_launchd_socket_activation_peer(peer_uid, peer_pid) {
            validate_audit_token_fields(audit_token, 0, Some(peer_gid), Some(peer_pid))?;
            return Ok(LaunchdActivationOutcome::ColdLaunchd);
        } else if peer_pid > 1 {
            validate_audit_token_fields(audit_token, expected_uid, None, Some(peer_pid))?;
            return Ok(LaunchdActivationOutcome::WarmHandoff {
                verify_code_signing: policy.verify_code_signing,
            });
        }
    }
    Err(CtlError::PeerUidMismatch {
        peer_uid,
        expected_uid,
    })
}

/// Verifies a connected `AF_UNIX` stream peer with default fail-closed kernel checks.
///
/// Server-side callers MUST always use this function or [`verify_peer_with_policy`]
/// (never allowing `peer_euid == 0`).
pub fn verify_peer(fd: RawFd) -> Result<VerifiedPeer, CtlError> {
    verify_peer_with_policy(fd, &PeerAuthPolicy::default())
}

/// Verifies a connected `AF_UNIX` stream peer with the given [`PeerAuthPolicy`].
///
/// Server-side callers MUST always use this function or [`verify_peer`]
/// (never allowing `peer_euid == 0`).
pub fn verify_peer_with_policy(
    fd: RawFd,
    policy: &PeerAuthPolicy,
) -> Result<VerifiedPeer, CtlError> {
    #[cfg(target_os = "macos")]
    {
        macos::verify_peer_macos(fd, policy)
    }
    #[cfg(target_os = "linux")]
    {
        linux::verify_peer_linux(fd, policy)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (fd, policy);
        Err(CtlError::PeerAuth(
            "unsupported platform for AF_UNIX peer authentication".into(),
        ))
    }
}

/// Client-side peer verification for a socket whose path was ALREADY verified via
/// [`crate::transport::verify_socket_file`] (`O_NOFOLLOW`/lstat non-symlink, `0700` user-owned
/// parent dir, `0600` user-owned `S_IFSOCK`).
///
/// On macOS, `launchd` (UID 0, PID 1) creates and `listen()`s on LaunchAgent `SockPathName`
/// sockets (`owod.sock`), so connecting clients observe `peer_euid == 0` from `getpeereid()`
/// both during cold activation (`LOCAL_PEERPID == 1`) and after warm handoff to the user-UID
/// daemon (`LOCAL_PEERPID > 1`, `LOCAL_PEERTOKEN` owned by `expected_uid`).
///
/// This helper permits `peer_euid == 0` ONLY when:
/// - Cold `launchd`: `LOCAL_PEERPID == 1` and `LOCAL_PEERTOKEN` matches
///   `(euid = 0, egid = peer_gid, pid = 1)` (under both unsigned and signed policies, because
///   `launchd` is the Apple platform init process holding the socket until `owod` accepts).
/// - Warm `launchd` handoff: `LOCAL_PEERPID > 1`, `LOCAL_PEERTOKEN` matches
///   `(euid = expected_uid, pid = LOCAL_PEERPID)`, and `policy.verify_code_signing` passes when
///   enabled.
pub fn verify_client_peer_with_policy(
    fd: RawFd,
    policy: &PeerAuthPolicy,
) -> Result<VerifiedPeer, CtlError> {
    match verify_peer_with_policy(fd, policy) {
        Ok(peer) => Ok(peer),
        #[cfg(target_os = "macos")]
        Err(CtlError::PeerUidMismatch {
            peer_uid: 0,
            expected_uid,
        }) => macos::verify_launchd_peer_macos(fd, expected_uid, policy),
        Err(err) => Err(err),
    }
}

/// Checks whether `child_pid` is a descendant of `ancestor_pid` (bounded to 64 hops).
pub fn is_pid_descendant_of(child_pid: i32, ancestor_pid: i32) -> Result<bool, CtlError> {
    if child_pid <= 0 || ancestor_pid <= 0 {
        return Ok(false);
    }
    if child_pid == ancestor_pid {
        return Ok(true);
    }
    let mut cur = child_pid;
    for _ in 0..MAX_PID_ANCESTRY_HOPS {
        let Some(ppid) = parent_pid(cur)? else {
            return Ok(false);
        };
        if ppid == ancestor_pid {
            return Ok(true);
        }
        if ppid <= 1 || ppid == cur {
            return Ok(false);
        }
        cur = ppid;
    }
    Ok(false)
}

/// Queries the parent PID of `pid`.
pub fn parent_pid(pid: i32) -> Result<Option<i32>, CtlError> {
    #[cfg(target_os = "macos")]
    {
        macos::parent_pid_macos(pid)
    }
    #[cfg(target_os = "linux")]
    {
        linux::parent_pid_linux(pid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        Ok(None)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::collections::HashMap;
    use std::ffi::{CStr, c_char, c_int, c_void};
    use std::os::fd::RawFd;
    use std::ptr;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use super::{
        AuditToken, CallerOrigin, INVALID_AUDIT_TOKEN, LaunchdActivationOutcome, PeerAuthPolicy,
        PeerCodeSigningIdentity, VerifiedPeer, is_pid_descendant_of, peer_syscall_error,
        validate_audit_token_fields, validate_launchd_activation_peer, validate_peer_code_signing,
    };
    use crate::error::CtlError;

    const LOCAL_PEERPID: c_int = 0x002;
    const LOCAL_PEERTOKEN: c_int = 0x006;

    const K_SEC_CS_DEFAULT_FLAGS: u32 = 0;
    const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;
    const K_SEC_CS_NO_NETWORK_ACCESS: u32 = 1 << 29;
    const K_SEC_CODE_SIGNATURE_ADHOC: u32 = 0x0002;
    const ERR_SEC_SUCCESS: i32 = 0;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const MAX_CF_STRING_BYTES: usize = 1024;
    const MAX_CACHE_ENTRIES: usize = 64;
    const CACHE_TTL: Duration = Duration::from_secs(30);

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BsmAuditToken {
        val: [u32; 8],
    }

    #[repr(C)]
    struct CfDictionaryCallBacksOpaque {
        _private: [u8; 0],
    }

    #[link(name = "bsm")]
    unsafe extern "C" {
        fn audit_token_to_euid(atoken: BsmAuditToken) -> libc::uid_t;
        fn audit_token_to_egid(atoken: BsmAuditToken) -> libc::gid_t;
        fn audit_token_to_pid(atoken: BsmAuditToken) -> libc::pid_t;
        fn audit_token_to_pidversion(atoken: BsmAuditToken) -> c_int;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeDictionaryKeyCallBacks: CfDictionaryCallBacksOpaque;
        static kCFTypeDictionaryValueCallBacks: CfDictionaryCallBacksOpaque;

        fn CFRelease(cf: *const c_void);
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFDataCreate(allocator: *const c_void, bytes: *const u8, length: isize)
        -> *const c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const CfDictionaryCallBacksOpaque,
            value_callbacks: *const CfDictionaryCallBacksOpaque,
        ) -> *const c_void;
        fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFStringGetTypeID() -> usize;
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFNumberGetTypeID() -> usize;
        fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecGuestAttributeAudit: *const c_void;
        static kSecCodeInfoIdentifier: *const c_void;
        static kSecCodeInfoTeamIdentifier: *const c_void;
        static kSecCodeInfoFlags: *const c_void;

        fn SecCodeCopySelf(flags: u32, self_code: *mut *const c_void) -> i32;
        fn SecCodeCopyGuestWithAttributes(
            host: *const c_void,
            attributes: *const c_void,
            flags: u32,
            guest: *mut *const c_void,
        ) -> i32;
        fn SecCodeCheckValidity(
            code: *const c_void,
            flags: u32,
            requirement: *const c_void,
        ) -> i32;
        fn SecCodeCopyStaticCode(
            code: *const c_void,
            flags: u32,
            static_code: *mut *const c_void,
        ) -> i32;
        fn SecCodeCopySigningInformation(
            code: *const c_void,
            flags: u32,
            information: *mut *const c_void,
        ) -> i32;
    }

    struct OwnedCfRef(*const c_void);

    impl OwnedCfRef {
        fn new(ptr: *const c_void) -> Option<Self> {
            if ptr.is_null() { None } else { Some(Self(ptr)) }
        }

        fn as_ptr(&self) -> *const c_void {
            self.0
        }
    }

    impl Drop for OwnedCfRef {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an owned non-null CF/Security reference.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn signing_cache() -> &'static Mutex<HashMap<AuditToken, (Instant, PeerCodeSigningIdentity)>> {
        static CACHE: OnceLock<Mutex<HashMap<AuditToken, (Instant, PeerCodeSigningIdentity)>>> =
            OnceLock::new();
        CACHE.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn cf_dict_string(dict: *const c_void, key: *const c_void) -> Option<String> {
        // SAFETY: `dict` is a valid CFDictionaryRef and `key` is a static CFStringRef.
        let val = unsafe { CFDictionaryGetValue(dict, key) };
        if val.is_null() {
            return None;
        }
        // SAFETY: `val` is a valid CFTypeRef.
        if unsafe { CFGetTypeID(val) != CFStringGetTypeID() } {
            return None;
        }
        let mut buf = [0u8; MAX_CF_STRING_BYTES];
        // SAFETY: `buf` is writable for `MAX_CF_STRING_BYTES` bytes.
        let ok = unsafe {
            CFStringGetCString(
                val,
                buf.as_mut_ptr().cast::<c_char>(),
                MAX_CF_STRING_BYTES as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        let cstr = CStr::from_bytes_until_nul(&buf).ok()?;
        Some(cstr.to_string_lossy().into_owned())
    }

    fn cf_dict_u32(dict: *const c_void, key: *const c_void) -> Option<u32> {
        // SAFETY: `dict` is a valid CFDictionaryRef and `key` is a static CFStringRef.
        let val = unsafe { CFDictionaryGetValue(dict, key) };
        if val.is_null() {
            return None;
        }
        // SAFETY: `val` is a valid CFTypeRef.
        if unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
            return None;
        }
        let mut num: i64 = 0;
        // SAFETY: `num` is a valid writable `i64` matching `K_CF_NUMBER_SINT64_TYPE`.
        let ok = unsafe {
            CFNumberGetValue(
                val,
                K_CF_NUMBER_SINT64_TYPE,
                (&mut num as *mut i64).cast::<c_void>(),
            )
        };
        if ok == 0 {
            return None;
        }
        u32::try_from(num).ok()
    }

    fn inspect_sec_code(code: *const c_void) -> Result<PeerCodeSigningIdentity, CtlError> {
        // SAFETY: `code` is a valid SecCodeRef; offline check via `K_SEC_CS_NO_NETWORK_ACCESS`.
        let valid_status = unsafe { SecCodeCheckValidity(code, K_SEC_CS_NO_NETWORK_ACCESS, ptr::null()) };
        let is_valid = valid_status == ERR_SEC_SUCCESS;

        let mut static_raw: *const c_void = ptr::null();
        // SAFETY: `static_raw` receives a retained SecStaticCodeRef on success.
        let static_status = unsafe { SecCodeCopyStaticCode(code, K_SEC_CS_DEFAULT_FLAGS, &mut static_raw) };
        if static_status != ERR_SEC_SUCCESS {
            return Err(CtlError::PeerAuth(format!(
                "SecCodeCopyStaticCode failed with OSStatus {static_status}"
            )));
        }
        let static_code = OwnedCfRef::new(static_raw).ok_or_else(|| {
            CtlError::PeerAuth("SecCodeCopyStaticCode returned null reference".into())
        })?;

        let mut info_raw: *const c_void = ptr::null();
        // SAFETY: `info_raw` receives a retained CFDictionaryRef on success.
        let info_status = unsafe {
            SecCodeCopySigningInformation(
                static_code.as_ptr(),
                K_SEC_CS_SIGNING_INFORMATION,
                &mut info_raw,
            )
        };
        if info_status != ERR_SEC_SUCCESS {
            return Err(CtlError::PeerAuth(format!(
                "SecCodeCopySigningInformation failed with OSStatus {info_status}"
            )));
        }
        let info = OwnedCfRef::new(info_raw).ok_or_else(|| {
            CtlError::PeerAuth("SecCodeCopySigningInformation returned null dictionary".into())
        })?;

        // SAFETY: `kSecCodeInfo*` are valid static CFStringRef symbols from Security.framework.
        let signing_identifier = unsafe { cf_dict_string(info.as_ptr(), kSecCodeInfoIdentifier) };
        let team_identifier = unsafe { cf_dict_string(info.as_ptr(), kSecCodeInfoTeamIdentifier) };
        let flags = unsafe { cf_dict_u32(info.as_ptr(), kSecCodeInfoFlags) }.unwrap_or(0);
        let is_adhoc = (flags & K_SEC_CODE_SIGNATURE_ADHOC) != 0;

        Ok(PeerCodeSigningIdentity {
            signing_identifier,
            team_identifier,
            is_adhoc,
            is_valid,
        })
    }

    pub(super) fn query_self_code_signing() -> Result<PeerCodeSigningIdentity, CtlError> {
        let mut self_raw: *const c_void = ptr::null();
        // SAFETY: `self_raw` receives a retained SecCodeRef on success.
        let status = unsafe { SecCodeCopySelf(K_SEC_CS_DEFAULT_FLAGS, &mut self_raw) };
        if status != ERR_SEC_SUCCESS {
            return Err(CtlError::PeerAuth(format!(
                "SecCodeCopySelf failed with OSStatus {status}"
            )));
        }
        let self_code = OwnedCfRef::new(self_raw)
            .ok_or_else(|| CtlError::PeerAuth("SecCodeCopySelf returned null reference".into()))?;
        inspect_sec_code(self_code.as_ptr())
    }

    fn query_peer_code_signing(token: AuditToken) -> Result<PeerCodeSigningIdentity, CtlError> {
        let now = Instant::now();
        if let Ok(mut cache) = signing_cache().lock() {
            if let Some((ts, cached)) = cache.get(&token)
                && now.saturating_duration_since(*ts) <= CACHE_TTL
            {
                return Ok(cached.clone());
            }
            cache.retain(|_, (ts, _)| now.saturating_duration_since(*ts) <= CACHE_TTL);
        }

        let raw_bytes: [u8; 32] = {
            let mut out = [0u8; 32];
            for (idx, word) in token.iter().enumerate() {
                out[idx * 4..(idx + 1) * 4].copy_from_slice(&word.to_ne_bytes());
            }
            out
        };

        // SAFETY: `raw_bytes` is a 32-byte `audit_token_t` buffer.
        let cf_data = OwnedCfRef::new(unsafe {
            CFDataCreate(ptr::null(), raw_bytes.as_ptr(), raw_bytes.len() as isize)
        })
        .ok_or_else(|| CtlError::PeerAuth("CFDataCreate failed for audit_token".into()))?;

        // SAFETY: `kSecGuestAttributeAudit` is a valid static CFStringRef.
        let key_ptr = unsafe { kSecGuestAttributeAudit };
        let val_ptr = cf_data.as_ptr();
        let keys = [key_ptr];
        let values = [val_ptr];
        // SAFETY: `keys` and `values` each contain 1 valid CFTypeRef pointer.
        let attrs = OwnedCfRef::new(unsafe {
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        })
        .ok_or_else(|| CtlError::PeerAuth("CFDictionaryCreate failed for audit_token".into()))?;

        let mut guest_raw: *const c_void = ptr::null();
        // SAFETY: `attrs` is a valid CFDictionaryRef containing `kSecGuestAttributeAudit`.
        let status = unsafe {
            SecCodeCopyGuestWithAttributes(
                ptr::null(),
                attrs.as_ptr(),
                K_SEC_CS_DEFAULT_FLAGS,
                &mut guest_raw,
            )
        };
        if status != ERR_SEC_SUCCESS {
            return Err(CtlError::PeerAuth(format!(
                "SecCodeCopyGuestWithAttributes failed with OSStatus {status}"
            )));
        }
        let guest = OwnedCfRef::new(guest_raw).ok_or_else(|| {
            CtlError::PeerAuth("SecCodeCopyGuestWithAttributes returned null reference".into())
        })?;
        let identity = inspect_sec_code(guest.as_ptr())?;

        if let Ok(mut cache) = signing_cache().lock() {
            if cache.len() >= MAX_CACHE_ENTRIES {
                cache.clear();
            }
            cache.insert(token, (now, identity.clone()));
        }

        Ok(identity)
    }

    pub(super) fn verify_peer_macos(
        fd: RawFd,
        policy: &PeerAuthPolicy,
    ) -> Result<VerifiedPeer, CtlError> {
        let mut peer_uid: libc::uid_t = 0;
        let mut peer_gid: libc::gid_t = 0;
        // SAFETY: `peer_uid` and `peer_gid` are valid stack pointers for `getpeereid`.
        let rc = unsafe { libc::getpeereid(fd, &mut peer_uid, &mut peer_gid) };
        if rc != 0 {
            return Err(peer_syscall_error(
                "getpeereid()",
                std::io::Error::last_os_error(),
            ));
        }

        // SAFETY: `geteuid()` is thread-safe and infallible.
        let expected_uid = unsafe { libc::geteuid() };
        if peer_uid != expected_uid {
            return Err(CtlError::PeerUidMismatch {
                peer_uid,
                expected_uid,
            });
        }

        let mut pid_val: libc::pid_t = 0;
        let mut pid_len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: `pid_val` and `pid_len` match `sizeof(pid_t)`.
        let pid_rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                LOCAL_PEERPID,
                (&mut pid_val as *mut libc::pid_t).cast::<c_void>(),
                &mut pid_len,
            )
        };
        if pid_rc != 0 {
            return Err(peer_syscall_error(
                "LOCAL_PEERPID",
                std::io::Error::last_os_error(),
            ));
        }
        if pid_len as usize != std::mem::size_of::<libc::pid_t>() || pid_val <= 0 {
            return Err(CtlError::PeerAuth(format!(
                "LOCAL_PEERPID returned invalid pid {pid_val}"
            )));
        }

        let mut token_val: AuditToken = [0u32; 8];
        let mut token_len = std::mem::size_of::<AuditToken>() as libc::socklen_t;
        // SAFETY: `token_val` matches Darwin `audit_token_t` (`unsigned int val[8]`, 32 bytes).
        let token_rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                LOCAL_PEERTOKEN,
                token_val.as_mut_ptr().cast::<c_void>(),
                &mut token_len,
            )
        };
        if token_rc != 0 {
            return Err(peer_syscall_error(
                "mandatory LOCAL_PEERTOKEN",
                std::io::Error::last_os_error(),
            ));
        }
        if token_len as usize != std::mem::size_of::<AuditToken>() {
            return Err(CtlError::PeerAuth(format!(
                "mandatory LOCAL_PEERTOKEN returned unexpected length {token_len}"
            )));
        }
        if token_val == INVALID_AUDIT_TOKEN {
            return Err(CtlError::PeerAuth(
                "rejected INVALID_AUDIT_TOKEN from LOCAL_PEERTOKEN".into(),
            ));
        }

        let bsm = BsmAuditToken { val: token_val };
        // SAFETY: `bsm` is a valid 32-byte `audit_token_t` value.
        let bsm_euid = unsafe { audit_token_to_euid(bsm) };
        let bsm_egid = unsafe { audit_token_to_egid(bsm) };
        let bsm_pid = unsafe { audit_token_to_pid(bsm) };
        let bsm_pidversion = unsafe { audit_token_to_pidversion(bsm) };

        if bsm_euid != peer_uid {
            return Err(CtlError::PeerUidMismatch {
                peer_uid: bsm_euid,
                expected_uid: peer_uid,
            });
        }
        if bsm_egid != peer_gid {
            return Err(CtlError::PeerAuth(format!(
                "libbsm egid {bsm_egid} != getpeereid egid {peer_gid}"
            )));
        }
        if bsm_pid != pid_val {
            return Err(CtlError::PeerAuth(format!(
                "libbsm pid {bsm_pid} != LOCAL_PEERPID {pid_val}"
            )));
        }
        validate_audit_token_fields(&token_val, expected_uid, Some(peer_gid), Some(pid_val))?;

        let code_signing = if policy.verify_code_signing {
            let self_id = query_self_code_signing()?;
            let peer_id = query_peer_code_signing(token_val)?;
            validate_peer_code_signing(&self_id, &peer_id, policy.required_team_id.as_deref())?;
            Some(peer_id)
        } else {
            None
        };

        let mut is_pty_descendant = false;
        for &mux_pid in &policy.mux_pids {
            if is_pid_descendant_of(pid_val, mux_pid)? {
                is_pty_descendant = true;
                break;
            }
        }
        if is_pty_descendant && policy.reject_pty_descendants {
            return Err(CtlError::PtyAncestryDenied(format!(
                "peer pid {pid_val} is a PTY descendant of a registered OwO Mux process"
            )));
        }

        let origin = if is_pty_descendant {
            CallerOrigin::PtyDescendant
        } else {
            CallerOrigin::LocalCli
        };

        Ok(VerifiedPeer {
            euid: peer_uid,
            egid: peer_gid,
            pid: pid_val,
            pidversion: bsm_pidversion,
            audit_token: token_val,
            code_signing,
            origin,
        })
    }

    /// macOS-only client-side verification for cold (`pid == 1`) and warm (`pid > 1`)
    /// `launchd` socket-activated listeners.
    pub(super) fn verify_launchd_peer_macos(
        fd: RawFd,
        expected_uid: u32,
        policy: &PeerAuthPolicy,
    ) -> Result<VerifiedPeer, CtlError> {
        let mut peer_uid: libc::uid_t = 0;
        let mut peer_gid: libc::gid_t = 0;
        // SAFETY: `peer_uid` and `peer_gid` are valid stack pointers for `getpeereid`.
        if unsafe { libc::getpeereid(fd, &mut peer_uid, &mut peer_gid) } != 0 {
            return Err(peer_syscall_error(
                "getpeereid()",
                std::io::Error::last_os_error(),
            ));
        }
        if peer_uid != 0 {
            return Err(CtlError::PeerUidMismatch {
                peer_uid,
                expected_uid,
            });
        }

        let mut pid_val: libc::pid_t = 0;
        let mut pid_len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: `pid_val` and `pid_len` match `sizeof(pid_t)`.
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                LOCAL_PEERPID,
                (&mut pid_val as *mut libc::pid_t).cast::<c_void>(),
                &mut pid_len,
            )
        } != 0
        {
            return Err(peer_syscall_error(
                "LOCAL_PEERPID",
                std::io::Error::last_os_error(),
            ));
        }
        if pid_len as usize != std::mem::size_of::<libc::pid_t>() || pid_val <= 0 {
            return Err(CtlError::PeerAuth(format!(
                "LOCAL_PEERPID returned invalid pid {pid_val}"
            )));
        }

        let mut token_val: AuditToken = [0u32; 8];
        let mut token_len = std::mem::size_of::<AuditToken>() as libc::socklen_t;
        // SAFETY: `token_val` matches Darwin `audit_token_t` (`unsigned int val[8]`, 32 bytes).
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                LOCAL_PEERTOKEN,
                token_val.as_mut_ptr().cast::<c_void>(),
                &mut token_len,
            )
        } != 0
        {
            return Err(peer_syscall_error(
                "mandatory LOCAL_PEERTOKEN",
                std::io::Error::last_os_error(),
            ));
        }
        if token_len as usize != std::mem::size_of::<AuditToken>() {
            return Err(CtlError::PeerAuth(format!(
                "mandatory LOCAL_PEERTOKEN returned unexpected length {token_len}"
            )));
        }
        if token_val.iter().all(|&w| w == 0) {
            return Err(CtlError::PeerAuth(
                "rejected all-zero LOCAL_PEERTOKEN audit token".into(),
            ));
        }
        if token_val == INVALID_AUDIT_TOKEN {
            return Err(CtlError::PeerAuth(
                "rejected INVALID_AUDIT_TOKEN from LOCAL_PEERTOKEN".into(),
            ));
        }

        let bsm = BsmAuditToken { val: token_val };
        // SAFETY: `bsm` is a valid 32-byte `audit_token_t` value.
        let bsm_euid = unsafe { audit_token_to_euid(bsm) };
        let bsm_egid = unsafe { audit_token_to_egid(bsm) };
        let bsm_pid = unsafe { audit_token_to_pid(bsm) };
        let bsm_pidversion = unsafe { audit_token_to_pidversion(bsm) };

        if bsm_pid != pid_val {
            return Err(CtlError::PeerAuth(format!(
                "libbsm pid {bsm_pid} != LOCAL_PEERPID {pid_val}"
            )));
        }

        match validate_launchd_activation_peer(
            peer_uid,
            peer_gid,
            pid_val,
            expected_uid,
            &token_val,
            policy,
            true,
        )? {
            LaunchdActivationOutcome::ColdLaunchd => {
                if bsm_euid != peer_uid {
                    return Err(CtlError::PeerUidMismatch {
                        peer_uid: bsm_euid,
                        expected_uid: peer_uid,
                    });
                }
                if bsm_egid != peer_gid {
                    return Err(CtlError::PeerAuth(format!(
                        "libbsm egid {bsm_egid} != getpeereid egid {peer_gid}"
                    )));
                }
                Ok(VerifiedPeer {
                    euid: peer_uid,
                    egid: peer_gid,
                    pid: pid_val,
                    pidversion: bsm_pidversion,
                    audit_token: token_val,
                    code_signing: None,
                    origin: CallerOrigin::LocalCli,
                })
            }
            LaunchdActivationOutcome::WarmHandoff {
                verify_code_signing,
            } => {
                if bsm_euid != expected_uid {
                    return Err(CtlError::PeerUidMismatch {
                        peer_uid: bsm_euid,
                        expected_uid,
                    });
                }
                let code_signing = if verify_code_signing {
                    let self_id = query_self_code_signing()?;
                    let peer_id = query_peer_code_signing(token_val)?;
                    validate_peer_code_signing(
                        &self_id,
                        &peer_id,
                        policy.required_team_id.as_deref(),
                    )?;
                    Some(peer_id)
                } else {
                    None
                };

                Ok(VerifiedPeer {
                    euid: expected_uid,
                    egid: bsm_egid,
                    pid: pid_val,
                    pidversion: bsm_pidversion,
                    audit_token: token_val,
                    code_signing,
                    origin: CallerOrigin::LocalCli,
                })
            }
            LaunchdActivationOutcome::DirectSameUid { .. } => Err(CtlError::PeerUidMismatch {
                peer_uid,
                expected_uid,
            }),
        }
    }

    pub(super) fn parent_pid_macos(pid: i32) -> Result<Option<i32>, CtlError> {
        if pid <= 0 {
            return Ok(None);
        }
        // SAFETY: `libc::proc_bsdinfo` is a C POD struct where all-zeros is valid.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let buf_size = std::mem::size_of::<libc::proc_bsdinfo>() as c_int;
        // SAFETY: `info` points to `buf_size` writable bytes for `PROC_PIDTBSDINFO`.
        let ret = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast::<c_void>(),
                buf_size,
            )
        };
        if ret <= 0 {
            return Ok(None);
        }
        Ok(Some(info.pbi_ppid as i32))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::c_void;
    use std::os::fd::RawFd;

    use super::{
        AuditToken, CallerOrigin, PeerAuthPolicy, VerifiedPeer, is_pid_descendant_of,
        peer_syscall_error, validate_audit_token_fields,
    };
    use crate::error::CtlError;

    pub(super) fn verify_peer_linux(
        fd: RawFd,
        policy: &PeerAuthPolicy,
    ) -> Result<VerifiedPeer, CtlError> {
        // SAFETY: `libc::ucred` is a plain C POD struct where all-zeros is valid.
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `cred` and `len` match `sizeof(struct ucred)` for `SO_PEERCRED`.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast::<c_void>(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(peer_syscall_error(
                "SO_PEERCRED",
                std::io::Error::last_os_error(),
            ));
        }
        if len as usize != std::mem::size_of::<libc::ucred>() {
            return Err(CtlError::PeerAuth(format!(
                "SO_PEERCRED returned unexpected length {len}"
            )));
        }

        // SAFETY: `geteuid()` is thread-safe and infallible.
        let expected_uid = unsafe { libc::geteuid() };
        if cred.uid != expected_uid {
            return Err(CtlError::PeerUidMismatch {
                peer_uid: cred.uid,
                expected_uid,
            });
        }
        if cred.pid <= 0 {
            return Err(CtlError::PeerAuth(format!(
                "SO_PEERCRED returned invalid pid {}",
                cred.pid
            )));
        }

        let audit_token: AuditToken = [
            cred.uid,
            cred.uid,
            cred.gid,
            cred.uid,
            cred.gid,
            cred.pid as u32,
            0,
            1,
        ];
        validate_audit_token_fields(&audit_token, expected_uid, Some(cred.gid), Some(cred.pid))?;

        let mut is_pty_descendant = false;
        for &mux_pid in &policy.mux_pids {
            if is_pid_descendant_of(cred.pid, mux_pid)? {
                is_pty_descendant = true;
                break;
            }
        }
        if is_pty_descendant && policy.reject_pty_descendants {
            return Err(CtlError::PtyAncestryDenied(format!(
                "peer pid {} is a PTY descendant of a registered OwO Mux process",
                cred.pid
            )));
        }

        let origin = if is_pty_descendant {
            CallerOrigin::PtyDescendant
        } else {
            CallerOrigin::LocalCli
        };

        Ok(VerifiedPeer {
            euid: cred.uid,
            egid: cred.gid,
            pid: cred.pid,
            pidversion: 1,
            audit_token,
            code_signing: None,
            origin,
        })
    }

    pub(super) fn parent_pid_linux(pid: i32) -> Result<Option<i32>, CtlError> {
        if pid <= 0 {
            return Ok(None);
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return Ok(None);
        };
        let Some(rparen) = stat.rfind(')') else {
            return Ok(None);
        };
        let rest = stat.get(rparen + 2..).unwrap_or("");
        let mut fields = rest.split_whitespace();
        let _state = fields.next();
        let Some(ppid_str) = fields.next() else {
            return Ok(None);
        };
        Ok(ppid_str.parse::<i32>().ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_audit_token(euid: u32, egid: u32, pid: i32) -> AuditToken {
        [euid, euid, egid, euid, egid, pid as u32, 0, 1]
    }

    #[test]
    fn launchd_socket_activation_peer_matches_only_uid_0_pid_1() {
        assert!(is_launchd_socket_activation_peer(0, 1));
        assert!(!is_launchd_socket_activation_peer(0, 2));
        assert!(!is_launchd_socket_activation_peer(0, 0));
        assert!(!is_launchd_socket_activation_peer(0, -1));
        assert!(!is_launchd_socket_activation_peer(501, 1));
        assert!(!is_launchd_socket_activation_peer(501, 501));
    }

    #[test]
    fn client_side_accepts_launchd_uid_0_pid_1_with_valid_token() -> Result<(), CtlError> {
        let policy = PeerAuthPolicy::default();
        let token = make_audit_token(0, 0, 1);
        validate_launchd_activation_peer(0, 0, 1, 501, &token, &policy, true)?;
        Ok(())
    }

    #[test]
    fn client_side_rejects_non_launchd_root_pid_not_1() {
        let policy = PeerAuthPolicy::default();
        for pid in [2, 42, 0, -1] {
            let token = make_audit_token(0, 0, pid.max(1));
            let err = validate_launchd_activation_peer(0, 0, pid, 501, &token, &policy, true);
            assert!(
                matches!(
                    err,
                    Err(CtlError::PeerUidMismatch {
                        peer_uid: 0,
                        expected_uid: 501,
                    })
                ),
                "expected PeerUidMismatch for (euid=0, pid={pid}), got {err:?}"
            );
        }
    }

    #[test]
    fn client_side_accepts_cold_launchd_under_signed_policies() -> Result<(), CtlError> {
        let signed_no_team = PeerAuthPolicy {
            verify_code_signing: true,
            ..PeerAuthPolicy::default()
        };
        let signed_with_team = PeerAuthPolicy {
            verify_code_signing: true,
            required_team_id: Some("TEAM123456".into()),
            ..PeerAuthPolicy::default()
        };
        let token = make_audit_token(0, 0, 1);
        assert_eq!(
            validate_launchd_activation_peer(0, 0, 1, 501, &token, &signed_no_team, true)?,
            LaunchdActivationOutcome::ColdLaunchd
        );
        assert_eq!(
            validate_launchd_activation_peer(0, 0, 1, 501, &token, &signed_with_team, true)?,
            LaunchdActivationOutcome::ColdLaunchd
        );
        Ok(())
    }

    #[test]
    fn client_side_rejects_cold_launchd_bad_token_and_non_launchd_root_under_signed_policy() {
        let signed_policy = PeerAuthPolicy {
            verify_code_signing: true,
            required_team_id: Some("TEAM123456".into()),
            ..PeerAuthPolicy::default()
        };
        assert!(matches!(
            validate_launchd_activation_peer(0, 0, 1, 501, &[0u32; 8], &signed_policy, true),
            Err(CtlError::PeerAuth(_))
        ));
        assert!(matches!(
            validate_launchd_activation_peer(
                0,
                0,
                1,
                501,
                &INVALID_AUDIT_TOKEN,
                &signed_policy,
                true,
            ),
            Err(CtlError::PeerAuth(_))
        ));
        let wrong_gid = make_audit_token(0, 20, 1);
        assert!(matches!(
            validate_launchd_activation_peer(0, 0, 1, 501, &wrong_gid, &signed_policy, true),
            Err(CtlError::PeerAuth(_))
        ));
        let non_launchd_root = make_audit_token(0, 0, 42);
        let err = validate_launchd_activation_peer(
            0,
            0,
            42,
            501,
            &non_launchd_root,
            &signed_policy,
            true,
        );
        assert!(matches!(
            err,
            Err(CtlError::PeerUidMismatch {
                peer_uid: 0,
                expected_uid: 501,
            })
        ));
    }

    #[test]
    fn server_side_always_rejects_cold_launchd_under_signed_policy() {
        let signed_policy = PeerAuthPolicy {
            verify_code_signing: true,
            required_team_id: Some("TEAM123456".into()),
            ..PeerAuthPolicy::default()
        };
        let token = make_audit_token(0, 0, 1);
        let err = validate_launchd_activation_peer(0, 0, 1, 501, &token, &signed_policy, false);
        assert!(matches!(
            err,
            Err(CtlError::PeerUidMismatch {
                peer_uid: 0,
                expected_uid: 501,
            })
        ));
    }

    #[test]
    fn peer_syscall_error_classifies_transient_disconnects_as_io() {
        for errno in [libc::ENOTCONN, libc::ECONNRESET, libc::EPIPE] {
            let err = peer_syscall_error("getpeereid()", std::io::Error::from_raw_os_error(errno));
            assert!(
                matches!(err, CtlError::Io { .. }),
                "errno {errno} must classify as retryable Io, got {err:?}"
            );
        }
        let non_transient =
            peer_syscall_error("getpeereid()", std::io::Error::from_raw_os_error(libc::EACCES));
        assert!(matches!(non_transient, CtlError::PeerAuth(_)));
    }

    #[test]
    fn client_side_rejects_launchd_with_invalid_or_mismatched_audit_token() {
        let policy = PeerAuthPolicy::default();
        assert!(validate_launchd_activation_peer(0, 0, 1, 501, &[0u32; 8], &policy, true).is_err());
        assert!(
            validate_launchd_activation_peer(0, 0, 1, 501, &INVALID_AUDIT_TOKEN, &policy, true)
                .is_err()
        );
        let wrong_pid_token = make_audit_token(0, 0, 99);
        assert!(
            validate_launchd_activation_peer(0, 0, 1, 501, &wrong_pid_token, &policy, true)
                .is_err()
        );
        let wrong_uid_token = make_audit_token(501, 0, 1);
        assert!(
            validate_launchd_activation_peer(0, 0, 1, 501, &wrong_uid_token, &policy, true)
                .is_err()
        );
    }

    #[test]
    fn server_side_always_rejects_launchd_uid_0_pid_1() {
        let policy = PeerAuthPolicy::default();
        let token = make_audit_token(0, 0, 1);
        let err = validate_launchd_activation_peer(0, 0, 1, 501, &token, &policy, false);
        assert!(matches!(
            err,
            Err(CtlError::PeerUidMismatch {
                peer_uid: 0,
                expected_uid: 501,
            })
        ));
    }

    #[test]
    fn client_side_accepts_warm_launchd_handoff_with_expected_uid_token() -> Result<(), CtlError> {
        let default_policy = PeerAuthPolicy::default();
        let signing_policy = PeerAuthPolicy {
            verify_code_signing: true,
            ..PeerAuthPolicy::default()
        };
        let token = make_audit_token(501, 20, 4242);
        assert_eq!(
            validate_launchd_activation_peer(0, 0, 4242, 501, &token, &default_policy, true)?,
            LaunchdActivationOutcome::WarmHandoff {
                verify_code_signing: false,
            }
        );
        assert_eq!(
            validate_launchd_activation_peer(0, 0, 4242, 501, &token, &signing_policy, true)?,
            LaunchdActivationOutcome::WarmHandoff {
                verify_code_signing: true,
            }
        );
        Ok(())
    }

    #[test]
    fn client_side_rejects_warm_launchd_handoff_with_invalid_or_mismatched_token() {
        let policy = PeerAuthPolicy::default();
        assert!(
            validate_launchd_activation_peer(0, 0, 4242, 501, &[0u32; 8], &policy, true).is_err()
        );
        assert!(
            validate_launchd_activation_peer(0, 0, 4242, 501, &INVALID_AUDIT_TOKEN, &policy, true)
                .is_err()
        );
        let wrong_pid = make_audit_token(501, 20, 9999);
        assert!(
            validate_launchd_activation_peer(0, 0, 4242, 501, &wrong_pid, &policy, true).is_err()
        );
        let other_user = make_audit_token(502, 20, 4242);
        let err = validate_launchd_activation_peer(0, 0, 4242, 501, &other_user, &policy, true);
        assert!(matches!(
            err,
            Err(CtlError::PeerUidMismatch {
                peer_uid: 502,
                expected_uid: 501,
            })
        ));
    }

    #[test]
    fn server_side_always_rejects_warm_launchd_handoff() {
        let policy = PeerAuthPolicy::default();
        let token = make_audit_token(501, 20, 4242);
        let err = validate_launchd_activation_peer(0, 0, 4242, 501, &token, &policy, false);
        assert!(matches!(
            err,
            Err(CtlError::PeerUidMismatch {
                peer_uid: 0,
                expected_uid: 501,
            })
        ));
    }
}
