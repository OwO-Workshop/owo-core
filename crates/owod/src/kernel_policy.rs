//! Shared 5-verb kernel decisions for sync and live `owod` dispatch (Refs #585).
//!
//! One owner per decision: draining, journal/redaction/`caller_pid`, and config-triggered autostart.

use owo_ctl::manifest::{ComponentManifest, KernelCommandPolicy};
use owo_ctl::{CommandSpec, CtlError, ErrorReason, JournalPolicy};
use serde_json::{Map, Value};

use crate::registry::ServiceRegistry;

/// Maximum additive `state.watch` filters retained per subscriber connection.
pub const MAX_WATCH_FILTERS_PER_SUBSCRIBER: usize = 32;

/// Resolved kernel policy for one `service.call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCallPolicy {
    /// Skip RPC journaling for this action.
    pub skip_journal: bool,
    /// Argument names replaced with `<name>_bytes`.
    pub redact_args: Vec<String>,
    /// Forward the verified caller PID.
    pub forward_caller_pid: bool,
}

impl ResolvedCallPolicy {
    /// Default policy: journal, no redaction list, no caller PID.
    #[must_use]
    pub fn default_policy() -> Self {
        Self {
            skip_journal: false,
            redact_args: Vec::new(),
            forward_caller_pid: false,
        }
    }
}

/// Canonical draining rejection shared by sync and live dispatch.
#[must_use]
pub fn draining_error() -> CtlError {
    CtlError::hub_draining()
}

/// Looks up declarative kernel policy for `service_id`/`action`.
///
/// AbilityManifest `CommandSpec.extra` wins when present; otherwise the scanned
/// `owo-component.json` `kernel.commands` entry is used. Unknown actions keep the default.
#[must_use]
pub fn resolve_call_policy(
    registry: &ServiceRegistry,
    service_id: &str,
    action: &str,
) -> ResolvedCallPolicy {
    if let Some(svc) = registry.get(service_id) {
        if let Some(cmd) = find_command(&svc.abilities.commands, service_id, action) {
            if command_declares_policy(cmd) {
                return policy_from_command(cmd);
            }
        }
    }
    if let Some(policy) = registry.kernel_command_policy(service_id, action) {
        return policy_from_component(policy);
    }
    ResolvedCallPolicy::default_policy()
}

fn find_command<'a>(
    commands: &'a [CommandSpec],
    service_id: &str,
    action: &str,
) -> Option<&'a CommandSpec> {
    let dotted = format!("{service_id}.{action}");
    commands
        .iter()
        .find(|cmd| cmd.name == action || cmd.name == dotted)
}

fn command_declares_policy(cmd: &CommandSpec) -> bool {
    cmd.extra.contains_key("journal_policy")
        || cmd.extra.contains_key("redact_args")
        || cmd.extra.contains_key("forward_caller_pid")
}

fn policy_from_command(cmd: &CommandSpec) -> ResolvedCallPolicy {
    ResolvedCallPolicy {
        skip_journal: matches!(cmd.journal_policy(), JournalPolicy::Skip),
        redact_args: cmd.redact_args().unwrap_or_default(),
        forward_caller_pid: cmd.forward_caller_pid(),
    }
}

fn policy_from_component(policy: &KernelCommandPolicy) -> ResolvedCallPolicy {
    ResolvedCallPolicy {
        skip_journal: matches!(policy.journal_policy, JournalPolicy::Skip),
        redact_args: policy.redact_args.clone(),
        forward_caller_pid: policy.forward_caller_pid,
    }
}

/// Replaces declared argument values with `<name>_bytes` counts.
pub fn redact_journal_arguments(arguments: &mut Map<String, Value>, redact_args: &[String]) {
    for name in redact_args {
        if let Some(value) = arguments.remove(name) {
            let len = match &value {
                Value::String(s) => s.len(),
                other => other.to_string().len(),
            };
            arguments.insert(format!("{name}_bytes"), Value::from(len as u64));
        }
    }
}

/// Returns component service IDs whose `autostart_on_config_key` flipped to boolean `true`.
#[must_use]
pub fn autostart_targets_for_config_change(
    registry: &ServiceRegistry,
    changed_keys: &[String],
    config_true: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut out = Vec::new();
    for (service_id, key) in registry.autostart_rules() {
        if changed_keys.iter().any(|changed| changed == &key) && config_true(&key) {
            out.push(service_id.clone());
        }
    }
    out
}

/// Kernel-verified first-party trust.
///
/// When the hub enforces Team ID (release), trust requires a valid non-adhoc signature,
/// optional Team ID match, and a scanned component owning root. Debug/local hubs skip
/// `Security.framework` verification, so same-UID product registration is FirstParty.
/// Self-asserted manifest flags never grant trust.
#[must_use]
pub fn kernel_trust_for_peer(
    peer_sig: Option<&owo_ctl::PeerCodeSigningIdentity>,
    required_team_id: Option<&str>,
    component_present: bool,
    enforce_signed_trust: bool,
) -> owo_ctl::KernelTrust {
    if !enforce_signed_trust {
        return owo_ctl::KernelTrust::FirstParty;
    }
    let Some(sig) = peer_sig else {
        return owo_ctl::KernelTrust::ThirdParty;
    };
    if !sig.is_valid || sig.is_adhoc || !component_present {
        return owo_ctl::KernelTrust::ThirdParty;
    }
    if let Some(required) = required_team_id {
        if sig.team_identifier.as_deref() != Some(required) {
            return owo_ctl::KernelTrust::ThirdParty;
        }
    } else if sig.team_identifier.as_deref().unwrap_or("").is_empty() {
        return owo_ctl::KernelTrust::ThirdParty;
    }
    owo_ctl::KernelTrust::FirstParty
}

/// Catalog trust for a scanned component that has not registered a live peer yet.
#[must_use]
pub fn kernel_trust_for_unregistered_component(
    doctor_core_alignment: bool,
    app_bundle: bool,
    enforce_signed_trust: bool,
) -> owo_ctl::KernelTrust {
    if !enforce_signed_trust || doctor_core_alignment || app_bundle {
        owo_ctl::KernelTrust::FirstParty
    } else {
        owo_ctl::KernelTrust::ThirdParty
    }
}

/// Builds a structured unavailable error for a disconnected target.
#[must_use]
pub fn target_disconnected_error(service_id: &str) -> CtlError {
    CtlError::Remote(
        owo_ctl::ErrorObject::new(
            owo_ctl::ErrorCode::Unavailable,
            format!("target service '{service_id}' disconnected before dispatch"),
        )
        .with_retryable(true)
        .with_reason(ErrorReason::TargetDisconnected),
    )
}

/// Reads autostart metadata from a parsed component manifest.
#[must_use]
pub fn manifest_autostart_key(manifest: &ComponentManifest) -> Option<&str> {
    manifest.autostart_on_config_key.as_deref()
}
