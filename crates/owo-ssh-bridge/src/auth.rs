//! Dual-host local peer authentication (`audit_token_t` + Apple Developer ID `Team-ID`)
//! and hardened OpenSSH stdio subprocess command construction for `owo-ssh-bridge`.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use owo_ctl::{
    connect_verified_with_policy, is_launchd_socket_activation_peer, is_valid_remote_host_id,
    validate_audit_token_fields, validate_peer_code_signing, CallerOrigin, CtlError,
    PeerAuthPolicy, PeerCodeSigningIdentity, VerifiedPeer, MAX_FRAME_BYTES,
    MIN_NEGOTIATED_FRAME_BYTES,
};

use crate::BridgeError;

/// Default local `owod.sock` connect timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum allowed length of an Apple Developer ID Team ID.
pub const MAX_TEAM_ID_LEN: usize = 32;

/// Maximum allowed length of an SSH target (`[user@]host`).
pub const MAX_SSH_TARGET_LEN: usize = 253;

/// Maximum allowed length of the remote CLI binary path/name passed to SSH.
pub const MAX_REMOTE_BINARY_LEN: usize = 128;

/// Local-socket authentication policy enforced independently on each host end of the bridge.
///
/// Local `audit_token_t` credentials are verified strictly against the local kernel and are
/// never forwarded across stdio to a remote host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BridgeAuthConfig {
    /// When `true` on macOS, verifies peer code signing offline via `Security.framework`.
    pub verify_code_signing: bool,
    /// Optional Apple Developer ID Team ID required on the local `AF_UNIX` peer.
    /// Setting this implicitly enforces `verify_code_signing = true`.
    pub required_team_id: Option<String>,
    /// Optional `OwO Mux` PIDs for PTY-ancestry detection.
    pub mux_pids: Vec<i32>,
    /// Fail closed when the local peer is a PTY descendant of `mux_pids`.
    pub reject_pty_descendants: bool,
}

impl BridgeAuthConfig {
    /// Constructs a fail-closed auth config enforcing an exact Apple Developer ID `Team-ID`.
    pub fn with_team_id(team_id: impl Into<String>) -> Result<Self, BridgeError> {
        let team_id = team_id.into();
        validate_team_id(&team_id)?;
        Ok(Self {
            verify_code_signing: true,
            required_team_id: Some(team_id),
            mux_pids: Vec::new(),
            reject_pty_descendants: false,
        })
    }

    /// Validates configuration fields fail-closed.
    pub fn validate(&self) -> Result<(), BridgeError> {
        if let Some(ref team) = self.required_team_id {
            validate_team_id(team)?;
        }
        Ok(())
    }

    /// Returns `true` when code-signing verification is active (explicitly or via `required_team_id`).
    #[must_use]
    pub const fn enforces_code_signing(&self) -> bool {
        self.verify_code_signing || self.required_team_id.is_some()
    }

    /// Converts into an `owo-ctl` [`PeerAuthPolicy`] for `AF_UNIX` connect/accept enforcement.
    pub fn to_peer_auth_policy(&self) -> Result<PeerAuthPolicy, BridgeError> {
        self.validate()?;
        Ok(PeerAuthPolicy {
            verify_code_signing: self.enforces_code_signing(),
            required_team_id: self.required_team_id.clone(),
            mux_pids: self.mux_pids.clone(),
            reject_pty_descendants: self.reject_pty_descendants,
        })
    }
}

/// Validates an Apple Developer ID Team ID (`1..=32` ASCII alphanumeric bytes).
pub fn validate_team_id(team_id: &str) -> Result<(), BridgeError> {
    if team_id.is_empty() || team_id.len() > MAX_TEAM_ID_LEN {
        return Err(BridgeError::InvalidConfig(format!(
            "team_id length must be 1..={MAX_TEAM_ID_LEN} bytes"
        )));
    }
    if !team_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(BridgeError::InvalidConfig(format!(
            "team_id '{team_id}' must contain only ASCII letters and digits"
        )));
    }
    Ok(())
}

