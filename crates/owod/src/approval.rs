//! Authoritative Pillar 5 single-use approval token store inside `owod` (Refs #592).
//!
//! Enforces fail-closed verification of `approval_token` bound to
//! `(caller_role, caller_service_id, caller_pid?, target_service, action_or_keys,
//! canonical_args_digest, expires_at_unix_ms)` across both `service.call`
//! (`CommandSpec.requires_approval`) and privileged `config.set` writes without adding a 6th
//! kernel verb.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use owo_ctl::{
    is_valid_approval_id, mint_approval_id, read_approval_record, write_approval_record,
    ApprovalRecord, ApprovalStatus, CtlError, ErrorCode, ErrorObject, ErrorReason, PeerRole,
    DEFAULT_APPROVAL_TTL_MS,
};
use serde_json::{Map, Value};

/// Maximum active (pending/approved) records retained in memory before pruning expired/oldest.
const MAX_ACTIVE_RECORDS: usize = 1_024;

/// Maximum consumed approval IDs retained in memory to defeat replay attacks.
const MAX_CONSUMED_IDS: usize = 4_096;

/// Parameters identifying the exact caller and operation bound to an approval check.
#[derive(Debug, Clone, Copy)]
pub struct ApprovalCheckRequest<'a> {
    pub caller_role: PeerRole,
    pub caller_service_id: Option<&'a str>,
    pub caller_pid: i32,
    pub target_service: &'a str,
    pub action_or_keys: &'a str,
    pub canonical_args_digest: &'a str,
    pub approval_token: Option<&'a str>,
    /// When `true`, missing tokens mint a pending challenge and fail closed with `APPROVAL_REQUIRED`.
    /// When `false`, missing tokens succeed immediately, while explicit tokens are still verified.
    pub required: bool,
    pub now_unix_ms: u64,
}

/// Authoritative single-use Pillar 5 approval store shared by `MicrokernelHub` and config workers.
#[derive(Debug)]
pub struct ApprovalStore {
    approvals_dir: PathBuf,
    ttl_ms: u64,
    records: HashMap<String, ApprovalRecord>,
    order: VecDeque<String>,
    consumed: HashSet<String>,
    consumed_order: VecDeque<String>,
}

impl ApprovalStore {
    /// Creates an [`ApprovalStore`] backed by `approvals_dir` (`0700` dir, `0600` records).
    #[must_use]
    pub fn new(approvals_dir: PathBuf) -> Self {
        Self::with_ttl(approvals_dir, DEFAULT_APPROVAL_TTL_MS)
    }

    /// Creates an [`ApprovalStore`] with an explicit challenge TTL in milliseconds.
    #[must_use]
    pub fn with_ttl(approvals_dir: PathBuf, ttl_ms: u64) -> Self {
        Self {
            approvals_dir,
            ttl_ms: ttl_ms.max(1),
            records: HashMap::new(),
            order: VecDeque::new(),
            consumed: HashSet::new(),
            consumed_order: VecDeque::new(),
        }
    }

    /// Returns the hardened `0700` approvals directory path used for on-disk owner grants.
    #[must_use]
    pub fn approvals_dir(&self) -> &Path {
        &self.approvals_dir
    }

    /// Inserts an explicit owner-approved (or pre-configured) [`ApprovalRecord`] into the store
    /// and persists it atomically to disk (`0600`) when its status is not already consumed.
    pub fn insert_record(&mut self, record: ApprovalRecord) -> Result<(), CtlError> {
        record.validate()?;
        if record.status == ApprovalStatus::Consumed {
            self.mark_consumed_in_memory(&record.approval_id);
        } else {
            self.store_active_in_memory(record.clone());
        }
        let _ = write_approval_record(&self.approvals_dir, &record)?;
        Ok(())
    }

