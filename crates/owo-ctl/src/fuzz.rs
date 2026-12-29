//! Reusable Layer 4 stateful sequence fuzzing, minimal-sequence `ddmin` shrinking, independent
//! effect-counting oracle helpers, and real UDS post-commit dropped-reply injection (`PROG-008`,
//! `PROG-045`, `CHARTER.md` Pillar 4).
//!
//! Compiled ONLY under `#[cfg(any(test, feature = "sim"))]`; shipped release builds exclude this
//! module completely.

use std::collections::{HashSet, VecDeque};
use std::env;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::MAX_FRAME_BYTES;
use crate::codec::{read_frame, write_frame};
use crate::error::CtlError;
use crate::io_poll::{PollInterest, wait_ready};
use crate::model::Envelope;
use crate::transport::{ensure_socket_dir, validate_socket_path};
use crate::umask::UmaskGuard;

/// Default soak multiplier when `OWO_FUZZ_SOAK=1` is set and `OWO_FUZZ_ITERS` is unset.
pub const DEFAULT_SOAK_MULTIPLIER: usize = 4;

static FUZZ_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Isolated `0700` temporary directory under `/tmp` (well within `MAX_SUN_PATH_BYTES = 103`) with
/// unconditional RAII `Drop` cleanup (`RULE-044`).
pub struct FuzzTempDir(PathBuf);

impl FuzzTempDir {
    /// Creates a fresh `0700` temp directory `/tmp/owo-l4-<tag>-<pid>-<seq>`.
    pub fn new(tag: &str) -> Result<Self, String> {
        let seq = FUZZ_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/owo-l4-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    /// Returns the path of this isolated temporary directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for FuzzTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Deterministic zero-dependency SplitMix64 PRNG for seed-reproducible Layer 4 fuzzing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    /// Creates a deterministic PRNG initialized from `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Returns the next uniformly distributed 64-bit pseudorandom value.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Returns a pseudorandom byte.
    pub fn next_u8(&mut self) -> u8 {
        (self.next_u64() & 0xFF) as u8
    }

    /// Returns a pseudorandom boolean.
    pub fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    /// Returns a pseudorandom value in `0..bound` (or `0` when `bound == 0`).
    pub fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % (bound as u64)).unwrap_or(0)
    }

    /// Returns a pseudorandom value in `min_inclusive..=max_inclusive`.
    pub fn gen_range_usize(&mut self, min_inclusive: usize, max_inclusive: usize) -> usize {
        if max_inclusive <= min_inclusive {
            return min_inclusive;
        }
        let span = max_inclusive.saturating_sub(min_inclusive).saturating_add(1);
        min_inclusive.saturating_add(self.next_usize(span))
    }

    /// Fills `buf` with deterministic pseudorandom bytes.
    pub fn fill_bytes(&mut self, buf: &mut [u8]) {
        let mut idx = 0;
        while idx < buf.len() {
            let word = self.next_u64().to_le_bytes();
            let take = (buf.len() - idx).min(word.len());
            buf[idx..idx + take].copy_from_slice(&word[..take]);
            idx += take;
        }
    }
}

/// Parses an integer seed from decimal or `0x`/`0X`-prefixed hexadecimal text.
#[must_use]
pub fn parse_seed_str(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u64>().ok()
    }
}

/// Bounded CI smoke / opt-in soak configuration for a Layer 4 stateful sequence fuzzer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FuzzBudget {
    pub base_seed: u64,
    pub sequences: usize,
    pub min_len: usize,
    pub max_len: usize,
    pub soak: bool,
}