/// Independently verifies a local [`VerifiedPeer`]'s `audit_token_t`, PTY ancestry, and
/// Developer ID `Team-ID` code signing without weakening local socket trust boundaries.
pub fn verify_bridge_peer(
    peer: &VerifiedPeer,
    self_identity: Option<&PeerCodeSigningIdentity>,
    auth: &BridgeAuthConfig,
) -> Result<(), BridgeError> {
    auth.validate()?;
    validate_audit_token_fields(
        &peer.audit_token,
        peer.euid,
        Some(peer.egid),
        Some(peer.pid),
    )?;

    if auth.reject_pty_descendants && peer.origin == CallerOrigin::PtyDescendant {
        return Err(BridgeError::Ctl(CtlError::PtyAncestryDenied(
            "bridge rejected PTY-descendant peer".into(),
        )));
    }

    if auth.enforces_code_signing() {
        let Some(ref peer_id) = peer.code_signing else {
            return Err(BridgeError::Ctl(CtlError::PeerAuth(
                "missing peer code-signing identity under Team-ID/code-signing policy".into(),
            )));
        };
        let fallback_self = auth
            .required_team_id
            .as_ref()
            .map(|team| PeerCodeSigningIdentity {
                signing_identifier: Some("com.owo.ssh-bridge".into()),
                team_identifier: Some(team.clone()),
                is_adhoc: false,
                is_valid: true,
            });
        let effective_self = self_identity.or(fallback_self.as_ref()).ok_or_else(|| {
            BridgeError::Ctl(CtlError::PeerAuth(
                "code-signing verification requires self identity or required_team_id".into(),
            ))
        })?;
        validate_peer_code_signing(effective_self, peer_id, auth.required_team_id.as_deref())?;
    }

    Ok(())
}

/// Verifies a refreshed [`VerifiedPeer`] after cold macOS `launchd` (`euid == 0, pid == 1`)
/// socket-activation handoff once the daemon has accepted and responded to `hello`.
///
/// Fails closed if the peer still reports `(euid == 0, pid == 1)`, fails `audit_token_t`
/// validation, or lacks verified code-signing identity when `policy.verify_code_signing` is set.
pub fn verify_post_launchd_peer(
    refreshed: &VerifiedPeer,
    policy: &PeerAuthPolicy,
) -> Result<(), BridgeError> {
    if is_launchd_socket_activation_peer(refreshed.euid, refreshed.pid) {
        return Err(BridgeError::Ctl(CtlError::PeerAuth(
            "peer still reports cold launchd (uid=0, pid=1) after hello handoff".into(),
        )));
    }
    validate_audit_token_fields(
        &refreshed.audit_token,
        refreshed.euid,
        Some(refreshed.egid),
        Some(refreshed.pid),
    )?;
    if policy.verify_code_signing && refreshed.code_signing.is_none() {
        return Err(BridgeError::Ctl(CtlError::PeerAuth(
            "post-launchd peer missing verified code-signing identity".into(),
        )));
    }
    Ok(())
}

/// Connects to a local `0600` `owod.sock` enforcing `0700`/`0600` path checks, `LOCAL_PEERTOKEN`
/// (`audit_token_t`), and optional Developer ID `Team-ID` verification.
///
/// Callers MUST retain the returned [`VerifiedPeer`]: when
/// `is_launchd_socket_activation_peer(peer.euid, peer.pid)` is `true`, the relay must re-verify
/// `verify_client_peer_with_policy` + [`verify_post_launchd_peer`] before forwarding the first
/// `hello` response.
pub fn connect_authenticated_owod(
    socket_path: &Path,
    timeout: Duration,
    auth: &BridgeAuthConfig,
) -> Result<(UnixStream, VerifiedPeer), BridgeError> {
    let policy = auth.to_peer_auth_policy()?;
    let (stream, peer) = connect_verified_with_policy(socket_path, timeout, &policy)?;
    if !is_launchd_socket_activation_peer(peer.euid, peer.pid) {
        validate_audit_token_fields(
            &peer.audit_token,
            peer.euid,
            Some(peer.egid),
            Some(peer.pid),
        )?;
    }
    Ok((stream, peer))
}

