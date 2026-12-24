//! Non-blocking Control owner for bounded helper turns. Only the agent kind crosses
//! Control. The host resolves the binary and constructs argv without a shell.
use crate::PtydError;
use owo_ctl::{
    helper::{
        build_helper_agent_argv, find_executable_in_path, format_helper_agent_prompt,
        HelperAgentKind as Kind, HelperAgentRequest, HelperTransport,
    },
    is_pid_descendant_of, is_valid_approval_id, set_fd_cloexec, strip_ansi, SummaryState,
    MAX_EVENT_PAYLOAD_BYTES, MAX_STATE_PAYLOAD_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::VecDeque,
    ffi::{OsStr, OsString},
    fmt::Write as _,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::PathBuf,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const PI_RPC_MAX_FRAME_BYTES: usize = 1024 * 1024;
const PI_RPC_MAX_REPLY_BYTES: usize = PI_RPC_MAX_FRAME_BYTES;
const PI_RPC_STDERR_TAIL_BYTES: usize = 8 * 1024;
const PI_RPC_GRACE_TIMEOUT: Duration = Duration::from_millis(500);
const PI_RPC_SETTLED_EXIT_GRACE: Duration = Duration::from_millis(50);
const APPROVAL_MAX_TITLE_BYTES: usize = 256;
const APPROVAL_MAX_MESSAGE_BYTES: usize = 2048;
const APPROVAL_MAX_OPTIONS: usize = 32;
const APPROVAL_MAX_OPTION_BYTES: usize = 256;
const APPROVAL_MAX_PLACEHOLDER_BYTES: usize = 256;
const APPROVAL_MAX_PREFILL_BYTES: usize = 4096;
const APPROVAL_MAX_VALUE_BYTES: usize = 64 * 1024;
const APPROVAL_RESOLVED_HISTORY_CAP: usize = 64;

type BackendDriver = HelperTransport;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ApprovalMethod {
    Confirm,
    Select,
    Input,
    Editor,
}

impl ApprovalMethod {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "confirm" => Some(Self::Confirm),
            "select" => Some(Self::Select),
            "input" => Some(Self::Input),
            "editor" => Some(Self::Editor),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ApprovalDecision {
    Allow,
    Deny,
    Value,
}

impl ApprovalDecision {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Value => "value",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PendingApproval {
    pub(crate) turn_id: u64,
    pub(crate) approval_id: String,
    pub(crate) method: ApprovalMethod,
    pub(crate) title: String,
    pub(crate) message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prefill: Option<String>,
    pub(crate) created_unix_ms: u64,
    pub(crate) expires_unix_ms: u64,
}

pub(crate) struct HelperApprovalUpdates {
    pub(crate) events: Vec<Map<String, Value>>,
    pub(crate) summary_state: SummaryState,
    pub(crate) state_payload: Map<String, Value>,
}

struct RawExtensionUiRequest {
    id: String,
    method: ApprovalMethod,
    title: String,
    message: String,
    options: Vec<String>,
    placeholder: Option<String>,
    prefill: Option<String>,
    timeout_ms: Option<u64>,
}

struct PendingSlot {
    info: PendingApproval,
    pi_request_id: String,
    deadline: Instant,
}

#[derive(Default)]
struct TurnApprovalState {
    child_pgid: Option<i32>,
    pending: Option<PendingSlot>,
    resolved_ids: VecDeque<String>,
    queued_responses: VecDeque<Value>,
    unemitted_events: VecDeque<PendingApproval>,
    wake: Option<WakePipe>,
}

struct WakePipe {
    rx: OwnedFd,
    tx: OwnedFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [-1_i32; 2];
        // SAFETY: `fds` is a valid 2-element stack buffer for `pipe`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe` succeeded and returned two freshly owned file descriptors.
        let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `pipe` succeeded and returned two freshly owned file descriptors.
        let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_fd_cloexec(rx.as_raw_fd()).map_err(|e| io::Error::other(e.to_string()))?;
        set_fd_cloexec(tx.as_raw_fd()).map_err(|e| io::Error::other(e.to_string()))?;
        nonblocking(&rx)?;
        nonblocking(&tx)?;
        Ok(Self { rx, tx })
    }

    fn wake(&self) {
        let byte = [1u8; 1];
        // SAFETY: `self.tx` is a live non-blocking pipe write end; ignoring EAGAIN/EPIPE is safe.
        let _ = unsafe { libc::write(self.tx.as_raw_fd(), byte.as_ptr().cast(), byte.len()) };
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `self.rx` is a live non-blocking pipe read end.
            let rc = unsafe { libc::read(self.rx.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc <= 0 {
                break;
            }
        }
    }

    fn rx_fd(&self) -> libc::c_int {
        self.rx.as_raw_fd()
    }
}

#[derive(Clone)]
struct TurnApprovalHandle {
    state: Arc<Mutex<TurnApprovalState>>,
    revision: Arc<AtomicU64>,
}

impl TurnApprovalHandle {
    fn new(revision: Arc<AtomicU64>, wake: Option<WakePipe>) -> Self {
        Self {
            state: Arc::new(Mutex::new(TurnApprovalState {
                wake,
                ..TurnApprovalState::default()
            })),
            revision,
        }
    }

    fn wake(&self) {
        if let Ok(guard) = self.state.lock() {
            if let Some(ref w) = guard.wake {
                w.wake();
            }
        }
    }

    fn drain_wake(&self) {
        if let Ok(guard) = self.state.lock() {
            if let Some(ref w) = guard.wake {
                w.drain();
            }
        }
    }

    fn wake_rx_fd(&self) -> libc::c_int {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.wake.as_ref().map(WakePipe::rx_fd))
            .unwrap_or(-1)
    }

    fn set_child_pgid(&self, pgid: i32) {
        if let Ok(mut guard) = self.state.lock() {
            guard.child_pgid = Some(pgid);
        }
    }

    fn record_resolved(resolved_ids: &mut VecDeque<String>, approval_id: String) {
        if resolved_ids.len() >= APPROVAL_RESOLVED_HISTORY_CAP {
            let _ = resolved_ids.pop_front();
        }
        resolved_ids.push_back(approval_id);
    }

    fn take_pending_slot(guard: &mut TurnApprovalState) -> Option<PendingSlot> {
        let slot = guard.pending.take()?;
        guard
            .unemitted_events
            .retain(|ev| ev.approval_id != slot.info.approval_id);
        Some(slot)
    }

    fn child_pgid(&self) -> Option<i32> {
        self.state.lock().ok().and_then(|g| g.child_pgid)
    }

    fn register_request(&self, turn_id: u64, req: RawExtensionUiRequest, turn_deadline: Instant) {
        let now = Instant::now();
        let remaining_turn = turn_deadline.saturating_duration_since(now);
        let req_duration = req
            .timeout_ms
            .map(|ms| Duration::from_millis(ms.clamp(100, 300_000)))
            .map_or(remaining_turn, |d| d.min(remaining_turn));
        let deadline = now + req_duration;
        let created_unix_ms = now_unix_ms();
        let expires_unix_ms =
            created_unix_ms.saturating_add(u64::try_from(req_duration.as_millis()).unwrap_or(0));

        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        let approval_id = if guard.pending.is_some() {
            None
        } else {
            mint_approval_id().ok()
        };
        let Some(approval_id) = approval_id else {
            // Fail closed on concurrent duplicate request or CSPRNG error.
            guard
                .queued_responses
                .push_back(cancelled_response(&req.id));
            return;
        };
        let info = PendingApproval {
            turn_id,
            approval_id,
            method: req.method,
            title: req.title,
            message: req.message,
            options: req.options,
            placeholder: req.placeholder,
            prefill: req.prefill,
            created_unix_ms,
            expires_unix_ms,
        };
        guard.unemitted_events.push_back(info.clone());
        guard.pending = Some(PendingSlot {
            info,
            pi_request_id: req.id,
            deadline,
        });
        self.revision.fetch_add(1, Ordering::Release);
    }

    fn resolve_from_caller(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
        value: Option<String>,
        caller_pid: Option<i32>,
    ) -> Result<(), PtydError> {
        let mut guard = self.state.lock().map_err(|_| PtydError::LockPoisoned)?;
        let (Some(pid), Some(pgid)) = (caller_pid, guard.child_pgid) else {
            return Err(PtydError::PtyAncestryDenied(
                "missing kernel-verified caller_pid or helper process group".into(),
            ));
        };
        if is_caller_in_helper_group(pid, pgid) {
            return Err(PtydError::PtyAncestryDenied(
                "caller inside helper turn process group cannot self-approve".into(),
            ));
        }
        if guard.resolved_ids.iter().any(|id| id == approval_id) {
            return Err(PtydError::Conflict(format!(
                "approval '{approval_id}' already resolved"
            )));
        }
        let Some(slot_ref) = guard.pending.as_ref() else {
            return Err(PtydError::NotFound(format!(
                "no pending approval matching '{approval_id}'"
            )));
        };
        if slot_ref.info.approval_id != approval_id {
            return Err(PtydError::NotFound(format!(
                "no pending approval matching '{approval_id}'"
            )));
        }
        if Instant::now() >= slot_ref.deadline {
            if let Some(expired) = Self::take_pending_slot(&mut guard) {
                Self::record_resolved(&mut guard.resolved_ids, expired.info.approval_id);
                guard
                    .queued_responses
                    .push_back(cancelled_response(&expired.pi_request_id));
                self.revision.fetch_add(1, Ordering::Release);
                if let Some(ref w) = guard.wake {
                    w.wake();
                }
            }
            return Err(PtydError::Conflict(format!(
                "approval '{approval_id}' expired"
            )));
        }
        let response_frame =
            build_extension_ui_response(&slot_ref.pi_request_id, &slot_ref.info, decision, value)?;
        let Some(slot) = Self::take_pending_slot(&mut guard) else {
            return Err(PtydError::Conflict(format!(
                "approval '{approval_id}' already resolved"
            )));
        };
        Self::record_resolved(&mut guard.resolved_ids, slot.info.approval_id);
        guard.queued_responses.push_back(response_frame);
        self.revision.fetch_add(1, Ordering::Release);
        if let Some(ref w) = guard.wake {
            w.wake();
        }
        Ok(())
    }

    fn expire_if_due(&self, now: Instant) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        let due = guard
            .pending
            .as_ref()
            .is_some_and(|slot| now >= slot.deadline);
        if due {
            if let Some(slot) = Self::take_pending_slot(&mut guard) {
                Self::record_resolved(&mut guard.resolved_ids, slot.info.approval_id);
                guard
                    .queued_responses
                    .push_back(cancelled_response(&slot.pi_request_id));
                self.revision.fetch_add(1, Ordering::Release);
            }
        }
    }

    fn cancel_pending_fail_closed(&self) -> Option<Value> {
        let Ok(mut guard) = self.state.lock() else {
            return None;
        };
        let slot = Self::take_pending_slot(&mut guard)?;
        Self::record_resolved(&mut guard.resolved_ids, slot.info.approval_id);
        self.revision.fetch_add(1, Ordering::Release);
        Some(cancelled_response(&slot.pi_request_id))
    }

    fn clear_pending_on_exit(&self) {
        if let Ok(mut guard) = self.state.lock() {
            if let Some(slot) = Self::take_pending_slot(&mut guard) {
                Self::record_resolved(&mut guard.resolved_ids, slot.info.approval_id);
                self.revision.fetch_add(1, Ordering::Release);
            }
            guard.wake = None;
        }
    }

    fn take_queued_responses(&self) -> Vec<Value> {
        let Ok(mut guard) = self.state.lock() else {
            return Vec::new();
        };
        guard.queued_responses.drain(..).collect()
    }

    fn pending_snapshot(&self) -> Option<PendingApproval> {
        let guard = self.state.lock().ok()?;
        guard.pending.as_ref().map(|slot| slot.info.clone())
    }

    fn next_deadline(&self) -> Option<Instant> {
        let guard = self.state.lock().ok()?;
        guard.pending.as_ref().map(|slot| slot.deadline)
    }

    fn drain_unemitted_events(&self) -> Vec<PendingApproval> {
        let Ok(mut guard) = self.state.lock() else {
            return Vec::new();
        };
        guard.unemitted_events.drain(..).collect()
    }
}

struct ApprovalExitGuard {
    handle: TurnApprovalHandle,
}

impl Drop for ApprovalExitGuard {
    fn drop(&mut self) {
        self.handle.clear_pending_on_exit();
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn mint_approval_id() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut out = String::with_capacity(36);
    out.push_str("apr_");
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn cancelled_response(pi_request_id: &str) -> Value {
    json!({
        "type": "extension_ui_response",
        "id": pi_request_id,
        "cancelled": true,
    })
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn fit_approval_to_budget(approval: &PendingApproval, max_bytes: usize) -> PendingApproval {
    let mut bounded = approval.clone();
    let encoded_len = |a: &PendingApproval| {
        serde_json::to_vec(a).map_or(usize::MAX, |b| b.len())
    };
    if encoded_len(&bounded) <= max_bytes {
        return bounded;
    }
    // Trim progressively: prefill -> message -> options -> placeholder -> title.
    for prefill_cap in [512usize, 128, 0] {
        bounded.prefill = bounded
            .prefill
            .as_deref()
            .filter(|_| prefill_cap > 0)
            .map(|s| truncate_utf8(s, prefill_cap))
            .filter(|s| !s.is_empty());
        if encoded_len(&bounded) <= max_bytes {
            return bounded;
        }
    }
    for msg_cap in [512usize, 160, 64] {
        bounded.message = truncate_utf8(&bounded.message, msg_cap);
        if encoded_len(&bounded) <= max_bytes {
            return bounded;
        }
    }
    if !bounded.options.is_empty() {
        bounded.options = bounded
            .options
            .iter()
            .take(8)
            .map(|o| truncate_utf8(o, 64))
            .collect();
        if encoded_len(&bounded) <= max_bytes {
            return bounded;
        }
        bounded.options = bounded
            .options
            .iter()
            .take(4)
            .map(|o| truncate_utf8(o, 32))
            .collect();
        if encoded_len(&bounded) <= max_bytes {
            return bounded;
        }
        bounded.options.clear();
    }
    bounded.placeholder = bounded
        .placeholder
        .as_deref()
        .map(|s| truncate_utf8(s, 48))
        .filter(|s| !s.is_empty());
    if encoded_len(&bounded) > max_bytes {
        bounded.placeholder = None;
        bounded.title = truncate_utf8(&bounded.title, 64);
        bounded.message = truncate_utf8(&bounded.message, 48);
    }
    bounded
}

pub(crate) fn sanitize_approval_text(raw: &str, max_bytes: usize, allow_newlines: bool) -> String {
    let stripped = strip_ansi(raw);
    let mut out = String::with_capacity(stripped.len().min(max_bytes));
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if is_bidi_control(ch) {
            continue;
        }
        if ch == '\r' || ch == '\n' || ch == '\u{2028}' || ch == '\u{2029}' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            if allow_newlines {
                if out.len() >= max_bytes {
                    break;
                }
                out.push('\n');
            } else if !out.ends_with(' ') && !out.is_empty() && out.len() < max_bytes {
                out.push(' ');
            }
            continue;
        }
        if ch == '\t' {
            if out.len() >= max_bytes {
                break;
            }
            out.push(' ');
            continue;
        }
        if ch.is_control() {
            continue;
        }
        let len = ch.len_utf8();
        if out.len().saturating_add(len) > max_bytes {
            break;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}

fn is_caller_in_helper_group(caller_pid: i32, helper_pgid: i32) -> bool {
    if caller_pid <= 0 || helper_pgid <= 0 || caller_pid == helper_pgid {
        return true;
    }
    // SAFETY: `getpgid` is a read-only process group query; returns -1 on error (e.g. ESRCH).
    let caller_pgid = unsafe { libc::getpgid(caller_pid) };
    // Fail closed if the caller process already exited (`ESRCH`) or belongs to the helper pgid.
    if caller_pgid <= 0 || caller_pgid == helper_pgid {
        return true;
    }
    // Fail closed on both `Ok(true)` (descendant) and `Err(_)` (lookup failure).
    !matches!(is_pid_descendant_of(caller_pid, helper_pgid), Ok(false))
}

fn build_extension_ui_response(
    pi_request_id: &str,
    info: &PendingApproval,
    decision: ApprovalDecision,
    value: Option<String>,
) -> Result<Value, PtydError> {
    match (info.method, decision) {
        (ApprovalMethod::Confirm, ApprovalDecision::Allow | ApprovalDecision::Deny) => {
            if value.is_some() {
                return Err(PtydError::InvalidParams(
                    "confirm decision does not accept a value".into(),
                ));
            }
            Ok(json!({
                "type": "extension_ui_response",
                "id": pi_request_id,
                "confirmed": decision == ApprovalDecision::Allow,
            }))
        }
        (ApprovalMethod::Confirm, ApprovalDecision::Value) => Err(PtydError::InvalidParams(
            "confirm approval requires decision 'allow' or 'deny'".into(),
        )),
        (
            ApprovalMethod::Select | ApprovalMethod::Input | ApprovalMethod::Editor,
            ApprovalDecision::Deny,
        ) => Ok(cancelled_response(pi_request_id)),
        (
            ApprovalMethod::Select | ApprovalMethod::Input | ApprovalMethod::Editor,
            ApprovalDecision::Value,
        ) => {
            let selected = value.ok_or_else(|| {
                PtydError::InvalidParams("decision 'value' requires a value string".into())
            })?;
            if selected.len() > APPROVAL_MAX_VALUE_BYTES {
                return Err(PtydError::InvalidParams(
                    "approval value exceeds size limit".into(),
                ));
            }
            if info.method == ApprovalMethod::Select
                && !info.options.is_empty()
                && !info.options.iter().any(|opt| opt == &selected)
            {
                return Err(PtydError::InvalidParams(
                    "selected value is not in pending approval options".into(),
                ));
            }
            Ok(json!({
                "type": "extension_ui_response",
                "id": pi_request_id,
                "value": selected,
            }))
        }
        (
            ApprovalMethod::Select | ApprovalMethod::Input | ApprovalMethod::Editor,
            ApprovalDecision::Allow,
        ) => Err(PtydError::InvalidParams(
            "select/input/editor approval requires decision 'value' or 'deny'".into(),
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct HelperUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_pct: Option<f64>,
}

impl HelperUsage {
    fn is_empty(&self) -> bool {
        self.tokens.is_none() && self.cost.is_none() && self.context_pct.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
struct TurnReply {
    reply: String,
    usage: Option<HelperUsage>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Start {
        turn: Turn,
    },
    Result {
        id: u64,
    },
    Cancel {
        id: u64,
    },
    Approve {
        id: u64,
        approval_id: String,
        decision: ApprovalDecision,
        #[serde(default)]
        value: Option<String>,
    },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    agent: String,
    prompt: String,
    cwd: PathBuf,
    #[serde(default)]
    workspace_summary: String,
    timeout_ms: Option<u64>,
}
struct Job {
    id: u64,
    agent: Kind,
    cancel: Arc<AtomicBool>,
    approval: TurnApprovalHandle,
    worker: Option<thread::JoinHandle<Result<TurnReply, String>>>,
    outcome: Option<Result<TurnReply, String>>,
}
impl Job {
    fn collect(&mut self) {
        if self.worker.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(h) = self.worker.take() {
                self.outcome = Some(
                    h.join()
                        .unwrap_or_else(|_| Err("Helper worker stopped unexpectedly".into())),
                );
                self.approval.clear_pending_on_exit();
            }
        }
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.approval.wake();
        if self.worker.take().is_some_and(|h| h.join().is_err()) {
            eprintln!("Helper worker stopped unexpectedly");
        }
    }
}

#[derive(Default)]
pub(crate) struct Helpers {
    pub(crate) search: Option<OsString>,
    jobs: VecDeque<Job>,
    next: u64,
    approvals_revision: Arc<AtomicU64>,
    last_published_approvals_revision: u64,
}
impl Helpers {
    #[cfg(test)]
    pub(crate) fn dispatch(&mut self, input: Value) -> Result<Map<String, Value>, PtydError> {
        self.dispatch_with_caller(input, i32::try_from(std::process::id()).ok())
    }

    pub(crate) fn dispatch_with_caller(
        &mut self,
        input: Value,
        caller_pid: Option<i32>,
    ) -> Result<Map<String, Value>, PtydError> {
        let op: Operation =
            serde_json::from_value(input).map_err(|e| PtydError::InvalidParams(e.to_string()))?;
        let (id, cancel) = match op {
            Operation::Start { turn } => (self.start(turn)?, false),
            Operation::Result { id } => (id, false),
            Operation::Cancel { id } => (id, true),
            Operation::Approve {
                id,
                approval_id,
                decision,
                value,
            } => {
                if !is_valid_approval_id(&approval_id) {
                    return Err(PtydError::InvalidParams(
                        "invalid approval_id: expected apr_<16..64 lowercase hex>".into(),
                    ));
                }
                let Some(pid) = caller_pid else {
                    return Err(PtydError::PtyAncestryDenied(
                        "missing kernel-verified caller_pid for op: approve".into(),
                    ));
                };
                // Reject callers belonging to ANY active helper turn's process group (prevents
                // cross-turn collusion between concurrent helper processes).
                for active in &mut self.jobs {
                    active.collect();
                    if active.outcome.is_none() {
                        if let Some(pgid) = active.approval.child_pgid() {
                            if is_caller_in_helper_group(pid, pgid) {
                                return Err(PtydError::PtyAncestryDenied(
                                    "caller inside an active helper process group cannot approve"
                                        .into(),
                                ));
                            }
                        }
                    }
                }
                let job = self
                    .jobs
                    .iter_mut()
                    .find(|j| j.id == id)
                    .ok_or_else(|| PtydError::NotFound("Unknown helper turn".into()))?;
                job.collect();
                job.approval
                    .resolve_from_caller(&approval_id, decision, value, Some(pid))?;
                return Ok(Map::from_iter([
                    ("id".into(), json!(job.id)),
                    ("agent".into(), json!(job.agent.program())),
                    ("approval_id".into(), json!(approval_id)),
                    ("decision".into(), json!(decision.as_str())),
                    ("resolved".into(), json!(true)),
                    ("done".into(), json!(job.outcome.is_some())),
                ]));
            }
        };
        let job = self
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
            .ok_or_else(|| PtydError::NotFound("Unknown helper turn".into()))?;
        job.collect();
        if cancel {
            job.cancel.store(true, Ordering::Release);
            job.approval.wake();
        }
        let mut response = Map::from_iter([
            ("id".into(), json!(job.id)),
            ("agent".into(), json!(job.agent.program())),
            ("done".into(), json!(job.outcome.is_some())),
        ]);
        if job.outcome.is_none() {
            if let Some(pending) = job.approval.pending_snapshot() {
                if let Ok(value) = serde_json::to_value(&pending) {
                    response.insert("pending_approval".into(), value);
                }
            }
        }
        match &job.outcome {
            Some(Ok(turn_reply)) => {
                response.insert("reply".into(), json!(turn_reply.reply));
                if let Some(usage) = &turn_reply.usage {
                    if let Ok(value) = serde_json::to_value(usage) {
                        response.insert("usage".into(), value);
                    }
                }
            }
            Some(Err(error)) => {
                response.insert("error".into(), json!(error));
            }
            None => {}
        }
        Ok(response)
    }

    pub(crate) fn build_approvals_projection(&self) -> (SummaryState, Map<String, Value>) {
        let raw_approvals: Vec<PendingApproval> = self
            .jobs
            .iter()
            .filter(|job| job.outcome.is_none())
            .filter_map(|job| job.approval.pending_snapshot())
            .collect();
        let summary_state = if raw_approvals.is_empty() {
            SummaryState::Idle
        } else {
            SummaryState::Alert
        };
        let count = raw_approvals.len();
        // Reserve room for `{"approvals":[],"count":N}` wrapper so encoded payload strictly
        // fits inside `owo_ctl::MAX_STATE_PAYLOAD_BYTES` (4 KiB) even with 4 concurrent turns.
        let per_item_budget = if count == 0 {
            MAX_STATE_PAYLOAD_BYTES
        } else {
            MAX_STATE_PAYLOAD_BYTES
                .saturating_sub(64)
                .saturating_div(count)
                .saturating_sub(4)
        };
        let mut approvals: Vec<PendingApproval> = raw_approvals
            .iter()
            .map(|a| fit_approval_to_budget(a, per_item_budget))
            .collect();
        let mut payload = Map::new();
        loop {
            payload.clear();
            payload.insert(
                "approvals".into(),
                serde_json::to_value(&approvals).unwrap_or_else(|_| Value::Array(Vec::new())),
            );
            payload.insert("count".into(), json!(count));
            let fits = serde_json::to_vec(&payload)
                .is_ok_and(|bytes| bytes.len() <= MAX_STATE_PAYLOAD_BYTES);
            if fits || approvals.is_empty() {
                break;
            }
            approvals.pop();
        }
        (summary_state, payload)
    }

    pub(crate) fn take_approval_updates(&mut self) -> Option<HelperApprovalUpdates> {
        let mut events = Vec::new();
        for job in &mut self.jobs {
            job.collect();
            for pending in job.approval.drain_unemitted_events() {
                let bounded = fit_approval_to_budget(&pending, MAX_EVENT_PAYLOAD_BYTES);
                if let Ok(Value::Object(map)) = serde_json::to_value(&bounded) {
                    events.push(map);
                }
            }
        }
        let rev = self.approvals_revision.load(Ordering::Acquire);
        if rev == self.last_published_approvals_revision && events.is_empty() {
            return None;
        }
        self.last_published_approvals_revision = rev;
        let (summary_state, state_payload) = self.build_approvals_projection();
        Some(HelperApprovalUpdates {
            events,
            summary_state,
            state_payload,
        })
    }

    fn start(&mut self, turn: Turn) -> Result<u64, PtydError> {
        let timeout = turn.timeout_ms.unwrap_or(90000);
        if !(1_000..=300_000).contains(&timeout)
            || turn.prompt.trim().is_empty()
            || !turn.cwd.is_absolute()
            || !turn.cwd.is_dir()
        {
            return Err(PtydError::InvalidParams(
                "Expected a prompt, absolute workspace directory and 1000 to 300000 ms timeout"
                    .into(),
            ));
        }
        let search = self.search.clone().or_else(|| std::env::var_os("PATH"));
        let (agent, bin) = resolve_helper_agent(&turn.agent, search.as_deref())?;
        for j in &mut self.jobs {
            j.collect();
        }
        if self.jobs.iter().filter(|j| j.worker.is_some()).count() >= 4 {
            return Err(PtydError::InvalidParams(
                "Four helpers are active. Wait for a turn or cancel it.".into(),
            ));
        }
        let id = self
            .next
            .checked_add(1)
            .ok_or_else(|| PtydError::InvalidParams("Turn limit reached".into()))?;
        let request = HelperAgentRequest {
            request_id: id,
            cwd: turn.cwd,
            prompt: turn.prompt,
            workspace_summary: turn.workspace_summary,
        };
        let timeout = Duration::from_millis(timeout);
        let driver: BackendDriver = agent.transport();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let wake = match driver {
            BackendDriver::PiRpc => Some(WakePipe::new().map_err(|source| PtydError::Io {
                context: "Create helper approval wake pipe".into(),
                source,
            })?),
            BackendDriver::PlainTextCli => None,
        };
        let approval = TurnApprovalHandle::new(Arc::clone(&self.approvals_revision), wake);
        let worker_approval = approval.clone();
        let worker = thread::Builder::new()
            .name("ptyd-helper".into())
            .spawn(move || {
                let prompt = format_helper_agent_prompt(&request);
                let (label, args) = build_helper_agent_argv(agent, &prompt, None, timeout);
                let mut command = Command::new(bin);
                command
                    .args(args)
                    .current_dir(request.cwd)
                    .process_group(0)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let outcome = match driver {
                    BackendDriver::PlainTextCli => {
                        command.stdin(Stdio::null());
                        run(&mut command, timeout, &stop).map(|reply| TurnReply {
                            reply,
                            usage: None,
                        })
                    }
                    BackendDriver::PiRpc => {
                        command.stdin(Stdio::piped());
                        run_pi_rpc(&mut command, &prompt, id, timeout, &stop, &worker_approval)
                    }
                };
                outcome.map_err(|e| format!("{label} {e}"))
            })
            .map_err(|source| PtydError::Io {
                context: "Start helper worker".into(),
                source,
            })?;
        self.next = id;
        if self.jobs.len() >= 16 {
            if let Some(i) = self.jobs.iter().position(|j| j.outcome.is_some()) {
                self.jobs.remove(i);
            }
        }
        self.jobs.push_back(Job {
            id,
            agent,
            cancel,
            approval,
            worker: Some(worker),
            outcome: None,
        });
        Ok(id)
    }
}

fn resolve_helper_agent(
    requested: &str,
    search: Option<&OsStr>,
) -> Result<(Kind, PathBuf), PtydError> {
    let trimmed = requested.trim();
    let auto = trimmed.eq_ignore_ascii_case("auto");
    let forced = if auto { None } else { Kind::parse_cli(trimmed) };
    Kind::CLI_AUTO_ORDER
        .into_iter()
        .filter(|k| auto || forced == Some(*k))
        .find_map(|k| find_executable_in_path(k.program(), search).map(|p| (k, p)))
        .ok_or_else(|| {
            PtydError::InvalidParams(
                "No matching helper CLI. Install agy, claude, codex or pi on the PTY host.".into(),
            )
        })
}

fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    // SAFETY: borrowed handles outlive both fcntl calls and no ownership changes.
    unsafe {
        let flags = libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

// Limit each drain so noisy agents cannot prevent timeout or cancellation.
fn drain(pipe: &mut impl Read, out: &mut Vec<u8>) -> io::Result<()> {
    let mut buf = [0_u8; 8192];
    for _ in 0..16 {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n.min(65536 - out.len())]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn run(command: &mut Command, timeout: Duration, stop: &AtomicBool) -> io::Result<String> {
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn()?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let result = (|| {
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing stdout"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("Missing stderr"))?;
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(io::Error::other("cancelled"));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!("timed out after {timeout:?}")));
            }
            drain(&mut stdout, &mut out)?;
            drain(&mut stderr, &mut err)?;
            if let Some(status) = child.try_wait()? {
                drain(&mut stdout, &mut out)?;
                drain(&mut stderr, &mut err)?;
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(20));
        }
    })();
    let status = match result {
        Ok(status) => status,
        Err(e) => {
            if child.try_wait()?.is_none() {
                let pid = i32::try_from(child.id()).map_err(io::Error::other)?;
                // SAFETY: process_group(0) made this unreaped child its own group leader.
                if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
                    child.kill()?;
                }
                child.wait()?;
            }
            return Err(e);
        }
    };
    let text = String::from_utf8_lossy(&out);
    if !status.success() {
        let detail = String::from_utf8_lossy(&err);
        let line = detail
            .lines()
            .chain(text.lines())
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("no error output");
        let code = status
            .code()
            .map_or_else(|| "signal".to_owned(), |code| code.to_string());
        return Err(io::Error::other(format!("exited ({code}): {line}")));
    }
    if text.trim().is_empty() {
        return Err(io::Error::other("returned an empty reply"));
    }
    Ok(text.trim().to_owned())
}

/// Splits raw stdout byte chunks strictly on `0x0A` (LF) boundaries with a hard frame cap.
struct LfFramer {
    buf: Vec<u8>,
    max_frame_bytes: usize,
}

impl LfFramer {
    fn new(max_frame_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_frame_bytes,
        }
    }

    fn push(&mut self, mut chunk: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        let mut frames = Vec::new();
        while !chunk.is_empty() {
            if let Some(pos) = chunk.iter().position(|&b| b == 0x0A) {
                let frame_len = self.buf.len().saturating_add(pos);
                if frame_len > self.max_frame_bytes {
                    self.buf.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("rpc frame exceeded {} byte limit", self.max_frame_bytes),
                    ));
                }
                self.buf.extend_from_slice(&chunk[..pos]);
                frames.push(std::mem::take(&mut self.buf));
                chunk = &chunk[pos + 1..];
            } else {
                let buffered_len = self.buf.len().saturating_add(chunk.len());
                if buffered_len > self.max_frame_bytes {
                    self.buf.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("rpc frame exceeded {} byte limit", self.max_frame_bytes),
                    ));
                }
                self.buf.extend_from_slice(chunk);
                break;
            }
        }
        Ok(frames)
    }

    fn finish(&mut self) -> Option<Vec<u8>> {
        if self.buf.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.buf))
        }
    }
}