impl FuzzBudget {
    /// Builds a deterministic budget honoring optional `OWO_FUZZ_SEED`, `OWO_FUZZ_ITERS`, and
    /// `OWO_FUZZ_SOAK=1` environment overrides.
    #[must_use]
    pub fn from_env(
        default_seed: u64,
        default_sequences: usize,
        min_len: usize,
        max_len: usize,
    ) -> Self {
        let base_seed = match env::var("OWO_FUZZ_SEED") {
            Ok(raw) if !raw.trim().is_empty() => match parse_seed_str(&raw) {
                Some(parsed) => parsed,
                None => {
                    eprintln!(
                        "owo-fuzz warning: ignoring unparseable OWO_FUZZ_SEED='{raw}', using {default_seed:#x}"
                    );
                    default_seed
                }
            },
            _ => default_seed,
        };
        let soak = env::var("OWO_FUZZ_SOAK")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let env_iters = match env::var("OWO_FUZZ_ITERS") {
            Ok(raw) if !raw.trim().is_empty() => match raw.trim().parse::<usize>() {
                Ok(n) if n > 0 => Some(n),
                _ => {
                    eprintln!(
                        "owo-fuzz warning: ignoring invalid OWO_FUZZ_ITERS='{raw}', using default"
                    );
                    None
                }
            },
            _ => None,
        };
        let scaled = if soak {
            default_sequences.saturating_mul(DEFAULT_SOAK_MULTIPLIER)
        } else {
            default_sequences
        };
        let sequences = env_iters.unwrap_or(scaled).max(1);
        let clamped_max = max_len.max(min_len).max(1);
        let clamped_min = min_len.min(clamped_max).max(1);
        Self {
            base_seed,
            sequences,
            min_len: clamped_min,
            max_len: clamped_max,
            soak,
        }
    }
}

/// Machine-readable summary returned by [`run_stateful_fuzzer`] (`PROG-012`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuzzReport {
    pub crate_name: String,
    pub suite: String,
    pub base_seed: u64,
    pub sequences: usize,
    pub total_ops: usize,
    pub op_coverage: Vec<usize>,
    pub soak: bool,
}

impl FuzzReport {
    /// Formats this report as a single-line JSON object (`PROG-012`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "tier": 4,
            "crate": self.crate_name,
            "suite": self.suite,
            "base_seed": format!("{:#x}", self.base_seed),
            "sequences": self.sequences,
            "total_ops": self.total_ops,
            "op_coverage": self.op_coverage,
            "soak": self.soak,
            "status": "verified",
        })
    }
}

/// Detailed failure report with automatically shrunk minimal reproducer sequence.
#[derive(Clone, Debug)]
pub struct FuzzFailure<Op> {
    pub crate_name: String,
    pub suite: String,
    pub base_seed: u64,
    pub seq_idx: usize,
    pub seq_seed: u64,
    pub original_len: usize,
    pub minimal_reproducer: Vec<Op>,
    pub error: String,
}

impl<Op: fmt::Debug> fmt::Display for FuzzFailure<Op> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Layer 4 fuzzer failed in {}::{} on seq={} (base_seed={:#x}, seq_seed={:#x}): {}\n  original_len={} -> shrunk_len={}\n  minimal_reproducer={:?}",
            self.crate_name,
            self.suite,
            self.seq_idx,
            self.base_seed,
            self.seq_seed,
            self.error,
            self.original_len,
            self.minimal_reproducer.len(),
            self.minimal_reproducer
        )
    }
}

impl<Op: fmt::Debug> std::error::Error for FuzzFailure<Op> {}

/// Delta-debugger minimal-sequence shrinker (`ddmin` halving granularity to 1-minimal fixpoint).
///
/// Reduces any failing operation sequence to a 1-minimal reproducer under `fails`.
#[must_use]
pub fn shrink_failing_sequence<Op: Clone>(
    initial: &[Op],
    mut fails: impl FnMut(&[Op]) -> bool,
) -> Vec<Op> {
    let mut best = initial.to_vec();
    if best.len() <= 1 || !fails(&best) {
        return best;
    }
    // Coarse chunk removal halving down to `chunk == 1`; terminates only after a full
    // `chunk == 1` pass removes zero elements (guaranteeing a 1-minimal fixpoint).
    let mut chunk = best.len() / 2;
    while chunk >= 1 {
        let mut i = 0;
        let mut shrunk_in_round = false;
        while i < best.len() && best.len() > 1 {
            let end = (i + chunk).min(best.len());
            let mut candidate = Vec::with_capacity(best.len() - (end - i));
            candidate.extend_from_slice(&best[..i]);
            candidate.extend_from_slice(&best[end..]);
            if !candidate.is_empty() && fails(&candidate) {
                best = candidate;
                shrunk_in_round = true;
            } else {
                i += chunk;
            }
        }
        if !shrunk_in_round {
            chunk /= 2;
        }
    }
    best
}