/// Specification for spawning a remote `ssh <host> owo bridge-stdio` subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshBridgeSpec {
    /// OpenSSH destination (`[user@]host`), validated against option/shell injection.
    pub ssh_target: String,
    /// Local host slug (`origin_host` stamped on outbound frames; must not be `"local"`/`"all"`).
    pub local_host_id: String,
    /// Remote host slug passed to remote `owo bridge-stdio --host-id`.
    pub remote_host_id: String,
    /// Remote `owo` executable name or safe path (defaults to `"owo"`).
    pub remote_binary: String,
    /// Optional Developer ID Team ID enforced on the remote host's `owod.sock`.
    pub remote_team_id: Option<String>,
    /// When `true`, passes `--verify-code-signing` to remote `owo bridge-stdio`.
    pub remote_verify_code_signing: bool,
    /// Optional initial `stream.credit` window passed to remote `owo bridge-stdio`.
    pub initial_credit_bytes: Option<u64>,
    /// Optional maximum frame byte cap passed to remote `owo bridge-stdio`.
    pub max_frame_bytes: Option<usize>,
}

impl SshBridgeSpec {
    /// Creates a new SSH bridge specification using `"owo"` on the remote host.
    pub fn new(
        ssh_target: impl Into<String>,
        local_host_id: impl Into<String>,
        remote_host_id: impl Into<String>,
    ) -> Result<Self, BridgeError> {
        let spec = Self {
            ssh_target: ssh_target.into(),
            local_host_id: local_host_id.into(),
            remote_host_id: remote_host_id.into(),
            remote_binary: "owo".to_owned(),
            remote_team_id: None,
            remote_verify_code_signing: false,
            initial_credit_bytes: None,
            max_frame_bytes: None,
        };
        spec.validate()?;
        Ok(spec)
    }

    /// Validates all SSH target, host ID, binary path, frame cap, and Team-ID constraints fail-closed.
    pub fn validate(&self) -> Result<(), BridgeError> {
        validate_ssh_target(&self.ssh_target)?;
        if !is_valid_remote_host_id(&self.local_host_id) {
            return Err(BridgeError::InvalidConfig(format!(
                "invalid local_host_id '{}' (must be a non-reserved host_id slug)",
                self.local_host_id
            )));
        }
        if !is_valid_remote_host_id(&self.remote_host_id) {
            return Err(BridgeError::InvalidConfig(format!(
                "invalid remote_host_id '{}' (must be a non-reserved host_id slug)",
                self.remote_host_id
            )));
        }
        if self.local_host_id == self.remote_host_id {
            return Err(BridgeError::InvalidConfig(format!(
                "local_host_id and remote_host_id must differ (both '{}')",
                self.local_host_id
            )));
        }
        validate_remote_binary(&self.remote_binary)?;
        if let Some(ref team) = self.remote_team_id {
            validate_team_id(team)?;
        }
        if let Some(credit) = self.initial_credit_bytes {
            if credit == 0 || credit > crate::credit::MAX_CREDIT_WINDOW_BYTES {
                return Err(BridgeError::InvalidConfig(format!(
                    "initial_credit_bytes {credit} outside 1..={}",
                    crate::credit::MAX_CREDIT_WINDOW_BYTES
                )));
            }
        }
        if let Some(cap) = self.max_frame_bytes {
            if cap < MIN_NEGOTIATED_FRAME_BYTES as usize || cap > MAX_FRAME_BYTES {
                return Err(BridgeError::InvalidConfig(format!(
                    "max_frame_bytes {cap} outside {MIN_NEGOTIATED_FRAME_BYTES}..={MAX_FRAME_BYTES}"
                )));
            }
        }
        Ok(())
    }
}