/// Fixed-capacity byte buffer that retains only the newest `cap` bytes of stderr.
struct TailBuffer {
    buf: Vec<u8>,
    cap: usize,
}

impl TailBuffer {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if self.cap == 0 || bytes.is_empty() {
            return;
        }
        if bytes.len() >= self.cap {
            self.buf.clear();
            self.buf.extend_from_slice(&bytes[bytes.len() - self.cap..]);
            return;
        }
        let overflow = self
            .buf
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(self.cap);
        if overflow > 0 {
            self.buf.drain(..overflow);
        }
        self.buf.extend_from_slice(bytes);
    }

    fn to_lossy_string(&self) -> String {
        String::from_utf8_lossy(&self.buf).into_owned()
    }
}

#[derive(Default)]
struct PiRpcParser {
    completed_messages: Vec<String>,
    current_message_deltas: String,
    completed_bytes: usize,
    settled: bool,
    stats_received: bool,
    usage: Option<HelperUsage>,
    fatal_error: Option<String>,
    assistant_error: Option<String>,
    pending_ui_requests: VecDeque<RawExtensionUiRequest>,
}

impl PiRpcParser {
    fn check_reply_budget(&mut self, added_bytes: usize) -> bool {
        let total = self
            .completed_bytes
            .saturating_add(self.current_message_deltas.len())
            .saturating_add(added_bytes);
        if total > PI_RPC_MAX_REPLY_BYTES {
            self.fatal_error = Some(format!(
                "rpc reply exceeded {PI_RPC_MAX_REPLY_BYTES} byte limit"
            ));
            return false;
        }
        true
    }