/// Executes a deterministic multi-sequence Layer 4 stateful fuzzer with coverage verification and
/// automatic minimal-sequence shrinking on failure.
pub fn run_stateful_fuzzer<Op, Gen, Bucket, Run>(
    crate_name: &str,
    suite: &str,
    budget: FuzzBudget,
    num_buckets: usize,
    mut generate: Gen,
    mut bucket_of: Bucket,
    mut run_seq: Run,
) -> Result<FuzzReport, Box<FuzzFailure<Op>>>
where
    Op: Clone + fmt::Debug,
    Gen: FnMut(&mut SplitMix64, usize) -> Vec<Op>,
    Bucket: FnMut(&Op) -> usize,
    Run: FnMut(&[Op]) -> Result<(), String>,
{
    let mut master_rng = SplitMix64::new(budget.base_seed);
    let mut op_coverage = vec![0usize; num_buckets];
    let mut total_ops = 0usize;

    for seq_idx in 0..budget.sequences {
        let seq_seed = master_rng.next_u64();
        let mut seq_rng = SplitMix64::new(seq_seed);
        let len = seq_rng.gen_range_usize(budget.min_len, budget.max_len);
        let ops = generate(&mut seq_rng, len);
        for op in &ops {
            let bucket = bucket_of(op);
            if let Some(slot) = op_coverage.get_mut(bucket) {
                *slot = slot.saturating_add(1);
            }
            total_ops = total_ops.saturating_add(1);
        }

        if let Err(err) = run_seq(&ops) {
            let minimal = shrink_failing_sequence(&ops, |cand| run_seq(cand).is_err());
            return Err(Box::new(FuzzFailure {
                crate_name: crate_name.to_owned(),
                suite: suite.to_owned(),
                base_seed: budget.base_seed,
                seq_idx,
                seq_seed,
                original_len: ops.len(),
                minimal_reproducer: minimal,
                error: err,
            }));
        }
    }

    if budget.sequences >= 16 {
        for (bucket, count) in op_coverage.iter().enumerate() {
            if *count == 0 {
                return Err(Box::new(FuzzFailure {
                    crate_name: crate_name.to_owned(),
                    suite: suite.to_owned(),
                    base_seed: budget.base_seed,
                    seq_idx: budget.sequences,
                    seq_seed: budget.base_seed,
                    original_len: 0,
                    minimal_reproducer: Vec::new(),
                    error: format!(
                        "op bucket {bucket} had 0 coverage across {} sequences",
                        budget.sequences
                    ),
                }));
            }
        }
    }

    Ok(FuzzReport {
        crate_name: crate_name.to_owned(),
        suite: suite.to_owned(),
        base_seed: budget.base_seed,
        sequences: budget.sequences,
        total_ops,
        op_coverage,
        soak: budget.soak,
    })
}

/// Independent effect-counting oracle tracker comparing expected committed mutations directly
/// against counts read from the owning store/projection (`effects == expected`, `denied => 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EffectCounter {
    pub expected_effects: u64,
    pub denied_calls: u64,
    pub replayed_calls: u64,
    pub dropped_replies: u64,
}

impl EffectCounter {
    /// Creates an empty effect counter starting at `baseline_effects`.
    #[must_use]
    pub const fn new(baseline_effects: u64) -> Self {
        Self {
            expected_effects: baseline_effects,
            denied_calls: 0,
            replayed_calls: 0,
            dropped_replies: 0,
        }
    }

    /// Records `delta` committed mutations expected at the owning store.
    pub fn record_committed(&mut self, delta: u64) {
        self.expected_effects = self.expected_effects.saturating_add(delta);
    }

    /// Records a denied, invalid, or conflicting call that MUST produce zero owner mutations.
    pub fn record_denied(&mut self) {
        self.denied_calls = self.denied_calls.saturating_add(1);
    }

    /// Records an idempotent replay that MUST produce zero additional owner mutations.
    pub fn record_replayed(&mut self) {
        self.replayed_calls = self.replayed_calls.saturating_add(1);
    }

