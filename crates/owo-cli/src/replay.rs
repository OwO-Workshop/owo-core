//! Deterministic control-plane event replay (`owo replay`, `CHARTER.md` §7).
//!
//! Uses the same pure `replay_step(state, frame)` reducer and secret scrubbing rules as
//! `owo-mux`'s `Cmd+M x2` Wire Inspector so offline JSONL/stdin streams and live `owod`
//! `log.query` streams reduce identically with zero direct SQLite dependency.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::rpc_client::{RpcClient, RpcError};
use crate::{io_err, open_regular_nofollow, reject_traversal, write_pretty_json};

/// Maximum JSONL stream size accepted in a single offline replay (`16 MiB`).
const MAX_REPLAY_STREAM_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum JSONL frames processed in a single replay invocation.
const MAX_REPLAY_FRAMES: usize = 100_000;

/// Single normalized control-plane frame fed into [`replay_step`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayFrame {
    pub seq: u64,
    pub ts_ms: u64,
    pub src: String,
    pub dst: String,
    pub method: String,
    pub payload: Value,
}

/// Pure deterministic state computed by [`replay_step`], matching `owo_mux::monitor_wire::ReplaySummary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaySummary {
    pub seq: u64,
    pub mode: String,
    pub config_rev: u64,
    pub active_session: String,
    pub link_state: String,
    pub last_method: String,
    pub frame_count: usize,
}

impl Default for ReplaySummary {
    fn default() -> Self {
        Self {
            seq: 0,
            mode: "clean-studio".to_owned(),
            config_rev: 0,
            active_session: "mux-dev".to_owned(),
            link_state: "connected".to_owned(),
            last_method: "none".to_owned(),
            frame_count: 0,
        }
    }
}

impl ReplaySummary {
    /// Serializes this replay summary to deterministic JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        json!({
            "seq": self.seq,
            "mode": self.mode,
            "config_rev": self.config_rev,
            "active_session": self.active_session,
            "link_state": self.link_state,
            "last_method": self.last_method,
            "frame_count": self.frame_count,
        })
    }
}

/// Parsed CLI options for `owo replay`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayOptions {
    /// `Some(None)` = read stdin (`--input -`), `Some(Some(p))` = read file, `None` = query `owod`.
    pub input: Option<Option<PathBuf>>,
    pub until_seq: Option<u64>,
    pub limit: Option<usize>,
}

/// Parses arguments for `owo replay [--input <path|->] [--until-seq <seq>] [--limit <n>]`.
pub fn parse_replay_args(args: &[String]) -> Result<ReplayOptions, RpcError> {
    let mut input: Option<Option<PathBuf>> = None;
    let mut until_seq: Option<u64> = None;
    let mut limit: Option<usize> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        match args[idx].as_str() {
            "--input" => {
                if input.is_some() {
                    return Err(RpcError::InvalidArgument(
                        "duplicate --input flag for 'owo replay'".to_owned(),
                    ));
                }
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--input requires a file path or '-'".to_owned())
                })?;
                if raw == "-" {
                    input = Some(None);
                } else {
                    let path = PathBuf::from(raw);
                    reject_traversal(&path, "--input")?;
                    input = Some(Some(path));
                }
                idx += 2;
            }
            "--until-seq" => {
                if until_seq.is_some() {
                    return Err(RpcError::InvalidArgument(
                        "duplicate --until-seq flag for 'owo replay'".to_owned(),
                    ));
                }
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument(
                        "--until-seq requires a non-negative integer".to_owned(),
                    )
                })?;
                let parsed = raw.parse::<u64>().map_err(|_| {
                    RpcError::InvalidArgument(format!("invalid --until-seq value '{raw}'"))
                })?;
                until_seq = Some(parsed);
                idx += 2;
            }
            "--limit" => {
                if limit.is_some() {
                    return Err(RpcError::InvalidArgument(
                        "duplicate --limit flag for 'owo replay'".to_owned(),
                    ));
                }
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--limit requires a positive integer".to_owned())
                })?;
                let parsed = raw
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=MAX_REPLAY_FRAMES).contains(n))
                    .ok_or_else(|| {
                        RpcError::InvalidArgument(format!(
                            "invalid --limit value '{raw}' (must be 1..={MAX_REPLAY_FRAMES})"
                        ))
                    })?;
                limit = Some(parsed);
                idx += 2;
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unknown argument '{other}' (usage: owo replay [--input <path|->] [--until-seq <seq>] [--limit <n>])"
                )));
            }
        }
    }

    Ok(ReplayOptions {
        input,
        until_seq,
        limit,
    })
}