    fn push_completed(&mut self, text: String) {
        if self.check_reply_budget(text.len()) {
            self.completed_bytes = self.completed_bytes.saturating_add(text.len());
            self.completed_messages.push(text);
        }
    }

    fn ingest_frame(&mut self, frame: &[u8]) {
        if frame.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Ok(value) = serde_json::from_slice::<Value>(frame) else {
            return;
        };
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            return;
        };
        match kind {
            "message_start" => {
                if value
                    .get("message")
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    == Some("assistant")
                    && !self.current_message_deltas.is_empty()
                {
                    let flushed = std::mem::take(&mut self.current_message_deltas);
                    self.push_completed(flushed);
                }
            }
            "message_update" => {
                if let Some(event) = value.get("assistantMessageEvent") {
                    match event.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                                if self.check_reply_budget(delta.len()) {
                                    self.current_message_deltas.push_str(delta);
                                }
                            }
                        }
                        Some("error") => {
                            let detail = event
                                .get("error")
                                .and_then(|e| e.get("errorMessage").or(Some(e)))
                                .and_then(Value::as_str)
                                .or_else(|| event.get("reason").and_then(Value::as_str))
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            if let Some(detail) = detail {
                                self.assistant_error = Some(detail.to_owned());
                            }
                        }
                        _ => {}
                    }
                } else if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    if self.check_reply_budget(delta.len()) {
                        self.current_message_deltas.push_str(delta);
                    }
                }
            }
            "message_end" => {
                let Some(message) = value.get("message") else {
                    return;
                };
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    return;
                }
                if let Some(err) = message
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.assistant_error = Some(err.to_owned());
                } else if message.get("stopReason").and_then(Value::as_str) != Some("error") {
                    // A clean finalized assistant message supersedes any earlier retried error.
                    self.assistant_error = None;
                }
                let extracted = extract_assistant_content_text(message.get("content"));
                let streamed = std::mem::take(&mut self.current_message_deltas);
                if !extracted.is_empty() {
                    self.push_completed(extracted);
                } else if !streamed.is_empty() {
                    self.push_completed(streamed);
                }
            }
            "agent_settled" | "agent_end" => {
                self.settled = true;
            }
            "response" => {
                let command = value.get("command").and_then(Value::as_str);
                let success = value
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match command {
                    Some("prompt") if !success => {
                        let err = value
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("prompt command failed");
                        self.fatal_error = Some(err.to_owned());
                    }
                    Some("get_session_stats") => {
                        self.stats_received = true;
                        if success {
                            if let Some(data) = value.get("data") {
                                self.usage = parse_session_stats_usage(data);
                            }
                        }
                    }
                    _ => {}
                }
            }
            "extension_ui_request" => {
                if let Some(req) = parse_extension_ui_request(&value) {
                    self.pending_ui_requests.push_back(req);
                }
            }
            _ => {}
        }
    }

    fn final_reply(&self) -> String {
        let mut parts: Vec<&str> = self
            .completed_messages
            .iter()
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .collect();
        if !self.current_message_deltas.trim().is_empty() {
            parts.push(self.current_message_deltas.as_str());
        }
        parts.join("\n\n").trim().to_owned()
    }
}

fn parse_extension_ui_request(value: &Value) -> Option<RawExtensionUiRequest> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 256)?
        .to_owned();
    let method = value
        .get("method")
        .and_then(Value::as_str)
        .and_then(ApprovalMethod::parse)?;
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .map(|s| sanitize_approval_text(s, APPROVAL_MAX_TITLE_BYTES, false))
        .unwrap_or_default();
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .map(|s| sanitize_approval_text(s, APPROVAL_MAX_MESSAGE_BYTES, true))
        .unwrap_or_default();
    let options = value
        .get("options")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| sanitize_approval_text(s, APPROVAL_MAX_OPTION_BYTES, false))
                .filter(|s| !s.is_empty())
                .take(APPROVAL_MAX_OPTIONS)
                .collect()
        })
        .unwrap_or_default();
    let placeholder = value
        .get("placeholder")
        .and_then(Value::as_str)
        .map(|s| sanitize_approval_text(s, APPROVAL_MAX_PLACEHOLDER_BYTES, false))
        .filter(|s| !s.is_empty());
    let prefill = value
        .get("prefill")
        .and_then(Value::as_str)
        .map(|s| {
            sanitize_approval_text(
                s,
                APPROVAL_MAX_PREFILL_BYTES,
                method == ApprovalMethod::Editor,
            )
        })
        .filter(|s| !s.is_empty());
    let timeout_ms = value.get("timeout").and_then(Value::as_u64);
    Some(RawExtensionUiRequest {
        id,
        method,
        title,
        message,
        options,
        placeholder,
        prefill,
        timeout_ms,
    })
}