    /// Records a post-commit dropped reply observed by the operator.
    pub fn record_dropped_reply(&mut self) {
        self.dropped_replies = self.dropped_replies.saturating_add(1);
    }

    /// Asserts that `observed_owner_effects` read directly from the owning store equals
    /// `self.expected_effects`, diagnosing missing vs duplicate/unauthorized effects explicitly.
    pub fn verify_owner_effects(
        &self,
        label: &str,
        observed_owner_effects: u64,
    ) -> Result<(), String> {
        if observed_owner_effects == self.expected_effects {
            return Ok(());
        }
        let kind = if observed_owner_effects > self.expected_effects {
            "duplicate or unauthorized mutation"
        } else {
            "missing committed mutation"
        };
        Err(format!(
            "{label}: {kind} (observed_owner_effects={observed_owner_effects} != expected={}; denied={}, replayed={}, dropped_replies={})",
            self.expected_effects, self.denied_calls, self.replayed_calls, self.dropped_replies
        ))
    }

    /// Asserts that an individual denied/replayed/invalid step caused zero change (`after == before`).
    pub fn verify_zero_mutation(label: &str, before: u64, after: u64) -> Result<(), String> {
        if after == before {
            return Ok(());
        }
        Err(format!(
            "{label}: forbidden mutation on denied/replayed call (owner_effects {before} -> {after})"
        ))
    }
}

/// Match rule for [`DropReplyProxy`] specifying which committed `ResOk` frame to drop on the wire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DropRule {
    /// Drop the next `ResOk` reply to a `config.set` request after `owod` commits it.
    NextConfigSet,
    /// Drop the next `ResOk` reply to a `service.call` targeting `(service_id, action)`.
    NextServiceCall { service_id: String, action: String },
}

impl DropRule {
    fn matches(&self, method: &str, params: &Map<String, Value>) -> bool {
        match self {
            Self::NextConfigSet => method == "config.set",
            Self::NextServiceCall { service_id, action } => {
                method == "service.call"
                    && params.get("service_id").and_then(Value::as_str) == Some(service_id.as_str())
                    && params.get("action").and_then(Value::as_str) == Some(action.as_str())
            }
        }
    }
}

struct DropProxyShared {
    rules: Mutex<VecDeque<DropRule>>,
    last_dropped_ok: Mutex<Option<Map<String, Value>>>,
    dropped_post_commit: AtomicU64,
    stop: AtomicBool,
}

/// Real `AF_UNIX` wire-level fault injector sitting between a caller and `owod.sock` that forwards
/// requests verbatim, waits for the owner's real committed `ResOk` frame, then drops the reply and
/// severs the caller socket so operator-role lost-reply reconciliation can be tested deterministically.
pub struct DropReplyProxy {
    proxy_sock: PathBuf,
    shared: Arc<DropProxyShared>,
    accept_thread: Option<thread::JoinHandle<()>>,
}