/// Validates an OpenSSH target string (`[user@]host`) against option injection (`-o...`),
/// leading `-` on host after `@`, whitespace, control characters, and shell metacharacters.
pub fn validate_ssh_target(target: &str) -> Result<(), BridgeError> {
    if target.is_empty() || target.len() > MAX_SSH_TARGET_LEN {
        return Err(BridgeError::InvalidConfig(format!(
            "ssh target length must be 1..={MAX_SSH_TARGET_LEN} bytes"
        )));
    }
    if target.starts_with('-') {
        return Err(BridgeError::InvalidConfig(format!(
            "ssh target '{target}' must not start with '-'"
        )));
    }
    if !target
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'@' | b':'))
    {
        return Err(BridgeError::InvalidConfig(format!(
            "ssh target '{target}' contains disallowed characters"
        )));
    }
    if target.starts_with('@') || target.ends_with('@') || target.matches('@').count() > 1 {
        return Err(BridgeError::InvalidConfig(format!(
            "ssh target '{target}' has malformed user@host syntax"
        )));
    }
    if let Some((_, host)) = target.split_once('@') {
        if host.starts_with('-') {
            return Err(BridgeError::InvalidConfig(format!(
                "ssh target host '{host}' must not start with '-'"
            )));
        }
    }
    Ok(())
}

/// Validates the remote `owo` binary name/path passed over SSH against traversal or shell injection.
pub fn validate_remote_binary(binary: &str) -> Result<(), BridgeError> {
    if binary.is_empty() || binary.len() > MAX_REMOTE_BINARY_LEN {
        return Err(BridgeError::InvalidConfig(format!(
            "remote_binary length must be 1..={MAX_REMOTE_BINARY_LEN} bytes"
        )));
    }
    if binary.starts_with('-') || binary.contains("..") {
        return Err(BridgeError::InvalidConfig(format!(
            "remote_binary '{binary}' must not start with '-' or contain '..'"
        )));
    }
    if !binary
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    {
        return Err(BridgeError::InvalidConfig(format!(
            "remote_binary '{binary}' contains disallowed characters"
        )));
    }
    Ok(())
}

/// Builds hardened OpenSSH arguments for `ssh -T ... <target> <owo> bridge-stdio ...`.
///
/// Disables PTY allocation (`-T`) so binary `u32 BE` wire frames are never mangled, disables
/// agent/X11/port forwarding, and places `--` before `<target>` to defeat option injection.
pub fn build_ssh_bridge_args(spec: &SshBridgeSpec) -> Result<Vec<String>, BridgeError> {
    spec.validate()?;

    let mut remote_parts = vec![
        spec.remote_binary.clone(),
        "bridge-stdio".to_owned(),
        "--host-id".to_owned(),
        spec.remote_host_id.clone(),
        "--peer-host-id".to_owned(),
        spec.local_host_id.clone(),
    ];
    if let Some(ref team) = spec.remote_team_id {
        remote_parts.push("--require-team-id".to_owned());
        remote_parts.push(team.clone());
    } else if spec.remote_verify_code_signing {
        remote_parts.push("--verify-code-signing".to_owned());
    }
    if let Some(credit) = spec.initial_credit_bytes {
        remote_parts.push("--initial-credit-bytes".to_owned());
        remote_parts.push(credit.to_string());
    }
    if let Some(cap) = spec.max_frame_bytes {
        remote_parts.push("--max-frame-bytes".to_owned());
        remote_parts.push(cap.to_string());
    }

    Ok(vec![
        "-T".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=5".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=10".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        "ControlMaster=no".to_owned(),
        "-o".to_owned(),
        "ClearAllForwardings=yes".to_owned(),
        "-o".to_owned(),
        "ForwardAgent=no".to_owned(),
        "-o".to_owned(),
        "ForwardX11=no".to_owned(),
        "--".to_owned(),
        spec.ssh_target.clone(),
        remote_parts.join(" "),
    ])
}