fn extract_assistant_content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => {
            let mut out = String::new();
            for item in items {
                match item {
                    Value::String(text) => out.push_str(text),
                    Value::Object(obj)
                        if obj.get("type").and_then(Value::as_str) == Some("text") =>
                    {
                        if let Some(text) = obj.get("text").and_then(Value::as_str) {
                            out.push_str(text);
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn parse_session_stats_usage(data: &Value) -> Option<HelperUsage> {
    let tokens = data.get("tokens").and_then(|t| {
        t.as_u64()
            .or_else(|| t.get("total").and_then(Value::as_u64))
            .or_else(|| {
                let input = t.get("input").and_then(Value::as_u64);
                let output = t.get("output").and_then(Value::as_u64);
                let cache_read = t.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
                let cache_write = t.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
                match (input, output) {
                    (None, None) => None,
                    _ => Some(
                        input
                            .unwrap_or(0)
                            .saturating_add(output.unwrap_or(0))
                            .saturating_add(cache_read)
                            .saturating_add(cache_write),
                    ),
                }
            })
    });
    let cost = data
        .get("cost")
        .and_then(|c| {
            c.as_f64()
                .or_else(|| c.get("total").and_then(Value::as_f64))
        })
        .filter(|v| v.is_finite());
    let context_pct = data
        .get("contextUsage")
        .and_then(|cu| {
            cu.get("percent").and_then(Value::as_f64).or_else(|| {
                let used = cu.get("tokens").and_then(Value::as_f64)?;
                let window = cu.get("contextWindow").and_then(Value::as_f64)?;
                if window > 0.0 {
                    Some((used / window) * 100.0)
                } else {
                    None
                }
            })
        })
        .or_else(|| data.get("context_pct").and_then(Value::as_f64))
        .filter(|v| v.is_finite());
    let usage = HelperUsage {
        tokens,
        cost,
        context_pct,
    };
    (!usage.is_empty()).then_some(usage)
}

fn encode_rpc_command(payload: &Value) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    // Invariant: strict LF (0x0A) frame terminator, never CRLF.
    bytes.push(0x0A);
    Ok(bytes)
}

enum WriteOutcome {
    Written,
    BrokenPipe,
}

struct ChildGuard {
    child: Child,
    reaped: Option<ExitStatus>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: None,
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.reaped {
            return Ok(Some(status));
        }
        if let Some(status) = self.child.try_wait()? {
            self.reaped = Some(status);
            return Ok(Some(status));
        }
        Ok(None)
    }

    fn kill_group_and_reap(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.try_wait()? {
            return Ok(status);
        }
        let pid = i32::try_from(self.child.id()).map_err(io::Error::other)?;
        // SAFETY: process_group(0) made this unreaped child its own group leader.
        if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                let _ = self.child.kill();
            }
        }
        let status = self.child.wait()?;
        self.reaped = Some(status);
        Ok(status)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.reaped.is_none() {
            let _ = self.kill_group_and_reap();
        }
    }
}

struct PiRpcSession {
    guard: ChildGuard,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    stderr: ChildStderr,
    stdout_eof: bool,
    stderr_eof: bool,
    framer: LfFramer,
    parser: PiRpcParser,
    stderr_tail: TailBuffer,
}

impl PiRpcSession {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        let mut guard = ChildGuard::new(command.spawn()?);
        let stdin = guard
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Missing stdin"))?;
        let stdout = guard
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing stdout"))?;
        let stderr = guard
            .child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("Missing stderr"))?;
        nonblocking(&stdin)?;
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        Ok(Self {
            guard,
            stdin: Some(stdin),
            stdout,
            stderr,
            stdout_eof: false,
            stderr_eof: false,
            framer: LfFramer::new(PI_RPC_MAX_FRAME_BYTES),
            parser: PiRpcParser::default(),
            stderr_tail: TailBuffer::new(PI_RPC_STDERR_TAIL_BYTES),
        })
    }

    fn drain_stdout(&mut self) -> io::Result<usize> {
        if self.stdout_eof {
            return Ok(0);
        }
        let mut buf = [0_u8; 8192];
        let mut reads = 0;
        let mut total = 0;
        while reads < 64 {
            match self.stdout.read(&mut buf) {
                Ok(0) => {
                    self.stdout_eof = true;
                    if let Some(trailing) = self.framer.finish() {
                        self.parser.ingest_frame(&trailing);
                    }
                    break;
                }
                Ok(n) => {
                    reads += 1;
                    total += n;
                    let frames = self.framer.push(&buf[..n])?;
                    for frame in frames {
                        self.parser.ingest_frame(&frame);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(total)
    }

    fn drain_stderr(&mut self) -> io::Result<usize> {
        if self.stderr_eof {
            return Ok(0);
        }
        let mut buf = [0_u8; 8192];
        let mut reads = 0;
        let mut total = 0;
        while reads < 32 {
            match self.stderr.read(&mut buf) {
                Ok(0) => {
                    self.stderr_eof = true;
                    break;
                }
                Ok(n) => {
                    reads += 1;
                    total += n;
                    self.stderr_tail.push(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(total)
    }

    fn drain_all_after_exit(&mut self) -> io::Result<()> {
        while !self.stdout_eof && self.drain_stdout()? > 0 {}
        while !self.stderr_eof && self.drain_stderr().unwrap_or(0) > 0 {}
        Ok(())
    }

    fn poll(&self, timeout: Duration, watch_stdin: bool, wake_fd: libc::c_int) -> io::Result<()> {
        let stdin_fd = if watch_stdin {
            self.stdin.as_ref().map(AsRawFd::as_raw_fd).unwrap_or(-1)
        } else {
            -1
        };
        let mut fds = [
            libc::pollfd {
                fd: if self.stdout_eof {
                    -1
                } else {
                    self.stdout.as_raw_fd()
                },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if self.stderr_eof {
                    -1
                } else {
                    self.stderr.as_raw_fd()
                },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLOUT,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if fds.iter().all(|p| p.fd < 0) {
            thread::sleep(timeout.min(Duration::from_millis(10)));
            return Ok(());
        }
        // Clamp non-zero remaining time to >=1 ms so sub-ms deadlines never busy-spin poll(..., 0).
        let timeout_ms = if timeout.is_zero() {
            0
        } else {
            i32::try_from(timeout.as_millis().clamp(1, 10)).unwrap_or(10)
        };
        // SAFETY: `fds` is a valid stack array of length 4 for the duration of `poll`.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 4, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
        Ok(())
    }

    fn write_command(
        &mut self,
        payload: &Value,
        deadline: Instant,
        check_stop: Option<&AtomicBool>,
    ) -> io::Result<WriteOutcome> {
        let bytes = encode_rpc_command(payload)?;
        let mut written = 0;
        while written < bytes.len() {
            if check_stop.is_some_and(|stop| stop.load(Ordering::Acquire)) {
                return Err(io::Error::other("cancelled"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::other("timed out writing rpc command"));
            }
            let Some(child_stdin) = self.stdin.as_mut() else {
                return Ok(WriteOutcome::BrokenPipe);
            };
            match child_stdin.write(&bytes[written..]) {
                Ok(0) => return Ok(WriteOutcome::BrokenPipe),
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                    return Ok(WriteOutcome::BrokenPipe);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // Drain stdout/stderr while blocked on stdin to prevent pipe-buffer deadlock.
                    self.drain_stdout()?;
                    if self.drain_stderr().is_err() {
                        self.stderr_eof = true;
                    }
                    self.poll(remaining, true, -1)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(WriteOutcome::Written)
    }

    fn drain_until(&mut self, deadline: Instant, mut done: impl FnMut(&mut Self) -> bool) {
        while Instant::now() < deadline {
            if done(self) {
                break;
            }
            if self.drain_stdout().is_err() {
                self.stdout_eof = true;
                break;
            }
            if self.drain_stderr().is_err() {
                self.stderr_eof = true;
            }
            if done(self) {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if self.poll(remaining, false, -1).is_err() {
                break;
            }
        }
    }

    fn abort_and_reap(&mut self) {
        let grace_deadline = Instant::now() + PI_RPC_GRACE_TIMEOUT;
        let _ = self.write_command(&json!({ "type": "abort" }), grace_deadline, None);
        self.drain_until(grace_deadline, |s| {
            s.parser.settled || matches!(s.guard.try_wait(), Ok(Some(_)))
        });
        drop(self.stdin.take());
        if self.parser.settled {
            let exit_deadline = Instant::now() + PI_RPC_SETTLED_EXIT_GRACE;
            while Instant::now() < exit_deadline {
                if matches!(self.guard.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        let _ = self.guard.kill_group_and_reap();
    }

    fn fetch_session_stats(&mut self, stop: &AtomicBool) {
        let stats_deadline = Instant::now() + PI_RPC_GRACE_TIMEOUT;
        if !matches!(
            self.write_command(
                &json!({ "type": "get_session_stats" }),
                stats_deadline,
                Some(stop),
            ),
            Ok(WriteOutcome::Written)
        ) {
            return;
        }
        // Do not stop on try_wait(): a fast-exiting child can exit before buffered stdout drains.
        self.drain_until(stats_deadline, |s| {
            stop.load(Ordering::Acquire) || s.parser.stats_received || s.stdout_eof
        });
    }
}

fn format_exit_error(
    status: ExitStatus,
    stderr_tail: &TailBuffer,
    parser: &PiRpcParser,
) -> io::Error {
    let stderr_text = stderr_tail.to_lossy_string();
    let line = stderr_text
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .or(parser.fatal_error.as_deref())
        .or(parser.assistant_error.as_deref())
        .unwrap_or("no error output");
    let code = status
        .code()
        .map_or_else(|| "signal".to_owned(), |code| code.to_string());
    io::Error::other(format!("exited ({code}): {line}"))
}

fn run_pi_rpc(
    command: &mut Command,
    prompt: &str,
    turn_id: u64,
    timeout: Duration,
    stop: &AtomicBool,
    approval: &TurnApprovalHandle,
) -> io::Result<TurnReply> {
    let _exit_guard = ApprovalExitGuard {
        handle: approval.clone(),
    };
    let deadline = Instant::now() + timeout;
    let mut session = PiRpcSession::spawn(command)?;
    if let Ok(pgid) = i32::try_from(session.guard.child.id()) {
        approval.set_child_pgid(pgid);
    }

    if let Err(err) = session.write_command(
        &json!({ "type": "prompt", "message": prompt }),
        deadline,
        Some(stop),
    ) {
        // Avoid writing `abort` onto a partial/full prompt frame; close stdin and reap directly.
        drop(session.stdin.take());
        let _ = session.guard.kill_group_and_reap();
        return Err(err);
    }

    let mut natural_exit = None;
    loop {
        approval.drain_wake();
        let abort_reason = if stop.load(Ordering::Acquire) {
            Some("cancelled".to_owned())
        } else if Instant::now() >= deadline {
            Some(format!("timed out after {timeout:?}"))
        } else {
            None
        };
        if let Some(reason) = abort_reason {
            if let Some(cancel_frame) = approval.cancel_pending_fail_closed() {
                let _ = session.write_command(
                    &cancel_frame,
                    Instant::now() + PI_RPC_GRACE_TIMEOUT,
                    None,
                );
            }
            session.abort_and_reap();
            return Err(io::Error::other(reason));
        }

        if let Err(err) = session.drain_stdout() {
            drop(session.stdin.take());
            let _ = session.guard.kill_group_and_reap();
            return Err(err);
        }
        if session.drain_stderr().is_err() {
            session.stderr_eof = true;
        }

        while let Some(req) = session.parser.pending_ui_requests.pop_front() {
            approval.register_request(turn_id, req, deadline);
        }
        approval.expire_if_due(Instant::now());
        for resp in approval.take_queued_responses() {
            // Always grant a bounded grace window so fail-closed writes never drop right at deadline.
            let write_deadline = Instant::now() + PI_RPC_GRACE_TIMEOUT;
            if let Err(err) = session.write_command(&resp, write_deadline, None) {
                drop(session.stdin.take());
                let _ = session.guard.kill_group_and_reap();
                return Err(err);
            }
        }

        if session.parser.fatal_error.is_some() || session.parser.settled {
            break;
        }

        if let Some(status) = session.guard.try_wait()? {
            session.drain_all_after_exit()?;
            natural_exit = Some(status);
            break;
        }

        let now = Instant::now();
        let next_wakeup = approval
            .next_deadline()
            .map_or(deadline, |d| d.min(deadline));
        let remaining = next_wakeup.saturating_duration_since(now);
        if remaining.is_zero() {
            continue;
        }
        session.poll(remaining, false, approval.wake_rx_fd())?;
    }

    if let Some(fatal) = session.parser.fatal_error.take() {
        drop(session.stdin.take());
        let _ = session.guard.kill_group_and_reap();
        return Err(io::Error::other(fatal));
    }

    if session.parser.settled {
        session.fetch_session_stats(stop);
        drop(session.stdin.take());
        let reap_deadline = Instant::now() + PI_RPC_GRACE_TIMEOUT;
        session.drain_until(reap_deadline, |s| {
            matches!(s.guard.try_wait(), Ok(Some(_)))
        });
        if let Ok(Some(status)) = session.guard.try_wait() {
            natural_exit = Some(status);
        } else {
            let _ = session.guard.kill_group_and_reap();
        }
    } else if let Some(status) = natural_exit {
        drop(session.stdin.take());
        if !status.success() {
            return Err(format_exit_error(
                status,
                &session.stderr_tail,
                &session.parser,
            ));
        }
    }

    if let Some(err) = session.parser.assistant_error.take() {
        return Err(io::Error::other(err));
    }

    let reply = session.parser.final_reply();
    if reply.is_empty() {
        if let Some(status) = natural_exit.filter(|s| !s.success()) {
            return Err(format_exit_error(
                status,
                &session.stderr_tail,
                &session.parser,
            ));
        }
        return Err(io::Error::other("returned an empty reply"));
    }
    Ok(TurnReply {
        reply,
        usage: session.parser.usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture(path: &std::path::Path, timeout: Duration) -> Result<String, String> {
        run(
            Command::new(path)
                .process_group(0)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
            timeout,
            &AtomicBool::new(false),
        )
        .map_err(|e| e.to_string())
    }

    fn wait_for_turn(
        helpers: &mut Helpers,
        id: u64,
        timeout: Duration,
    ) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
        let deadline = Instant::now() + timeout;
        loop {
            let res = helpers.dispatch(json!({ "op": "result", "id": id }))?;
            if res.get("done").and_then(Value::as_bool) == Some(true) {
                return Ok(res);
            }
            if Instant::now() >= deadline {
                return Err(format!("timed out waiting for turn {id}").into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn temp_test_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "owo_ptyd_472_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn write_exec(path: &std::path::Path, content: &str) -> Result<(), Box<dyn std::error::Error>> {
        std::fs::write(path, content)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    #[test]
    fn lf_framer_splits_strictly_on_0x0a_and_caps_at_1mib(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut framer = LfFramer::new(PI_RPC_MAX_FRAME_BYTES);
        // Unicode line separators (U+2028, U+2029) and CR must never split frames.
        let line1 = "{\"a\":\"x\u{2028}y\u{2029}z\r\"}\n";
        let line2 = "{\"b\":2}\n";
        let combined = format!("{line1}{line2}");
        let mut collected = Vec::new();
        for b in combined.as_bytes() {
            collected.extend(framer.push(std::slice::from_ref(b))?);
        }
        assert_eq!(collected.len(), 2);
        assert_eq!(collected[0], &line1.as_bytes()[..line1.len() - 1]);
        assert_eq!(collected[1], &line2.as_bytes()[..line2.len() - 1]);

        // Multi-frame single chunk.
        let multi = framer.push(b"one\ntwo\nthree")?;
        assert_eq!(multi, vec![b"one".to_vec(), b"two".to_vec()]);
        assert_eq!(framer.finish(), Some(b"three".to_vec()));

        // Exact 1 MiB frame succeeds.
        let mut exact_framer = LfFramer::new(PI_RPC_MAX_FRAME_BYTES);
        let exact = vec![b'a'; PI_RPC_MAX_FRAME_BYTES];
        assert!(exact_framer.push(&exact)?.is_empty());
        let done = exact_framer.push(b"\n")?;
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].len(), PI_RPC_MAX_FRAME_BYTES);

        // 1 MiB + 1 byte without newline fails fast.
        let mut over_framer = LfFramer::new(PI_RPC_MAX_FRAME_BYTES);
        assert!(over_framer.push(&vec![b'x'; PI_RPC_MAX_FRAME_BYTES])?.is_empty());
        let err = over_framer
            .push(b"y")
            .err()
            .ok_or("expected >1 MiB frame error")?;
        assert!(err.to_string().contains("exceeded"));

        // 1 MiB + 1 byte terminated by LF also fails fast.
        let mut over_lf = LfFramer::new(PI_RPC_MAX_FRAME_BYTES);
        let mut oversized = vec![b'z'; PI_RPC_MAX_FRAME_BYTES + 1];
        oversized.push(0x0A);
        assert!(over_lf.push(&oversized).is_err());
        Ok(())
    }

    #[test]
    fn tail_buffer_retains_newest_8kib() {
        let mut tail = TailBuffer::new(PI_RPC_STDERR_TAIL_BYTES);
        tail.push(&vec![b'A'; 6000]);
        tail.push(&vec![b'B'; 4000]);
        let s = tail.to_lossy_string();
        assert_eq!(s.len(), PI_RPC_STDERR_TAIL_BYTES);
        assert!(s.starts_with(&"A".repeat(4192)));
        assert!(s.ends_with(&"B".repeat(4000)));

        // Single push larger than cap retains exact newest 8 KiB.
        let mut big = vec![b'C'; 10_000];
        big.extend_from_slice(b"TAIL_MARKER");
        tail.push(&big);
        let s2 = tail.to_lossy_string();
        assert_eq!(s2.len(), PI_RPC_STDERR_TAIL_BYTES);
        assert!(s2.ends_with("TAIL_MARKER"));
    }

    #[test]
    fn pi_rpc_parser_deduplicates_deltas_and_parses_usage(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut parser = PiRpcParser::default();
        parser.ingest_frame(b"not json at all");
        parser.ingest_frame(b"");
        parser.ingest_frame(br#"{"type":"message_end","message":{"role":"user","content":"ignored"}}"#);
        parser.ingest_frame(br#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"hel"}}"#);
        parser.ingest_frame(br#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"lo"}}"#);
        parser.ingest_frame(br#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"hello"}]}}"#);
        parser.ingest_frame(br#"{"type":"message_end","message":{"role":"toolResult","content":"ignored tool"}}"#);
        parser.ingest_frame(br#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"world"}}"#);
        parser.ingest_frame(br#"{"type":"agent_settled"}"#);
        parser.ingest_frame(br#"{"type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"input":20,"output":10,"total":30},"cost":0.01,"contextUsage":{"tokens":30,"contextWindow":1000,"percent":3.0}}}"#);

        assert!(parser.settled);
        assert!(parser.stats_received);
        assert_eq!(parser.final_reply(), "hello\n\nworld");
        let usage = parser.usage.as_ref().ok_or("missing parsed usage")?;
        assert_eq!(usage.tokens, Some(30));
        assert_eq!(usage.cost, Some(0.01));
        assert_eq!(usage.context_pct, Some(3.0));

        // Fallback usage shape without `total` or `percent`.
        let fallback = parse_session_stats_usage(&json!({
            "tokens": { "input": 40, "output": 10 },
            "cost": { "total": 0.05 },
            "contextUsage": { "tokens": 50, "contextWindow": 200 }
        }))
        .ok_or("missing fallback usage")?;
        assert_eq!(fallback.tokens, Some(50));
        assert_eq!(fallback.cost, Some(0.05));
        assert_eq!(fallback.context_pct, Some(25.0));

        // Mid-stream nested error is captured even after partial text, and cleared on clean retry.
        let mut err_parser = PiRpcParser::default();
        err_parser.ingest_frame(br#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"partial..."}}"#);
        err_parser.ingest_frame(br#"{"type":"message_update","assistantMessageEvent":{"type":"error","error":{"errorMessage":"rate limit exceeded"}}}"#);
        assert_eq!(
            err_parser.assistant_error.as_deref(),
            Some("rate limit exceeded")
        );
        err_parser.ingest_frame(br#"{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"recovered"}]}}"#);
        assert_eq!(err_parser.assistant_error, None);
        assert_eq!(err_parser.final_reply(), "recovered");

        // Cumulative multi-frame reply cap prevents unbounded memory growth.
        let mut cap_parser = PiRpcParser::default();
        let big_delta = format!(
            r#"{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"{}"}}}}"#,
            "A".repeat(65_536)
        );
        for _ in 0..17 {
            cap_parser.ingest_frame(big_delta.as_bytes());
        }
        assert!(cap_parser
            .fatal_error
            .as_deref()
            .is_some_and(|e| e.contains("exceeded")));
        Ok(())
    }

    #[test]
    fn encode_rpc_command_terminates_strictly_with_lf() -> Result<(), Box<dyn std::error::Error>> {
        let bytes = encode_rpc_command(&json!({
            "type": "prompt",
            "message": "line1\r\nline2\nline3"
        }))?;
        assert_eq!(bytes.last(), Some(&0x0A));
        assert!(!bytes.ends_with(b"\r\n"));
        assert!(!bytes[..bytes.len() - 1].contains(&0x0A));
        assert!(!bytes[..bytes.len() - 1].contains(&0x0D));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_189_cli_subprocess_handles_reply_error_and_timeout(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir =
            std::env::temp_dir().join(format!("owo_ptyd_189_subproc_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;

        let ok_script = dir.join("fake_ok");
        write_exec(&ok_script, "#!/bin/sh\necho \"hello from fake agent\"\n")?;
        let reply = fixture(&ok_script, Duration::from_secs(5))?;
        assert_eq!(reply, "hello from fake agent");

        let err_script = dir.join("fake_err");
        write_exec(&err_script, "#!/bin/sh\necho \"boom detail\" >&2\nexit 2\n")?;
        let err = fixture(&err_script, Duration::from_secs(5))
            .err()
            .ok_or("expected non-zero exit error")?;
        assert!(err.contains("exited (2)"));
        assert!(err.contains("boom detail"));

        let slow_script = dir.join("fake_slow");
        write_exec(&slow_script, "#!/bin/sh\nsleep 5\n")?;
        let timeout_err = fixture(&slow_script, Duration::from_secs(1))
            .err()
            .ok_or("expected timeout error")?;
        assert!(timeout_err.contains("timed out after 1s"));

        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_turn_returns_reply_and_usage() -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_basic")?;
        let fake_pi = dir.join("pi");
        let stdin_capture = dir.join("stdin.raw");
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
if [ "$1" != "--mode" ] || [ "$2" != "rpc" ] || [ "$3" != "--no-session" ]; then
  echo "bad argv: $*" >&2
  exit 2
fi
IFS= read -r line
printf '%s\n' "$line" >> "{capture}"
printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"hello "}}}}\n'
printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"from pi"}}}}\n'
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"hello from pi"}}]}}}}\n'
printf '{{"type":"agent_settled"}}\n'
IFS= read -r stats_req
printf '%s\n' "$stats_req" >> "{capture}"
printf '{{"type":"response","command":"get_session_stats","success":true,"data":{{"tokens":{{"input":10,"output":5,"total":15}},"cost":0.0025,"contextUsage":{{"tokens":15,"contextWindow":1000,"percent":1.5}}}}}}\n'
"#,
                capture = stdin_capture.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "ping",
                "cwd": dir,
                "timeout_ms": 5000
            }
        }))?;
        let id = started
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing turn id")?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        let captured = std::fs::read(&stdin_capture)?;
        assert!(!captured.contains(&0x0D), "stdin contained CR byte");
        let captured_str = String::from_utf8(captured)?;
        let mut lines = captured_str.lines();
        let prompt_cmd: Value = serde_json::from_str(lines.next().ok_or("missing prompt line")?)?;
        assert_eq!(prompt_cmd["type"], "prompt");
        assert!(prompt_cmd["message"]
            .as_str()
            .is_some_and(|m| m.contains("ping")));
        let stats_cmd: Value = serde_json::from_str(lines.next().ok_or("missing stats line")?)?;
        assert_eq!(stats_cmd["type"], "get_session_stats");

        std::fs::remove_dir_all(&dir)?;
        assert_eq!(outcome.get("agent").and_then(Value::as_str), Some("pi"));
        assert_eq!(
            outcome.get("reply").and_then(Value::as_str),
            Some("hello from pi")
        );
        let usage = outcome.get("usage").ok_or("missing usage field")?;
        assert_eq!(usage.get("tokens").and_then(Value::as_u64), Some(15));
        assert_eq!(usage.get("cost").and_then(Value::as_f64), Some(0.0025));
        assert_eq!(usage.get("context_pct").and_then(Value::as_f64), Some(1.5));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_preserves_reply_over_64kib() -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_large")?;
        let fake_pi = dir.join("pi");
        let chunk = "X".repeat(1024);
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
IFS= read -r _prompt
i=0
while [ "$i" -lt 80 ]; do
  printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"{chunk}"}}}}\n'
  i=$((i + 1))
done
printf '{{"type":"agent_settled"}}\n'
IFS= read -r _stats
printf '{{"type":"response","command":"get_session_stats","success":true,"data":{{"tokens":{{"total":81920}},"cost":0.12,"contextUsage":{{"percent":12.5}}}}}}\n'
"#
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "big reply",
                "cwd": dir,
                "timeout_ms": 5000
            }
        }))?;
        let id = started
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing turn id")?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        std::fs::remove_dir_all(&dir)?;
        let reply = outcome
            .get("reply")
            .and_then(Value::as_str)
            .ok_or("missing reply")?;
        assert_eq!(reply.len(), 80 * 1024);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_nonzero_exit_reports_stderr_tail() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = temp_test_dir("pi_err")?;
        let fake_pi = dir.join("pi");
        let pad = "E".repeat(1024);
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
i=0
while [ "$i" -lt 12 ]; do
  printf 'noise-%d-{pad}\n' "$i" >&2
  i=$((i + 1))
done
printf 'fatal pi tail detail\n' >&2
exit 3
"#
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "fail please",
                "cwd": dir,
                "timeout_ms": 5000
            }
        }))?;
        let id = started
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing turn id")?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        std::fs::remove_dir_all(&dir)?;
        let err = outcome
            .get("error")
            .and_then(Value::as_str)
            .ok_or("expected error field")?;
        assert!(err.contains("exited (3)"), "{err}");
        assert!(err.contains("fatal pi tail detail"), "{err}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_partial_text_with_assistant_error_fails(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_partial_err")?;
        let fake_pi = dir.join("pi");
        write_exec(
            &fake_pi,
            r#"#!/bin/sh
IFS= read -r _prompt
printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"partial answer "}}\n'
printf '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"provider rate limit","content":[{"type":"text","text":"partial answer"}]}}\n'
printf '{"type":"agent_settled"}\n'
"#,
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "partial", "cwd": dir, "timeout_ms": 5000 }
        }))?;
        let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        std::fs::remove_dir_all(&dir)?;
        assert!(outcome.get("reply").is_none());
        let err = outcome
            .get("error")
            .and_then(Value::as_str)
            .ok_or("expected assistant error")?;
        assert!(err.contains("provider rate limit"), "{err}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_cancel_sends_graceful_abort() -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_cancel")?;
        let fake_pi = dir.join("pi");
        let started_marker = dir.join("started");
        let abort_marker = dir.join("aborted");
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
IFS= read -r _prompt
printf 'started\n' > "{started}"
while IFS= read -r cmd; do
  case "$cmd" in
    *'"type":"abort"'*)
      printf 'aborted\n' > "{aborted}"
      printf '{{"type":"agent_settled"}}\n'
      exit 0
      ;;
  esac