impl DropReplyProxy {
    /// Binds a hardened `0600` non-blocking UDS proxy at `proxy_sock` forwarding traffic to `upstream_sock`.
    pub fn start(proxy_sock: PathBuf, upstream_sock: PathBuf) -> Result<Self, CtlError> {
        validate_socket_path(&proxy_sock)?;
        let parent = proxy_sock.parent().ok_or_else(|| CtlError::InvalidPath {
            path: proxy_sock.display().to_string(),
            reason: "proxy socket path has no parent directory".into(),
        })?;
        ensure_socket_dir(parent)?;
        let _ = fs::remove_file(&proxy_sock);
        let listener = {
            let _umask = UmaskGuard::restrict_077()?;
            UnixListener::bind(&proxy_sock).map_err(|err| {
                CtlError::io(format!("bind proxy socket {}", proxy_sock.display()), err)
            })?
        };
        fs::set_permissions(&proxy_sock, fs::Permissions::from_mode(0o600)).map_err(|err| {
            CtlError::io(format!("chmod 0600 {}", proxy_sock.display()), err)
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|err| CtlError::io("set proxy listener nonblocking", err))?;

        let shared = Arc::new(DropProxyShared {
            rules: Mutex::new(VecDeque::new()),
            last_dropped_ok: Mutex::new(None),
            dropped_post_commit: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        let shared_bg = Arc::clone(&shared);

        let accept_thread = thread::spawn(move || {
            let mut relay_handles: Vec<thread::JoinHandle<()>> = Vec::new();
            let listen_fd = listener.as_raw_fd();
            while !shared_bg.stop.load(Ordering::Acquire) {
                reap_finished_handles(&mut relay_handles);
                match wait_ready(listen_fd, PollInterest::Readable, Duration::from_millis(20)) {
                    Ok(ready) if ready.readable => loop {
                        match listener.accept() {
                            Ok((client_stream, _)) => {
                                // Clear nonblocking inherited on some BSDs before sync framing.
                                let _ = client_stream.set_nonblocking(false);
                                let upstream = upstream_sock.clone();
                                let state = Arc::clone(&shared_bg);
                                relay_handles.push(thread::spawn(move || {
                                    relay_connection(client_stream, &upstream, &state);
                                }));
                            }
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    ErrorKind::WouldBlock
                                        | ErrorKind::Interrupted
                                        | ErrorKind::ConnectionAborted
                                ) =>
                            {
                                break;
                            }
                            Err(_) => {
                                shared_bg.stop.store(true, Ordering::Release);
                                break;
                            }
                        }
                    },
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            for h in relay_handles {
                let _ = h.join();
            }
        });

        Ok(Self {
            proxy_sock,
            shared,
            accept_thread: Some(accept_thread),
        })
    }

    /// Returns the `AF_UNIX` path callers should connect to in order to route through this proxy.
    #[must_use]
    pub fn proxy_socket(&self) -> &Path {
        &self.proxy_sock
    }

    /// Arms a post-commit reply drop rule (FIFO queue).
    pub fn arm(&self, rule: DropRule) {
        if let Ok(mut guard) = self.shared.rules.lock() {
            guard.push_back(rule);
        }
    }

    /// Total committed `ResOk` frames intercepted and dropped after owner commit.
    #[must_use]
    pub fn dropped_post_commit_count(&self) -> u64 {
        self.shared.dropped_post_commit.load(Ordering::Acquire)
    }

    /// Returns the payload of the most recently dropped committed `ResOk` frame, if any.
    #[must_use]
    pub fn last_dropped_ok_result(&self) -> Option<Map<String, Value>> {
        self.shared
            .last_dropped_ok
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }
}

impl Drop for DropReplyProxy {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.proxy_sock);
    }
}

fn reap_finished_handles(handles: &mut Vec<thread::JoinHandle<()>>) {
    let mut i = 0;
    while i < handles.len() {
        if handles[i].is_finished() {
            let done = handles.swap_remove(i);
            let _ = done.join();
        } else {
            i += 1;
        }
    }
}

fn try_pop_matching_rule(
    rules: &Mutex<VecDeque<DropRule>>,
    method: &str,
    params: &Map<String, Value>,
) -> bool {
    let Ok(mut guard) = rules.lock() else {
        return false;
    };
    if guard.front().is_some_and(|rule| rule.matches(method, params)) {
        let _ = guard.pop_front();
        return true;
    }
    false
}

fn relay_connection(mut client: UnixStream, upstream_sock: &Path, shared: &DropProxyShared) {
    let Ok(mut upstream) = UnixStream::connect(upstream_sock) else {
        drop(client);
        return;
    };
    let io_timeout = Some(Duration::from_secs(3));
    let _ = client.set_read_timeout(io_timeout);
    let _ = client.set_write_timeout(io_timeout);
    let _ = upstream.set_read_timeout(io_timeout);
    let _ = upstream.set_write_timeout(io_timeout);

    let client_fd = client.as_raw_fd();
    let upstream_fd = upstream.as_raw_fd();
    let mut armed_ids: HashSet<u64> = HashSet::new();

    while !shared.stop.load(Ordering::Acquire) {
        let mut fds = [
            libc::pollfd {
                fd: client_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: upstream_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` is a valid 2-element stack array and `20` ms is a finite timeout.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 20) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            continue;
        }

        let client_rev = fds[0].revents;
        if (client_rev & libc::POLLIN) != 0 {
            match read_frame(&mut client, MAX_FRAME_BYTES) {
                Ok(env) => {
                    if let Envelope::Req {
                        id,
                        ref method,
                        ref params,
                    } = env
                        && try_pop_matching_rule(&shared.rules, method, params)
                    {
                        armed_ids.insert(id);
                    }
                    if write_frame(&mut upstream, &env, MAX_FRAME_BYTES).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        } else if (client_rev & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            break;
        }

        let upstream_rev = fds[1].revents;
        if (upstream_rev & libc::POLLIN) != 0 {
            match read_frame(&mut upstream, MAX_FRAME_BYTES) {
                Ok(env) => match env {
                    Envelope::ResOk { id, ref result } if armed_ids.remove(&id) => {
                        if let Ok(mut slot) = shared.last_dropped_ok.lock() {
                            *slot = Some(result.clone());
                        }
                        shared.dropped_post_commit.fetch_add(1, Ordering::AcqRel);
                        // Dropping `client` right after `break` severs the UDS connection
                        // cleanly without calling libc shutdown or importing network types.
                        break;
                    }
                    Envelope::ResErr { id, .. } => {
                        armed_ids.remove(&id);
                        if write_frame(&mut client, &env, MAX_FRAME_BYTES).is_err() {
                            break;
                        }
                    }
                    other => {
                        if write_frame(&mut client, &other, MAX_FRAME_BYTES).is_err() {
                            break;
                        }
                    }
                },
                Err(_) => break,
            }
        } else if (upstream_rev & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            break;
        }
    }

    drop(client);
    drop(upstream);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix64_and_parse_seed_are_deterministic() {
        assert_eq!(parse_seed_str("0x628"), Some(0x628));
        assert_eq!(parse_seed_str("0XCAFE"), Some(0xCAFE));
        assert_eq!(parse_seed_str("12345"), Some(12_345));
        assert_eq!(parse_seed_str("not-a-seed"), None);

        let mut a = SplitMix64::new(0x0628_CAFE_BABE);
        let mut b = SplitMix64::new(0x0628_CAFE_BABE);
        for _ in 0..64 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
    }

    #[test]
    fn shrink_failing_sequence_reduces_noisy_trace_to_exact_minimal_pair() {
        #[derive(Clone, Debug, PartialEq, Eq)]
        enum ToyOp {
            Noise(u8),
            Arm(u8),
            Fire(u8),
        }

        let trace = vec![
            ToyOp::Noise(1),
            ToyOp::Noise(2),
            ToyOp::Arm(3),
            ToyOp::Noise(4),
            ToyOp::Arm(7),
            ToyOp::Noise(5),
            ToyOp::Fire(3),
            ToyOp::Noise(6),
            ToyOp::Fire(7),
            ToyOp::Noise(8),
        ];
        let shrunk = shrink_failing_sequence(&trace, |ops| {
            let mut armed = false;
            for op in ops {
                match op {
                    ToyOp::Arm(7) => armed = true,
                    ToyOp::Fire(7) if armed => return true,
                    _ => {}
                }
            }
            false
        });
        assert_eq!(shrunk, vec![ToyOp::Arm(7), ToyOp::Fire(7)]);
    }

    #[test]
    fn effect_counter_catches_missing_and_duplicate_effects() {
        let mut counter = EffectCounter::new(0);
        counter.record_committed(1);
        counter.record_denied();
        counter.record_replayed();
        assert!(counter.verify_owner_effects("ok", 1).is_ok());

        let dup = counter.verify_owner_effects("dup", 2);
        assert!(dup.is_err());
        assert!(dup.err().is_some_and(|e| e.contains("duplicate")));

        let miss = counter.verify_owner_effects("miss", 0);
        assert!(miss.is_err());
        assert!(miss.err().is_some_and(|e| e.contains("missing")));

        assert!(EffectCounter::verify_zero_mutation("clean", 3, 3).is_ok());
        assert!(EffectCounter::verify_zero_mutation("mutated", 3, 4).is_err());
    }
}