/// Pure deterministic reducer `step(state, frame)` matching `owo_mux::monitor_wire::replay_step`.
#[must_use]
pub fn replay_step(mut state: ReplaySummary, frame: &ReplayFrame) -> ReplaySummary {
    state.seq = frame.seq;
    state.last_method.clone_from(&frame.method);
    state.frame_count = state.frame_count.saturating_add(1);
    if let Some(obj) = frame.payload.as_object() {
        if frame.method == "hello"
            || frame.method == "hello.peer"
            || frame.method == "config.get"
            || frame.method == "config.set"
        {
            if let Some(mode) = obj
                .get("display_mode")
                .or_else(|| obj.get("mode"))
                .and_then(Value::as_str)
            {
                state.mode = mode.to_owned();
            }
        }
        if let Some(rev) = obj.get("config_rev").and_then(Value::as_u64) {
            state.config_rev = rev;
        }
        if let Some(sess) = obj.get("session").and_then(Value::as_str) {
            state.active_session = sess.to_owned();
        }
        if let Some(link) = obj.get("link_state").and_then(Value::as_str) {
            state.link_state = link.to_owned();
        }
    }
    state
}

/// Reduces an ordered frame slice deterministically up to optional `until_seq`.
#[must_use]
pub fn reduce_frames(frames: &[ReplayFrame], until_seq: Option<u64>) -> ReplaySummary {
    frames
        .iter()
        .filter(|f| until_seq.is_none_or(|cutoff| f.seq <= cutoff))
        .fold(ReplaySummary::default(), replay_step)
}

/// Parses and reduces a bounded JSONL stream fail-closed, rejecting malformed lines.
pub fn replay_jsonl_reader<R: BufRead>(
    reader: R,
    until_seq: Option<u64>,
    limit: Option<usize>,
) -> Result<ReplaySummary, RpcError> {
    let mut limited = reader.take(MAX_REPLAY_STREAM_BYTES + 1);
    let mut bytes_read = 0u64;
    let mut line = String::new();
    let mut line_no = 0usize;
    let mut frames = Vec::new();
    let max_frames = limit.unwrap_or(MAX_REPLAY_FRAMES);

    loop {
        line.clear();
        let n = limited
            .read_line(&mut line)
            .map_err(|err| io_err("read replay stream", err))?;
        if n == 0 {
            break;
        }
        bytes_read = bytes_read.saturating_add(n as u64);
        if bytes_read > MAX_REPLAY_STREAM_BYTES {
            return Err(RpcError::Protocol(format!(
                "replay stream exceeds {MAX_REPLAY_STREAM_BYTES}-byte limit"
            )));
        }
        line_no += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if frames.len() >= max_frames {
            if limit.is_some() {
                break;
            }
            return Err(RpcError::Protocol(format!(
                "replay stream exceeds {MAX_REPLAY_FRAMES}-frame limit"
            )));
        }
        let val: Value = serde_json::from_str(trimmed).map_err(|err| {
            RpcError::InvalidArgument(format!("malformed JSON on replay line {line_no}: {err}"))
        })?;
        let obj = val.as_object().ok_or_else(|| {
            RpcError::InvalidArgument(format!("replay line {line_no} must be a JSON object"))
        })?;
        let fallback_seq = (frames.len() + 1) as u64;
        frames.push(parse_frame_object(obj, fallback_seq, line_no)?);
    }

    Ok(reduce_frames(&frames, until_seq))
}

/// Parses and reduces a regular `O_NOFOLLOW` JSONL file fail-closed.
pub fn replay_jsonl_file(
    path: &Path,
    until_seq: Option<u64>,
    limit: Option<usize>,
) -> Result<ReplaySummary, RpcError> {
    reject_traversal(path, "--input")?;
    let file = open_regular_nofollow(path)?;
    replay_jsonl_reader(BufReader::new(file), until_seq, limit)
}

/// CLI entrypoint for `owo replay`.
pub fn run_replay_cli<R: BufRead, W: Write>(
    args: &[String],
    stdin: R,
    stdout: &mut W,
) -> Result<(), RpcError> {
    let opts = parse_replay_args(args)?;
    let summary = match opts.input {
        Some(Some(ref path)) => replay_jsonl_file(path, opts.until_seq, opts.limit)?,
        Some(None) => replay_jsonl_reader(stdin, opts.until_seq, opts.limit)?,
        None => replay_from_owod(opts.until_seq, opts.limit)?,
    };
    write_pretty_json(stdout, &summary.to_json_value())
}