done
"#,
                started = started_marker.display(),
                aborted = abort_marker.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "slow turn",
                "cwd": dir,
                "timeout_ms": 10000
            }
        }))?;
        let id = started
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing turn id")?;
        let wait_deadline = Instant::now() + Duration::from_secs(3);
        while !started_marker.exists() {
            if Instant::now() >= wait_deadline {
                return Err("fake pi never started".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        helpers.dispatch(json!({ "op": "cancel", "id": id }))?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(3))?;
        let abort_text = std::fs::read_to_string(&abort_marker)?;
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(abort_text.trim(), "aborted");
        assert!(outcome
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| e.contains("cancelled")));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_timeout_escalates_to_sigkill_on_hung_process(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_timeout")?;
        let fake_pi = dir.join("pi");
        let child_pid_file = dir.join("child.pid");
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
trap '' TERM
/bin/sleep 30 &
echo "$!" > "{pid_file}"
wait
"#,
                pid_file = child_pid_file.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "hang forever",
                "cwd": dir,
                "timeout_ms": 1000
            }
        }))?;
        let id = started
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing turn id")?;
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        let err = outcome
            .get("error")
            .and_then(Value::as_str)
            .ok_or("expected timeout error")?;
        assert!(err.contains("timed out after 1s"), "{err}");

        let pid_str = std::fs::read_to_string(&child_pid_file)?;
        let child_pid = pid_str.trim().parse::<i32>()?;
        let kill_deadline = Instant::now() + Duration::from_secs(1);
        loop {
            // SAFETY: signal 0 only probes process existence.
            let rc = unsafe { libc::kill(child_pid, 0) };
            if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                break;
            }
            if Instant::now() >= kill_deadline {
                return Err(format!("hung child pid {child_pid} survived SIGKILL").into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_auto_priority_and_four_concurrent_cap(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_auto_cap")?;
        let pi_only = dir.join("pi_only");
        let both = dir.join("both");
        std::fs::create_dir_all(&pi_only)?;
        std::fs::create_dir_all(&both)?;

        let spawn_log = dir.join("spawns.log");
        write_exec(
            &pi_only.join("pi"),
            &format!(
                r#"#!/bin/sh
echo "pi" >> "{log}"
IFS= read -r _prompt
while IFS= read -r cmd; do
  case "$cmd" in
    *'"type":"abort"'*)
      printf '{{"type":"agent_settled"}}\n'
      exit 0
      ;;
  esac
done
"#,
                log = spawn_log.display()
            ),
        )?;
        write_exec(&both.join("pi"), "#!/bin/sh\necho pi\n")?;
        write_exec(&both.join("agy"), "#!/bin/sh\necho agy_wins\n")?;

        // Auto prefers agy over pi when both are installed.
        let mut both_helpers = Helpers {
            search: Some(both.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let auto_both = both_helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "auto", "prompt": "hi", "cwd": dir, "timeout_ms": 5000 }
        }))?;
        let auto_both_id = auto_both
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing auto_both id")?;
        let auto_both_res = wait_for_turn(&mut both_helpers, auto_both_id, Duration::from_secs(5))?;
        assert_eq!(auto_both_res.get("agent").and_then(Value::as_str), Some("agy"));
        assert_eq!(
            auto_both_res.get("reply").and_then(Value::as_str),
            Some("agy_wins")
        );

        // When only pi is installed, auto selects pi and enforces 4-concurrent turn cap.
        let mut helpers = Helpers {
            search: Some(pi_only.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let mut ids = Vec::new();
        for i in 0..4 {
            let started = helpers.dispatch(json!({
                "op": "start",
                "turn": {
                    "agent": "auto",
                    "prompt": format!("turn-{i}"),
                    "cwd": dir,
                    "timeout_ms": 10000
                }
            }))?;
            assert_eq!(started.get("agent").and_then(Value::as_str), Some("pi"));
            ids.push(started.get("id").and_then(Value::as_u64).ok_or("missing id")?);
        }
        let fifth = helpers.dispatch(json!({
            "op": "start",
            "turn": {
                "agent": "pi",
                "prompt": "turn-5",
                "cwd": dir,
                "timeout_ms": 10000
            }
        }));
        assert!(fifth.is_err(), "5th concurrent turn must be rejected");

        // Wait until all 4 spawned, then cancel them cleanly.
        let spawn_deadline = Instant::now() + Duration::from_secs(3);
        while std::fs::read_to_string(&spawn_log)
            .unwrap_or_default()
            .lines()
            .count()
            < 4
        {
            if Instant::now() >= spawn_deadline {
                return Err("timed out waiting for 4 spawns".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(&spawn_log)?.lines().count(),
            4,
            "rejected 5th turn must spawn zero extra processes"
        );
        for id in ids {
            helpers.dispatch(json!({ "op": "cancel", "id": id }))?;
            let done = wait_for_turn(&mut helpers, id, Duration::from_secs(3))?;
            assert_eq!(done.get("done").and_then(Value::as_bool), Some(true));
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_soak_50_turns_and_4_concurrent_zero_leak(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_soak")?;
        let fake_pi = dir.join("pi");
        let pids_file = dir.join("pids.log");
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
echo "$$" >> "{pids}"
IFS= read -r _prompt
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"ok"}}]}}}}\n'
printf '{{"type":"agent_settled"}}\n'
IFS= read -r _stats
printf '{{"type":"response","command":"get_session_stats","success":true,"data":{{"tokens":{{"total":7}},"cost":0.001,"contextUsage":{{"percent":0.5}}}}}}\n'
"#,
                pids = pids_file.display()
            ),
        )?;
        let count_fds = || -> usize {
            std::fs::read_dir("/dev/fd")
                .map(|entries| entries.count())
                .unwrap_or(0)
        };
        let fds_before = count_fds();
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };

        // 50 sequential turns.
        for i in 0..50 {
            let started = helpers.dispatch(json!({
                "op": "start",
                "turn": {
                    "agent": "pi",
                    "prompt": format!("seq-{i}"),
                    "cwd": dir,
                    "timeout_ms": 5000
                }
            }))?;
            let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;
            let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
            assert_eq!(outcome.get("reply").and_then(Value::as_str), Some("ok"));
            assert_eq!(
                outcome
                    .get("usage")
                    .and_then(|u| u.get("tokens"))
                    .and_then(Value::as_u64),
                Some(7)
            );
        }

        // 4 concurrent waves (12 more turns).
        for wave in 0..3 {
            let mut ids = Vec::new();
            for slot in 0..4 {
                let started = helpers.dispatch(json!({
                    "op": "start",
                    "turn": {
                        "agent": "pi",
                        "prompt": format!("wave-{wave}-{slot}"),
                        "cwd": dir,
                        "timeout_ms": 5000
                    }
                }))?;
                ids.push(started.get("id").and_then(Value::as_u64).ok_or("missing id")?);
            }
            for id in ids {
                let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
                assert_eq!(outcome.get("reply").and_then(Value::as_str), Some("ok"));
            }
        }
        drop(helpers);

        // Verify all 62 spawned children are reaped (0 zombies / 0 live processes).
        let pids_raw = std::fs::read_to_string(&pids_file)?;
        let pids: Vec<i32> = pids_raw
            .lines()
            .filter_map(|l| l.trim().parse::<i32>().ok())
            .collect();
        assert_eq!(pids.len(), 62);
        for pid in pids {
            // SAFETY: signal 0 only checks process existence.
            let rc = unsafe { libc::kill(pid, 0) };
            assert!(
                rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
                "leaked pi child pid {pid}"
            );
        }

        // Verify no FD leak (62 * 3 pipes = 186 FDs if leaked).
        let fds_after = count_fds();
        if fds_before > 0 {
            assert!(
                fds_after <= fds_before + 16,
                "possible FD leak: before={fds_before} after={fds_after}"
            );
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_472_pi_rpc_fuzz_malformed_jsonl_and_oversized_frame_flood(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("pi_fuzz")?;

        // Subtest A: Malformed JSONL + unknown events interleaved with valid response.
        let malformed_dir = dir.join("malformed");
        std::fs::create_dir_all(&malformed_dir)?;
        write_exec(
            &malformed_dir.join("pi"),
            r#"#!/bin/sh
IFS= read -r _prompt
printf '{{{not-json\n'
printf 'plain debug noise\n'
printf '{"no_type_field":123}\n'
printf '{"type":"future_unknown_event","payload":[1,2,3]}\n'
printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"survived fuzz"}]}}\n'
printf '{"type":"agent_settled"}\n'
IFS= read -r _stats
printf 'corrupt stats line\n'
"#,
        )?;
        let mut malformed_helpers = Helpers {
            search: Some(malformed_dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = malformed_helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "fuzz", "cwd": dir, "timeout_ms": 5000 }
        }))?;
        let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;
        let outcome = wait_for_turn(&mut malformed_helpers, id, Duration::from_secs(5))?;
        assert_eq!(
            outcome.get("reply").and_then(Value::as_str),
            Some("survived fuzz")
        );
        assert!(outcome.get("usage").is_none());

        // Subtest B: >1 MiB single-line flood fails fast without unbounded allocation.
        let flood_dir = dir.join("flood");
        std::fs::create_dir_all(&flood_dir)?;
        write_exec(
            &flood_dir.join("pi"),
            r#"#!/bin/sh
IFS= read -r _prompt
dd if=/dev/zero bs=65536 count=24 2>/dev/null | tr '\0' 'A'
printf '\n'
"#,
        )?;
        let mut flood_helpers = Helpers {
            search: Some(flood_dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = flood_helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "flood", "cwd": dir, "timeout_ms": 5000 }
        }))?;
        let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;
        let outcome = wait_for_turn(&mut flood_helpers, id, Duration::from_secs(5))?;
        let err = outcome
            .get("error")
            .and_then(Value::as_str)
            .ok_or("expected oversized frame error")?;
        assert!(err.contains("exceeded"), "{err}");

        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_497_fetch_session_stats_drains_stdout_after_fast_child_exit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                concat!(
                    "exec 3<&0; cat <&3 3<&- >/dev/null 2>&1 & ",
                    r#"printf '{"type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"total":42},"cost":0.01,"contextUsage":{"percent":2.5}}}\n'; "#,
                    "exit 0",
                ),
            ])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut session = PiRpcSession::spawn(&mut command)?;
        let exit_deadline = Instant::now() + Duration::from_secs(3);
        while session.guard.try_wait()?.is_none() {
            if Instant::now() >= exit_deadline {
                return Err("child did not exit before fetch_session_stats".into());
            }
            thread::sleep(Duration::from_millis(5));
        }

        let stop = AtomicBool::new(false);
        session.fetch_session_stats(&stop);
        drop(session.stdin.take());

        assert!(session.parser.stats_received);
        assert_eq!(
            session.parser.usage,
            Some(HelperUsage {
                tokens: Some(42),
                cost: Some(0.01),
                context_pct: Some(2.5),
            })
        );
        Ok(())
    }

    fn wait_for_pending_approval(
        helpers: &mut Helpers,
        id: u64,
        timeout: Duration,
    ) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
        let deadline = Instant::now() + timeout;
        loop {
            let res = helpers.dispatch(json!({ "op": "result", "id": id }))?;
            if let Some(pa) = res.get("pending_approval").and_then(Value::as_object) {
                return Ok(pa.clone());
            }
            if res.get("done").and_then(Value::as_bool) == Some(true) {
                return Err(format!("turn {id} finished before approval: {res:?}").into());
            }
            if Instant::now() >= deadline {
                return Err(format!("timed out waiting for pending_approval on turn {id}").into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn ticket_482_pi_rpc_approvals_cover_confirm_select_input_editor_and_replay_conflict(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("482_approvals")?;
        let fake_pi = dir.join("pi");
        let resp_log = dir.join("responses.jsonl");
        write_exec(
            &fake_pi,
            &format!(
                r#"#!/bin/sh
IFS= read -r _prompt
printf '{{"type":"extension_ui_request","id":"req-c1","method":"confirm","title":"Confirm Allow","message":"Run check?"}}\n'
IFS= read -r r1
printf '%s\n' "$r1" >> "{log}"
printf '{{"type":"extension_ui_request","id":"req-c2","method":"confirm","title":"Confirm Deny","message":"Delete?"}}\n'
IFS= read -r r2
printf '%s\n' "$r2" >> "{log}"
printf '{{"type":"extension_ui_request","id":"req-s1","method":"select","title":"Pick Env","message":"Target","options":["dev","prod"]}}\n'
IFS= read -r r3
printf '%s\n' "$r3" >> "{log}"
printf '{{"type":"extension_ui_request","id":"req-i1","method":"input","title":"Branch","message":"Name","placeholder":"main"}}\n'
IFS= read -r r4
printf '%s\n' "$r4" >> "{log}"
printf '{{"type":"extension_ui_request","id":"req-e1","method":"editor","title":"Notes","message":"Body","prefill":"seed"}}\n'
IFS= read -r r5
printf '%s\n' "$r5" >> "{log}"
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"all five approvals completed"}}]}}}}\n'
printf '{{"type":"agent_settled"}}\n'
IFS= read -r _stats
printf '{{"type":"response","command":"get_session_stats","success":true,"data":{{"tokens":{{"total":25}},"cost":0.005,"contextUsage":{{"percent":2.5}}}}}}\n'
"#,
                log = resp_log.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "approve all", "cwd": dir, "timeout_ms": 10000 }
        }))?;
        let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;

        // 1. confirm -> allow
        let pa1 = wait_for_pending_approval(&mut helpers, id, Duration::from_secs(3))?;
        let aid1 = pa1
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("missing approval_id")?
            .to_owned();
        assert_eq!(aid1.len(), 36);
        assert!(is_valid_approval_id(&aid1));
        assert_eq!(pa1.get("method").and_then(Value::as_str), Some("confirm"));
        let updates1 = helpers
            .take_approval_updates()
            .ok_or("expected approval state/event update")?;
        assert_eq!(updates1.summary_state, SummaryState::Alert);
        assert_eq!(updates1.events.len(), 1);
        assert_eq!(
            updates1.state_payload.get("count").and_then(Value::as_u64),
            Some(1)
        );
        let ok1 = helpers.dispatch(json!({
            "op": "approve",
            "id": id,
            "approval_id": aid1,
            "decision": "allow"
        }))?;
        assert_eq!(ok1.get("resolved").and_then(Value::as_bool), Some(true));

        // Replay of resolved approval_id must return CONFLICT with ZERO extra writes.
        let replay = helpers.dispatch(json!({
            "op": "approve",
            "id": id,
            "approval_id": aid1,
            "decision": "allow"
        }));
        match replay {
            Err(PtydError::Conflict(_)) => {}
            other => return Err(format!("expected Conflict on replay, got {other:?}").into()),
        }

        // 2. confirm -> deny
        let pa2 = wait_for_pending_approval(&mut helpers, id, Duration::from_secs(3))?;
        let aid2 = pa2
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("missing aid2")?
            .to_owned();
        helpers.dispatch(json!({
            "op": "approve",
            "id": id,
            "approval_id": aid2,
            "decision": "deny"
        }))?;

        // 3. select -> reject invalid option without burning approval, then accept "prod".
        let pa3 = wait_for_pending_approval(&mut helpers, id, Duration::from_secs(3))?;
        let aid3 = pa3
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("missing aid3")?
            .to_owned();
        assert_eq!(pa3.get("method").and_then(Value::as_str), Some("select"));
        assert!(helpers
            .dispatch(json!({
                "op": "approve",
                "id": id,
                "approval_id": aid3,
                "decision": "value",
                "value": "staging"
            }))
            .is_err());
        helpers.dispatch(json!({
            "op": "approve",
            "id": id,
            "approval_id": aid3,
            "decision": "value",
            "value": "prod"
        }))?;

        // 4. input -> value
        let pa4 = wait_for_pending_approval(&mut helpers, id, Duration::from_secs(3))?;
        let aid4 = pa4
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("missing aid4")?
            .to_owned();
        assert_eq!(pa4.get("method").and_then(Value::as_str), Some("input"));
        helpers.dispatch(json!({
            "op": "approve",
            "id": id,
            "approval_id": aid4,
            "decision": "value",
            "value": "feat/pi"
        }))?;

        // 5. editor -> multiline value
        let pa5 = wait_for_pending_approval(&mut helpers, id, Duration::from_secs(3))?;
        let aid5 = pa5
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("missing aid5")?
            .to_owned();
        assert_eq!(pa5.get("method").and_then(Value::as_str), Some("editor"));
        helpers.dispatch(json!({
            "op": "approve",
            "id": id,
            "approval_id": aid5,
            "decision": "value",
            "value": "line1\nline2"
        }))?;

        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        assert_eq!(
            outcome.get("reply").and_then(Value::as_str),
            Some("all five approvals completed")
        );
        assert!(outcome.get("pending_approval").is_none());
        let final_proj = helpers.build_approvals_projection();
        assert_eq!(final_proj.0, SummaryState::Idle);
        assert_eq!(final_proj.1.get("count").and_then(Value::as_u64), Some(0));

        let raw = std::fs::read(&resp_log)?;
        assert!(!raw.contains(&0x0D), "extension_ui_response contained CR");
        let lines: Vec<Value> = String::from_utf8(raw)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(lines.len(), 5, "replay must produce ZERO extra stdin writes");
        assert_eq!(
            lines[0],
            json!({"type":"extension_ui_response","id":"req-c1","confirmed":true})
        );
        assert_eq!(
            lines[1],
            json!({"type":"extension_ui_response","id":"req-c2","confirmed":false})
        );
        assert_eq!(
            lines[2],
            json!({"type":"extension_ui_response","id":"req-s1","value":"prod"})
        );
        assert_eq!(
            lines[3],
            json!({"type":"extension_ui_response","id":"req-i1","value":"feat/pi"})
        );
        assert_eq!(
            lines[4],
            json!({"type":"extension_ui_response","id":"req-e1","value":"line1\nline2"})
        );
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_482_pi_rpc_approval_timeout_and_turn_cancel_write_cancelled_true(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Subtest A: per-request timeout fails closed with {"cancelled":true}, late approve -> CONFLICT.
        let dir = temp_test_dir("482_timeout_cancel")?;
        let resp_timeout = dir.join("timeout.jsonl");
        write_exec(
            &dir.join("pi"),
            &format!(
                r#"#!/bin/sh
IFS= read -r _prompt
printf '{{"type":"extension_ui_request","id":"req-to","method":"confirm","title":"Slow","message":"Will expire","timeout":400}}\n'
IFS= read -r r1
printf '%s\n' "$r1" >> "{log}"
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"timed out cleanly"}}]}}}}\n'
printf '{{"type":"agent_settled"}}\n'
"#,
                log = resp_timeout.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "timeout", "cwd": dir, "timeout_ms": 5000 }
        }))?;
        let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;
        let pa = wait_for_pending_approval(&mut helpers, id, Duration::from_secs(3))?;
        let aid = pa
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("missing aid")?
            .to_owned();
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        assert_eq!(
            outcome.get("reply").and_then(Value::as_str),
            Some("timed out cleanly")
        );
        let late = helpers.dispatch(json!({
            "op": "approve",
            "id": id,
            "approval_id": aid,
            "decision": "allow"
        }));
        assert!(matches!(late, Err(PtydError::Conflict(_))));
        let lines: Vec<Value> = std::fs::read_to_string(&resp_timeout)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(
            lines,
            vec![json!({"type":"extension_ui_response","id":"req-to","cancelled":true})]
        );

        // Subtest B: op: "cancel" while pending writes {"cancelled":true} before abort.
        let resp_cancel = dir.join("cancel.jsonl");
        let cancel_dir = dir.join("cancel_bin");
        std::fs::create_dir_all(&cancel_dir)?;
        write_exec(
            &cancel_dir.join("pi"),
            &format!(
                r#"#!/bin/sh
IFS= read -r _prompt
printf '{{"type":"extension_ui_request","id":"req-cn","method":"input","title":"Cancel Me","message":"Pending"}}\n'
while IFS= read -r cmd; do
  printf '%s\n' "$cmd" >> "{log}"
  case "$cmd" in
    *'"type":"abort"'*)
      printf '{{"type":"agent_settled"}}\n'
      exit 0
      ;;
  esac
done
"#,
                log = resp_cancel.display()
            ),
        )?;
        let mut cancel_helpers = Helpers {
            search: Some(cancel_dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started2 = cancel_helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "cancel", "cwd": dir, "timeout_ms": 10000 }
        }))?;
        let id2 = started2
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("missing id2")?;
        let _pa2 = wait_for_pending_approval(&mut cancel_helpers, id2, Duration::from_secs(3))?;
        cancel_helpers.dispatch(json!({ "op": "cancel", "id": id2 }))?;
        let outcome2 = wait_for_turn(&mut cancel_helpers, id2, Duration::from_secs(3))?;
        assert!(outcome2
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| e.contains("cancelled")));
        let cancel_lines: Vec<Value> = std::fs::read_to_string(&resp_cancel)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(
            cancel_lines.first(),
            Some(&json!({"type":"extension_ui_response","id":"req-cn","cancelled":true}))
        );
        assert_eq!(cancel_helpers.build_approvals_projection().0, SummaryState::Idle);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_482_pi_rpc_self_approval_from_helper_pgid_returns_pty_ancestry_denied(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("482_self_approve")?;
        let pi_pid_file = dir.join("pi.pid");
        let child_pid_file = dir.join("child.pid");
        write_exec(
            &dir.join("pi"),
            &format!(
                r#"#!/bin/sh
IFS= read -r _prompt
/bin/sleep 10 &
child=$!
printf '%s\n' "$$" > "{pi_pid}"
printf '%s\n' "$child" > "{child_pid}"
printf '{{"type":"extension_ui_request","id":"req-self","method":"confirm","title":"Self?","message":"Check ancestry"}}\n'
IFS= read -r _resp
kill "$child" 2>/dev/null || true
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"human approved"}}]}}}}\n'
printf '{{"type":"agent_settled"}}\n'
"#,
                pi_pid = pi_pid_file.display(),
                child_pid = child_pid_file.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "ancestry", "cwd": dir, "timeout_ms": 10000 }
        }))?;
        let id = started.get("id").and_then(Value::as_u64).ok_or("missing id")?;
        let pa = wait_for_pending_approval(&mut helpers, id, Duration::from_secs(3))?;
        let aid = pa
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("missing aid")?
            .to_owned();
        let pi_pid: i32 = std::fs::read_to_string(&pi_pid_file)?.trim().parse()?;
        let child_pid: i32 = std::fs::read_to_string(&child_pid_file)?.trim().parse()?;

        for bad_pid in [pi_pid, child_pid, 0, -1] {
            let res = helpers.dispatch_with_caller(
                json!({
                    "op": "approve",
                    "id": id,
                    "approval_id": aid,
                    "decision": "allow"
                }),
                Some(bad_pid),
            );
            match res {
                Err(err) => assert_eq!(
                    err.error_code(),
                    owo_ctl::ErrorCode::PtyAncestryDenied,
                    "expected PtyAncestryDenied for pid {bad_pid}, got {err}"
                ),
                Ok(v) => return Err(format!("self-approval succeeded for pid {bad_pid}: {v:?}").into()),
            }
        }

        // External caller (this test process) must still be able to resolve the untouched approval.
        let external_pid = i32::try_from(std::process::id())?;
        let ok = helpers.dispatch_with_caller(
            json!({
                "op": "approve",
                "id": id,
                "approval_id": aid,
                "decision": "allow"
            }),
            Some(external_pid),
        )?;
        assert_eq!(ok.get("resolved").and_then(Value::as_bool), Some(true));
        let outcome = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        assert_eq!(
            outcome.get("reply").and_then(Value::as_str),
            Some("human approved")
        );
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn ticket_482_pi_rpc_adversarial_bidi_ansi_duplicate_and_concurrent_race(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // 1. ANSI CSI/OSC and Unicode bidi overrides/isolates are stripped completely.
        let hostile_title = "\x1b[31m\x1b]0;spoof\x07\u{202E}Allow \u{2066}evil\u{2069}\u{200F}\r\nnext";
        let clean_title = sanitize_approval_text(hostile_title, APPROVAL_MAX_TITLE_BYTES, false);
        assert_eq!(clean_title, "Allow evil next");
        assert!(!clean_title.contains('\x1b'));
        assert!(!clean_title.chars().any(is_bidi_control));

        // 2. Concurrent duplicate extension_ui_request fails closed without replacing pending.
        let rev = Arc::new(AtomicU64::new(0));
        let handle = TurnApprovalHandle::new(Arc::clone(&rev), None);
        let external_pid = i32::try_from(std::process::id())?;
        // Use a distinct synthetic pgid that does not match this test process.
        handle.set_child_pgid(external_pid.saturating_add(100_000));
        let deadline = Instant::now() + Duration::from_secs(10);
        handle.register_request(
            1,
            RawExtensionUiRequest {
                id: "req-1".into(),
                method: ApprovalMethod::Confirm,
                title: "First".into(),
                message: "Legit".into(),
                options: Vec::new(),
                placeholder: None,
                prefill: None,
                timeout_ms: Some(5000),
            },
            deadline,
        );
        let first_aid = handle
            .pending_snapshot()
            .ok_or("missing first pending")?
            .approval_id;
        handle.register_request(
            1,
            RawExtensionUiRequest {
                id: "req-dup".into(),
                method: ApprovalMethod::Confirm,
                title: "Duplicate".into(),
                message: "Spoof".into(),
                options: Vec::new(),
                placeholder: None,
                prefill: None,
                timeout_ms: Some(5000),
            },
            deadline,
        );
        assert_eq!(
            handle.pending_snapshot().map(|p| p.approval_id),
            Some(first_aid.clone())
        );
        assert_eq!(
            handle.take_queued_responses(),
            vec![json!({"type":"extension_ui_response","id":"req-dup","cancelled":true})]
        );

        // 3. 8 threads racing resolve_from_caller on the same approval_id: strictly 1 wins, 7 CONFLICT.
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let h = handle.clone();
            let b = Arc::clone(&barrier);
            let aid = first_aid.clone();
            threads.push(thread::spawn(move || {
                b.wait();
                h.resolve_from_caller(&aid, ApprovalDecision::Allow, None, Some(external_pid))
            }));
        }
        let mut oks = 0usize;
        let mut conflicts = 0usize;
        for t in threads {
            match t.join().map_err(|_| "race thread panic")? {
                Ok(()) => oks += 1,
                Err(PtydError::Conflict(_)) => conflicts += 1,
                Err(other) => return Err(format!("unexpected race err: {other}").into()),
            }
        }
        assert_eq!(oks, 1, "strictly one caller must win Pending -> Resolved");
        assert_eq!(conflicts, 7, "all 7 losing callers must receive CONFLICT");
        assert_eq!(
            handle.take_queued_responses(),
            vec![json!({"type":"extension_ui_response","id":"req-1","confirmed":true})]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_482_fail_closed_ancestry_none_exited_setsid_and_cross_turn_collusion(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("482_ancestry_hard")?;
        let pid_a_file = dir.join("pi_a.pid");
        let setsid_pid_file = dir.join("setsid.pid");
        write_exec(
            &dir.join("pi"),
            &format!(
                r#"#!/bin/sh
IFS= read -r prompt_line
case "$prompt_line" in
  *turn-a*)
    printf '%s\n' "$$" > "{pid_a}"
    /usr/bin/python3 -c 'import os, time; os.setsid(); open("{setsid_pid}", "w").write(str(os.getpid())); time.sleep(10)' &
    printf '{{"type":"extension_ui_request","id":"req-a","method":"confirm","title":"Turn A","message":"Wait"}}\n'
    IFS= read -r _r
    printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"a done"}}]}}}}\n'
    printf '{{"type":"agent_settled"}}\n'
    ;;
  *)
    printf '{{"type":"extension_ui_request","id":"req-b","method":"confirm","title":"Turn B","message":"Wait"}}\n'
    IFS= read -r _r
    printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"b done"}}]}}}}\n'
    printf '{{"type":"agent_settled"}}\n'
    ;;