    /// Transitions a `Pending` approval record to `Approved` (in memory and on disk).
    pub fn approve_pending(
        &mut self,
        approval_id: &str,
        bind_pid: Option<bool>,
        now_unix_ms: u64,
    ) -> Result<ApprovalRecord, CtlError> {
        if !is_valid_approval_id(approval_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid approval_id '{approval_id}'"
            )));
        }
        if self.consumed.contains(approval_id) {
            return Err(CtlError::stream(
                ErrorCode::Conflict,
                format!("approval_id '{approval_id}' was already consumed"),
            ));
        }
        let mut record = match read_approval_record(&self.approvals_dir, approval_id)? {
            Some(disk) => disk,
            None => self.records.get(approval_id).cloned().ok_or_else(|| {
                CtlError::stream(
                    ErrorCode::InvalidParams,
                    format!("approval_id '{approval_id}' not found"),
                )
            })?,
        };
        if record.status != ApprovalStatus::Pending {
            return Err(CtlError::stream(
                ErrorCode::Conflict,
                format!(
                    "approval_id '{approval_id}' is not pending (status={:?})",
                    record.status
                ),
            ));
        }
        if now_unix_ms >= record.expires_at_unix_ms {
            return Err(CtlError::stream(
                ErrorCode::Forbidden,
                format!("approval_id '{approval_id}' has already expired"),
            ));
        }
        if bind_pid == Some(false) {
            record.caller_pid = None;
        }
        record.status = ApprovalStatus::Approved;
        self.store_active_in_memory(record.clone());
        let _ = write_approval_record(&self.approvals_dir, &record)?;
        Ok(record)
    }

    /// Enforces Pillar 5 single-use approval binding fail-closed before any state mutation.
    pub fn verify_or_challenge(&mut self, req: &ApprovalCheckRequest<'_>) -> Result<(), CtlError> {
        self.prune_expired(req.now_unix_ms);

        let Some(token) = req.approval_token else {
            if !req.required {
                return Ok(());
            }
            return Err(self.mint_pending_challenge(req)?);
        };

        if !is_valid_approval_id(token) {
            return Err(CtlError::InvalidParams(format!(
                "invalid approval_token '{token}'"
            )));
        }

        if self.consumed.contains(token) {
            return Err(forbidden_with_reason(
                "approval_replayed",
                "approval_token was already consumed",
            ));
        }

        // Check disk first so owner approvals written externally (`owo approval approve`) are
        // observed immediately; any symlink/permission tamper fails closed immediately.
        let disk_record = read_approval_record(&self.approvals_dir, token)?;
        let record = match disk_record {
            Some(rec) => rec,
            None => match self.records.get(token).cloned() {
                Some(rec) => rec,
                None => {
                    return Err(forbidden_with_reason(
                        "approval_unknown",
                        "unknown or forged approval_token",
                    ));
                }
            },
        };

        match record.status {
            ApprovalStatus::Consumed => {
                self.mark_consumed_in_memory(token);
                return Err(forbidden_with_reason(
                    "approval_replayed",
                    "approval_token was already consumed",
                ));
            }
            ApprovalStatus::Denied => {
                return Err(forbidden_with_reason(
                    "approval_denied",
                    "approval_token was denied by owner",
                ));
            }
            ApprovalStatus::Pending => {
                return Err(CtlError::Remote(
                    ErrorObject::new(
                        ErrorCode::ApprovalRequired,
                        format!(
                            "approval_id '{token}' is still pending owner approval for '{}.{}'",
                            req.target_service, req.action_or_keys
                        ),
                    )
                    .with_approval_id(token.to_owned()),
                ));
            }
            ApprovalStatus::Approved => {}
        }

        if req.now_unix_ms >= record.expires_at_unix_ms {
            self.records.remove(token);
            self.order.retain(|id| id != token);
            return Err(forbidden_with_reason(
                "approval_expired",
                "approval_token has expired",
            ));
        }

        if !record.matches_binding(
            req.caller_role,
            req.caller_service_id,
            req.caller_pid,
            req.target_service,
            req.action_or_keys,
            req.canonical_args_digest,
        ) {
            return Err(forbidden_with_reason(
                "approval_binding_mismatch",
                "approval_token does not match caller, target, action, or arguments",
            ));
        }

        // Atomically consume BEFORE returning Ok so replays always fail closed even across restart.
        let mut consumed_record = record;
        consumed_record.status = ApprovalStatus::Consumed;
        self.mark_consumed_in_memory(token);
        let _ = write_approval_record(&self.approvals_dir, &consumed_record);
        Ok(())
    }

    fn mint_pending_challenge(
        &mut self,
        req: &ApprovalCheckRequest<'_>,
    ) -> Result<CtlError, CtlError> {
        let approval_id = mint_approval_id()?;
        let expires_at = req.now_unix_ms.saturating_add(self.ttl_ms);
        let record = ApprovalRecord {
            approval_id: approval_id.clone(),
            status: ApprovalStatus::Pending,
            caller_role: req.caller_role,
            caller_service_id: req.caller_service_id.map(str::to_owned),
            caller_pid: Some(req.caller_pid),
            target_service: req.target_service.to_owned(),
            action_or_keys: req.action_or_keys.to_owned(),
            canonical_args_digest: req.canonical_args_digest.to_owned(),
            created_at_unix_ms: req.now_unix_ms,
            expires_at_unix_ms: expires_at,
        };
        self.store_active_in_memory(record.clone());
        // Best-effort persist pending challenge so local owner UI/CLI can inspect and approve it;
        // fail closed if an existing approvals_dir was tampered with (symlink/insecure perms).
        let _ = write_approval_record(&self.approvals_dir, &record)?;

        let mut data = Map::new();
        data.insert(
            "target_service".into(),
            Value::String(req.target_service.to_owned()),
        );
        data.insert(
            "action_or_keys".into(),
            Value::String(req.action_or_keys.to_owned()),
        );
        data.insert(
            "args_digest".into(),
            Value::String(req.canonical_args_digest.to_owned()),
        );
        data.insert("expires_at_unix_ms".into(), Value::from(expires_at));
        Ok(CtlError::Remote(
            ErrorObject::new(
                ErrorCode::ApprovalRequired,
                format!(
                    "'{}.{}' requires single-use owner approval",
                    req.target_service, req.action_or_keys
                ),
            )
            .with_approval_id(approval_id)
            .with_data(data),
        ))
    }

    fn store_active_in_memory(&mut self, record: ApprovalRecord) {
        let id = record.approval_id.clone();
        if !self.records.contains_key(&id) {
            if self.records.len() >= MAX_ACTIVE_RECORDS {
                if let Some(oldest) = self.order.pop_front() {
                    self.records.remove(&oldest);
                }
            }
            self.order.push_back(id.clone());
        }
        self.records.insert(id, record);
    }

    fn mark_consumed_in_memory(&mut self, approval_id: &str) {
        self.records.remove(approval_id);
        self.order.retain(|id| id != approval_id);
        if self.consumed.insert(approval_id.to_owned()) {
            if self.consumed_order.len() >= MAX_CONSUMED_IDS {
                if let Some(oldest) = self.consumed_order.pop_front() {
                    self.consumed.remove(&oldest);
                }
            }
            self.consumed_order.push_back(approval_id.to_owned());
        }
    }

    fn prune_expired(&mut self, now_unix_ms: u64) {
        self.records
            .retain(|_, rec| now_unix_ms < rec.expires_at_unix_ms);
        self.order.retain(|id| self.records.contains_key(id));
    }
}

fn forbidden_with_reason(reason: &str, message: &str) -> CtlError {
    CtlError::Remote(
        ErrorObject::new(ErrorCode::Forbidden, message)
            .with_reason(ErrorReason::Unknown(reason.to_owned())),
    )
}