fn replay_from_owod(
    until_seq: Option<u64>,
    limit: Option<usize>,
) -> Result<ReplaySummary, RpcError> {
    let mut rpc = RpcClient::connect_default()?;
    let mut params = Map::new();
    if let Some(lim) = limit {
        params.insert("limit".to_owned(), Value::from(lim as u64));
    }
    let resp = rpc.call_raw("log.query", params)?;
    let records = resp
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::Protocol("owod log.query response missing 'records' array".to_owned())
        })?;
    let mut frames = Vec::with_capacity(records.len());
    for (idx, item) in records.iter().enumerate() {
        let obj = item.as_object().ok_or_else(|| {
            RpcError::Protocol(format!("owod log.query record[{idx}] is not a JSON object"))
        })?;
        frames.push(parse_frame_object(obj, (idx + 1) as u64, idx + 1)?);
    }
    Ok(reduce_frames(&frames, until_seq))
}

fn parse_frame_object(
    obj: &Map<String, Value>,
    fallback_seq: u64,
    line_no: usize,
) -> Result<ReplayFrame, RpcError> {
    let seq = match obj.get("seq").or_else(|| obj.get("id")) {
        Some(v) => v.as_u64().ok_or_else(|| {
            RpcError::InvalidArgument(format!(
                "replay line {line_no} field 'seq' must be a non-negative integer"
            ))
        })?,
        None => fallback_seq,
    };
    let ts_ms = obj.get("ts_ms").and_then(Value::as_u64).unwrap_or(0);
    let src = obj
        .get("src")
        .or_else(|| obj.get("service"))
        .and_then(Value::as_str)
        .unwrap_or("owod")
        .to_owned();
    let dst = obj
        .get("dst")
        .and_then(Value::as_str)
        .unwrap_or("owod")
        .to_owned();
    let method = obj
        .get("method")
        .or_else(|| obj.get("message"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            RpcError::InvalidArgument(format!(
                "replay line {line_no} missing non-empty string 'method' or 'message'"
            ))
        })?
        .to_owned();
    let raw_payload = obj
        .get("payload")
        .cloned()
        .unwrap_or_else(|| Value::Object(obj.clone()));
    Ok(ReplayFrame {
        seq,
        ts_ms,
        src,
        dst,
        method,
        payload: scrub_wire_payload(raw_payload),
    })
}

fn is_sensitive_field_name(name: &str) -> bool {
    let norm = name.to_ascii_lowercase().replace('-', "_");
    norm.contains("token")
        || norm.contains("password")
        || norm.contains("passwd")
        || norm.contains("passphrase")
        || norm.contains("secret")
        || norm.contains("authorization")
        || norm.contains("credential")
        || norm.contains("cookie")
        || norm.contains("bearer")
        || norm.contains("jwt")
        || norm.contains("apikey")
        || norm.ends_with("_key")
}

fn scrub_string_value(s: String) -> Value {
    if s.starts_with("keychain://") || s.starts_with("x-owo-secret-ref://") {
        return Value::String(s);
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("bearer ")
        || s.starts_with("ghp_")
        || s.starts_with("gho_")
        || s.starts_with("AKIA")
    {
        return Value::String("[REDACTED]".to_owned());
    }
    Value::String(s)
}

/// Recursively scrubs sensitive JSON keys and raw credential strings before replay reduction.
#[must_use]
pub fn scrub_wire_payload(val: Value) -> Value {
    match val {
        Value::Object(map) => {
            let sibling_key_sensitive = map
                .get("key")
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)
                .is_some_and(is_sensitive_field_name);
            let mut clean = Map::with_capacity(map.len());
            for (k, v) in map {
                let redact_sibling = sibling_key_sensitive
                    && matches!(k.as_str(), "value" | "old_value" | "new_value");
                if is_sensitive_field_name(&k) || redact_sibling {
                    clean.insert(k, Value::String("[REDACTED]".to_owned()));
                } else {
                    clean.insert(k, scrub_wire_payload(v));
                }
            }
            Value::Object(clean)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(scrub_wire_payload).collect()),
        Value::String(s) => scrub_string_value(s),
        other => other,
    }
}