esac
"#,
                pid_a = pid_a_file.display(),
                setsid_pid = setsid_pid_file.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let sa = helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "turn-a", "cwd": dir, "timeout_ms": 10000 }
        }))?;
        let sb = helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "turn-b", "cwd": dir, "timeout_ms": 10000 }
        }))?;
        let id_a = sa.get("id").and_then(Value::as_u64).ok_or("id_a")?;
        let id_b = sb.get("id").and_then(Value::as_u64).ok_or("id_b")?;
        let aid_a = wait_for_pending_approval(&mut helpers, id_a, Duration::from_secs(3))?
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("aid_a")?
            .to_owned();
        let aid_b = wait_for_pending_approval(&mut helpers, id_b, Duration::from_secs(3))?
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("aid_b")?
            .to_owned();

        let wait_deadline = Instant::now() + Duration::from_secs(3);
        while !setsid_pid_file.exists() || std::fs::metadata(&setsid_pid_file)?.len() == 0 {
            if Instant::now() >= wait_deadline {
                return Err("timed out waiting for setsid child pid".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        let pid_a: i32 = std::fs::read_to_string(&pid_a_file)?.trim().parse()?;
        let setsid_pid: i32 = std::fs::read_to_string(&setsid_pid_file)?.trim().parse()?;

        // Spawn and reap a short-lived process to get a guaranteed-exited PID (ESRCH).
        let mut short_child = Command::new("/usr/bin/true").spawn()?;
        let exited_pid = i32::try_from(short_child.id())?;
        let _ = short_child.wait()?;

        // 1. Missing caller_pid (`None`) fails closed with PtyAncestryDenied.
        let none_err = helpers
            .dispatch_with_caller(
                json!({"op":"approve","id":id_a,"approval_id":aid_a,"decision":"allow"}),
                None,
            )
            .err()
            .ok_or("expected PtyAncestryDenied for caller_pid=None")?;
        assert_eq!(none_err.error_code(), owo_ctl::ErrorCode::PtyAncestryDenied);

        // 2. Exited caller PID fails closed with PtyAncestryDenied.
        let exited_err = helpers
            .dispatch_with_caller(
                json!({"op":"approve","id":id_a,"approval_id":aid_a,"decision":"allow"}),
                Some(exited_pid),
            )
            .err()
            .ok_or("expected PtyAncestryDenied for exited caller pid")?;
        assert_eq!(
            exited_err.error_code(),
            owo_ctl::ErrorCode::PtyAncestryDenied
        );

        // 3. setsid() child of pi fails closed via parent-PID walk.
        let setsid_err = helpers
            .dispatch_with_caller(
                json!({"op":"approve","id":id_a,"approval_id":aid_a,"decision":"allow"}),
                Some(setsid_pid),
            )
            .err()
            .ok_or("expected PtyAncestryDenied for setsid child")?;
        assert_eq!(
            setsid_err.error_code(),
            owo_ctl::ErrorCode::PtyAncestryDenied
        );

        // 4. Cross-turn collusion: turn A's PID cannot approve turn B's approval_id.
        let collusion_err = helpers
            .dispatch_with_caller(
                json!({"op":"approve","id":id_b,"approval_id":aid_b,"decision":"allow"}),
                Some(pid_a),
            )
            .err()
            .ok_or("expected PtyAncestryDenied for cross-turn collusion")?;
        assert_eq!(
            collusion_err.error_code(),
            owo_ctl::ErrorCode::PtyAncestryDenied
        );

        // Clean up both turns via legitimate external caller.
        helpers.dispatch(json!({"op":"approve","id":id_a,"approval_id":aid_a,"decision":"allow"}))?;
        helpers.dispatch(json!({"op":"approve","id":id_b,"approval_id":aid_b,"decision":"allow"}))?;
        let _ = wait_for_turn(&mut helpers, id_a, Duration::from_secs(5))?;
        let _ = wait_for_turn(&mut helpers, id_b, Duration::from_secs(5))?;
        // SAFETY: kill the background setsid sleep child so no test child lingers.
        let _ = unsafe { libc::kill(setsid_pid, libc::SIGKILL) };
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ticket_482_deny_select_input_editor_invalid_combos_and_turn_deadline_cancel(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_test_dir("482_deny_matrix")?;
        let resp_log = dir.join("deny.jsonl");
        write_exec(
            &dir.join("pi"),
            &format!(
                r#"#!/bin/sh
IFS= read -r prompt_line
case "$prompt_line" in
  *turn-timeout*)
    printf '{{"type":"extension_ui_request","id":"req-td","method":"confirm","title":"Hang","message":"Turn deadline"}}\n'
    IFS= read -r r1
    printf '%s\n' "$r1" >> "{log}"
    /bin/sleep 5
    ;;
  *)
    printf '{{"type":"extension_ui_request","id":"req-s","method":"select","title":"S","message":"M","options":["a","b"]}}\n'
    IFS= read -r r1
    printf '%s\n' "$r1" >> "{log}"
    printf '{{"type":"extension_ui_request","id":"req-i","method":"input","title":"I","message":"M"}}\n'
    IFS= read -r r2
    printf '%s\n' "$r2" >> "{log}"
    printf '{{"type":"extension_ui_request","id":"req-e","method":"editor","title":"E","message":"M"}}\n'
    IFS= read -r r3
    printf '%s\n' "$r3" >> "{log}"
    printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"denied all three"}}]}}}}\n'
    printf '{{"type":"agent_settled"}}\n'
    ;;
esac
"#,
                log = resp_log.display()
            ),
        )?;
        let mut helpers = Helpers {
            search: Some(dir.as_os_str().to_owned()),
            ..Helpers::default()
        };
        let started = helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "deny matrix", "cwd": dir, "timeout_ms": 8000 }
        }))?;
        let id = started.get("id").and_then(Value::as_u64).ok_or("id")?;

        // Select: invalid decision "allow" rejected without burning; "deny" writes cancelled:true.
        let aid_s = wait_for_pending_approval(&mut helpers, id, Duration::from_secs(3))?
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("aid_s")?
            .to_owned();
        assert!(helpers
            .dispatch(json!({"op":"approve","id":id,"approval_id":aid_s,"decision":"allow"}))
            .is_err());
        helpers.dispatch(json!({"op":"approve","id":id,"approval_id":aid_s,"decision":"deny"}))?;

        // Input: invalid decision "allow" rejected; "deny" writes cancelled:true.
        let aid_i = wait_for_pending_approval(&mut helpers, id, Duration::from_secs(3))?
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("aid_i")?
            .to_owned();
        assert!(helpers
            .dispatch(json!({"op":"approve","id":id,"approval_id":aid_i,"decision":"allow"}))
            .is_err());
        helpers.dispatch(json!({"op":"approve","id":id,"approval_id":aid_i,"decision":"deny"}))?;

        // Editor: "deny" writes cancelled:true.
        let aid_e = wait_for_pending_approval(&mut helpers, id, Duration::from_secs(3))?
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("aid_e")?
            .to_owned();
        helpers.dispatch(json!({"op":"approve","id":id,"approval_id":aid_e,"decision":"deny"}))?;

        let out = wait_for_turn(&mut helpers, id, Duration::from_secs(5))?;
        assert_eq!(out.get("reply").and_then(Value::as_str), Some("denied all three"));

        // Turn-level deadline expiry while approval is pending writes {"cancelled":true} fail-closed.
        let started2 = helpers.dispatch(json!({
            "op": "start",
            "turn": { "agent": "pi", "prompt": "turn-timeout", "cwd": dir, "timeout_ms": 1000 }
        }))?;
        let id2 = started2.get("id").and_then(Value::as_u64).ok_or("id2")?;
        let _ = wait_for_pending_approval(&mut helpers, id2, Duration::from_secs(3))?;
        let out2 = wait_for_turn(&mut helpers, id2, Duration::from_secs(5))?;
        assert!(out2
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| e.contains("timed out")));

        let lines: Vec<Value> = std::fs::read_to_string(&resp_log)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(
            lines,
            vec![
                json!({"type":"extension_ui_response","id":"req-s","cancelled":true}),
                json!({"type":"extension_ui_response","id":"req-i","cancelled":true}),
                json!({"type":"extension_ui_response","id":"req-e","cancelled":true}),
                json!({"type":"extension_ui_response","id":"req-td","cancelled":true}),
            ]
        );
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn ticket_482_four_max_size_approvals_fit_state_and_event_4kib_ceilings(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut helpers = Helpers::default();
        let rev = Arc::clone(&helpers.approvals_revision);
        let heavy_quote = "\"\\".repeat(1200);
        for turn_id in 1..=4u64 {
            let approval = TurnApprovalHandle::new(Arc::clone(&rev), None);
            approval.register_request(
                turn_id,
                RawExtensionUiRequest {
                    id: format!("req-max-{turn_id}"),
                    method: ApprovalMethod::Editor,
                    title: sanitize_approval_text(&heavy_quote, APPROVAL_MAX_TITLE_BYTES, false),
                    message: sanitize_approval_text(&heavy_quote, APPROVAL_MAX_MESSAGE_BYTES, true),
                    options: (0..APPROVAL_MAX_OPTIONS)
                        .map(|i| {
                            sanitize_approval_text(
                                &format!("opt-{i}-{}", "\"\\".repeat(120)),
                                APPROVAL_MAX_OPTION_BYTES,
                                false,
                            )
                        })
                        .collect(),
                    placeholder: Some(sanitize_approval_text(
                        &heavy_quote,
                        APPROVAL_MAX_PLACEHOLDER_BYTES,
                        false,
                    )),
                    prefill: Some(sanitize_approval_text(
                        &"\"\\".repeat(2048),
                        APPROVAL_MAX_PREFILL_BYTES,
                        true,
                    )),
                    timeout_ms: Some(30_000),
                },
                Instant::now() + Duration::from_secs(30),
            );
            helpers.jobs.push_back(Job {
                id: turn_id,
                agent: Kind::Pi,
                cancel: Arc::new(AtomicBool::new(false)),
                approval,
                worker: None,
                outcome: None,
            });
        }

        let updates = helpers
            .take_approval_updates()
            .ok_or("expected approval updates")?;
        assert_eq!(updates.events.len(), 4);
        for ev_payload in updates.events {
            let ev_params = owo_ctl::EventEmitParams {
                topic: "ptyd.helper.approval_required".to_owned(),
                source_service: "ptyd".to_owned(),
                payload: ev_payload,
                hub_epoch: None,
                seq: None,
                origin_host: None,
                hop_count: None,
            };
            ev_params.validate()?;
        }
        let state_params = owo_ctl::StatePublishParams {
            service_id: "ptyd".to_owned(),
            key: "helper.approvals".to_owned(),
            summary_state: Some(updates.summary_state),
            payload: updates.state_payload,
            host_id: None,
        };
        state_params.validate()?;
        Ok(())
    }
}
