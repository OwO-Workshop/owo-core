//! `owo-auth-probe` — Read-only fleet auth expiry/login probe helper.
//!
//! Probes configured CLI auth providers (`InfraCli`: `gh`, `tailscale`, `aws`; legacy
//! `AgentSession`: `agy`, `claude`, `codex`, `gemini`, `grok`), parses metadata-only status
//! and expiry without touching raw credentials, and submits `auth.probe_report` RPCs to `owod`
//! (`service_id = "auth"`). `ModelApi` and `CloudAuth` providers are probed inside `owo-authd`
//! by Keychain presence and expiry rather than CLI subprocesses.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_authd::probe::{
    build_probe_report_payload, fetch_auth_targets_from_owod, probe_provider_with_executor,
    submit_probe_reports_to_owod, AuthProbeTargets, CliProbeExecutor, ProbeObservation,
    SystemCliProbeExecutor,
};
use owo_authd::{
    validate_concrete_host_id, validate_slug, AuthProvider, ProfileStatus, ProviderKind,
    ALL_PROVIDERS,
};
use owo_ctl::RESERVED_HOST_LOCAL;
use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
struct ProbeCliArgs {
    version: bool,
    dry_run: bool,
    socket_path: Option<PathBuf>,
    host_id: String,
    providers: Vec<AuthProvider>,
    profiles: Vec<String>,
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<ProbeCliArgs, String> {
    let mut iter = args.into_iter();
    let _bin = iter.next();
    let mut out = ProbeCliArgs {
        version: false,
        dry_run: false,
        socket_path: None,
        host_id: RESERVED_HOST_LOCAL.to_owned(),
        providers: Vec::new(),
        profiles: Vec::new(),
    };
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--version" => out.version = true,
            "--once" => {}
            "--dry-run" => out.dry_run = true,
            "--socket" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--socket requires a path".to_owned())?;
                out.socket_path = Some(PathBuf::from(val));
            }
            "--host-id" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--host-id requires a concrete host_id".to_owned())?;
                out.host_id =
                    validate_concrete_host_id(Some(&val)).map_err(|err| err.to_string())?;
            }
            "--provider" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--provider requires a provider name".to_owned())?;
                let prov = AuthProvider::from_str(&val).map_err(|err| err.to_string())?;
                if !out.providers.contains(&prov) {
                    out.providers.push(prov);
                }
            }
            "--profile" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--profile requires a profile slug".to_owned())?;
                validate_slug("profile", &val).map_err(|err| err.to_string())?;
                if !out.profiles.contains(&val) {
                    out.profiles.push(val);
                }
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(out)
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn collect_observations(
    executor: &dyn CliProbeExecutor,
    providers: &[AuthProvider],
    profiles_by_provider: &BTreeMap<AuthProvider, Vec<String>>,
    now_ms: u64,
) -> Vec<ProbeObservation> {
    let mut out = Vec::new();
    for &provider in providers {
        let known = profiles_by_provider
            .get(&provider)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        out.extend(probe_provider_with_executor(
            executor, provider, known, now_ms,
        ));
    }
    out
}

/// Separate one-shot process. Never pass raw provider output through Control.
fn workspace(providers: &[String], executor: &dyn CliProbeExecutor) -> Result<Value, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    workspace_in_dir(&cwd, providers, executor)
}

const MAX_LOCAL_TICKET_BYTES: u64 = 256 * 1024;
const MAX_LOCAL_TICKETS: usize = 50;

fn is_placeholder_cwd(path: &Path) -> bool {
    path.as_os_str().is_empty() || path == Path::new("/")
}

fn classify_local_ticket_state(raw_state: &str, labels: &[String]) -> &'static str {
    let state = raw_state.trim().to_ascii_lowercase();
    if matches!(state.as_str(), "closed" | "done") {
        return "closed";
    }
    if matches!(state.as_str(), "blocked" | "needs-human" | "needs_human") {
        return "blocked";
    }
    if matches!(
        state.as_str(),
        "in_progress" | "in-progress" | "wip" | "working"
    ) {
        return "in_progress";
    }
    if labels.iter().any(|l| {
        matches!(
            l.trim().to_ascii_lowercase().as_str(),
            "blocked" | "needs-human" | "needs_human"
        )
    }) {
        return "blocked";
    }
    if labels.iter().any(|l| {
        let low = l.trim().to_ascii_lowercase();
        low.starts_with("runbook:")
            || matches!(
                low.as_str(),
                "in_progress" | "in-progress" | "wip" | "working"
            )
    }) {
        return "in_progress";
    }
    "open"
}

fn parse_ticket_number(id: &str, fallback_seq: u64) -> u64 {
    id.trim()
        .strip_prefix('#')
        .unwrap_or(id.trim())
        .parse::<u64>()
        .unwrap_or(fallback_seq)
}

fn local_issue_json(
    id: String,
    number: u64,
    title: String,
    state: &str,
    labels: Vec<String>,
    body: &str,
    repo_label: &str,
) -> Value {
    let label_values: Vec<Value> = labels
        .into_iter()
        .map(|name| serde_json::json!({ "name": name }))
        .collect();
    let capped_body: String = body.chars().take(1024).collect();
    serde_json::json!({
        "number": number,
        "id": id,
        "title": title,
        "state": state,
        "labels": label_values,
        "body": capped_body,
        "repo": repo_label,
        "url": Value::Null,
    })
}

/// Parses `docs/agents/issue-tracker.md` tables (`| ID | Title | Status | Labels |`) and
/// checklists (`- [ ] #12 Title`) into `gh issue list`-compatible JSON rows.
fn parse_issue_tracker_markdown(content: &str, repo_label: &str) -> Vec<Value> {
    let mut issues = Vec::new();
    let mut next_seq = 1u64;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('|') && line.ends_with('|') {
            let cells: Vec<&str> = line
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            if cells.len() < 2 {
                continue;
            }
            if cells.iter().all(|c| {
                !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' '))
            }) {
                continue;
            }
            let first_low = cells[0].to_ascii_lowercase();
            if matches!(first_low.as_str(), "id" | "#" | "ticket" | "issue") {
                continue;
            }
            let id = cells[0].trim_matches('`').to_owned();
            let title = cells[1].to_owned();
            if id.is_empty() || title.is_empty() {
                continue;
            }
            let raw_state = cells.get(2).copied().unwrap_or("open");
            let labels: Vec<String> = cells
                .get(3)
                .map(|raw| {
                    raw.split(',')
                        .map(|s| s.trim().trim_matches('`').to_owned())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let state = classify_local_ticket_state(raw_state, &labels);
            let number = parse_ticket_number(&id, next_seq);
            next_seq = next_seq.saturating_add(1);
            if issues.len() >= MAX_LOCAL_TICKETS {
                break;
            }
            issues.push(local_issue_json(
                id,
                number,
                title,
                state,
                labels,
                "Local ticket from issue-tracker.md",
                repo_label,
            ));
            continue;
        }

        let checklist = line
            .strip_prefix("- [ ] ")
            .or_else(|| line.strip_prefix("* [ ] "))
            .map(|rest| ("open", rest))
            .or_else(|| {
                line.strip_prefix("- [x] ")
                    .or_else(|| line.strip_prefix("- [X] "))
                    .or_else(|| line.strip_prefix("* [x] "))
                    .or_else(|| line.strip_prefix("* [X] "))
                    .map(|rest| ("closed", rest))
            });
        if let Some((raw_state, rest)) = checklist {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (id, title) = match trimmed.split_once(char::is_whitespace) {
                Some((first, tail)) if first.starts_with('#') || first.contains('-') => (
                    first.trim_matches('*').trim_matches('`').to_owned(),
                    tail.trim().to_owned(),
                ),
                _ => (format!("#{next_seq}"), trimmed.to_owned()),
            };
            if title.is_empty() {
                continue;
            }
            let number = parse_ticket_number(&id, next_seq);
            next_seq = next_seq.saturating_add(1);
            let state = classify_local_ticket_state(raw_state, &[]);
            if issues.len() >= MAX_LOCAL_TICKETS {
                break;
            }
            issues.push(local_issue_json(
                id,
                number,
                title,
                state,
                Vec::new(),
                "Local ticket from issue-tracker.md",
                repo_label,
            ));
        }
    }

    issues
}

fn parse_local_ticket_file(
    path: &Path,
    repo_label: &str,
    fallback_seq: u64,
) -> Result<Option<Value>, String> {
    let Some(stem) = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('.'))
    else {
        return Ok(None);
    };
    let content = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if owo_ctl::is_permission_denied_io_error(&err) => {
            return Err(format!("Operation not permitted: {err}"));
        }
        Err(_) => return Ok(None),
    };
    let mut title: Option<String> = None;
    let mut raw_state = "open".to_owned();
    let mut labels: Vec<String> = Vec::new();
    for line in content.lines().take(24) {
        let trimmed = line.trim();
        if title.is_none() {
            if let Some(h) = trimmed.strip_prefix("# ") {
                let t = h.trim();
                if !t.is_empty() {
                    title = Some(t.to_owned());
                    continue;
                }
            }
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(val) = lower
            .strip_prefix("status:")
            .or_else(|| lower.strip_prefix("state:"))
        {
            let v = val.trim();
            if !v.is_empty() {
                raw_state = v.to_owned();
            }
        } else if lower.starts_with("labels:") {
            if let Some((_, raw_labels)) = trimmed.split_once(':') {
                labels = raw_labels
                    .trim()
                    .trim_matches(|c| c == '[' || c == ']')
                    .split(',')
                    .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
        }
    }
    let id = if stem.chars().all(|c| c.is_ascii_digit()) {
        format!("#{stem}")
    } else {
        stem.to_owned()
    };
    let number = parse_ticket_number(&id, fallback_seq);
    let state = classify_local_ticket_state(&raw_state, &labels);
    let body = content.trim();
    let body = if body.is_empty() {
        "No description provided."
    } else {
        body
    };
    Ok(Some(local_issue_json(
        id,
        number,
        title.unwrap_or_else(|| stem.to_owned()),
        state,
        labels,
        body,
        repo_label,
    )))
}

/// Scans `cwd` (and its enclosing git root if different) for local markdown tickets in
/// `docs/agents/issue-tracker.md` or `tickets/*.md`, propagating macOS TCC `EPERM` errors.
fn scan_local_tickets_in_dir(
    cwd: &Path,
    git_root: Option<&Path>,
) -> Result<Option<Vec<Value>>, String> {
    if is_placeholder_cwd(cwd) {
        return Ok(None);
    }
    let root = git_root.unwrap_or(cwd);
    let repo_label = root
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("workspace")
        .to_owned();

    let mut bases: Vec<&Path> = vec![cwd];
    if let Some(gr) = git_root {
        if gr != cwd {
            bases.push(gr);
        }
    }

    for &base in &bases {
        let tracker = base.join("docs").join("agents").join("issue-tracker.md");
        match std::fs::symlink_metadata(&tracker) {
            Ok(meta) if meta.is_file() && meta.len() <= MAX_LOCAL_TICKET_BYTES => {
                let content = std::fs::read_to_string(&tracker).map_err(|err| {
                    if owo_ctl::is_permission_denied_io_error(&err) {
                        format!("Operation not permitted: {err}")
                    } else {
                        err.to_string()
                    }
                })?;
                return Ok(Some(parse_issue_tracker_markdown(&content, &repo_label)));
            }
            Err(err) if owo_ctl::is_permission_denied_io_error(&err) => {
                return Err(format!("Operation not permitted: {err}"));
            }
            _ => {}
        }
    }

    for &base in &bases {
        let tickets_dir = base.join("tickets");
        match std::fs::symlink_metadata(&tickets_dir) {
            Ok(meta) if meta.is_dir() => {
                let rd = std::fs::read_dir(&tickets_dir).map_err(|err| {
                    if owo_ctl::is_permission_denied_io_error(&err) {
                        format!("Operation not permitted: {err}")
                    } else {
                        err.to_string()
                    }
                })?;
                let mut md_paths: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                            && std::fs::symlink_metadata(p).is_ok_and(|m| {
                                m.is_file() && m.len() <= MAX_LOCAL_TICKET_BYTES
                            })
                    })
                    .collect();
                md_paths.sort();
                md_paths.truncate(MAX_LOCAL_TICKETS);
                let mut tickets = Vec::with_capacity(md_paths.len());
                for (idx, path) in md_paths.iter().enumerate() {
                    let seq = u64::try_from(idx.saturating_add(1)).unwrap_or(u64::MAX);
                    if let Some(issue) = parse_local_ticket_file(path, &repo_label, seq)? {
                        tickets.push(issue);
                    }
                }
                return Ok(Some(tickets));
            }
            Err(err) if owo_ctl::is_permission_denied_io_error(&err) => {
                return Err(format!("Operation not permitted: {err}"));
            }
            _ => {}
        }
    }

    Ok(None)
}

fn issue_dedup_key(row: &Value) -> Option<String> {
    row.get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .or_else(|| {
            row.get("number")
                .and_then(Value::as_u64)
                .map(|n| format!("#{n}"))
        })
}

fn merge_gh_and_local_issues(mut gh_rows: Vec<Value>, local_rows: Vec<Value>) -> Vec<Value> {
    let mut seen = std::collections::BTreeSet::new();
    for row in &gh_rows {
        if let Some(key) = issue_dedup_key(row) {
            seen.insert(key);
        }
    }
    for row in local_rows {
        let is_new = issue_dedup_key(&row).is_none_or(|key| seen.insert(key));
        if is_new {
            gh_rows.push(row);
        }
    }
    gh_rows
}

fn workspace_in_dir(
    cwd: &Path,
    providers: &[String],
    executor: &dyn CliProbeExecutor,
) -> Result<Value, String> {
    let enabled = |p: AuthProvider| providers.iter().any(|name| name == p.as_str());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis() as u64;
    let mut git_root: Option<PathBuf> = None;
    for dir in cwd.ancestors() {
        match std::fs::symlink_metadata(dir.join(".git")) {
            Ok(_) => {
                git_root = Some(dir.to_path_buf());
                break;
            }
            Err(err) if owo_ctl::is_permission_denied_io_error(&err) => {
                return Err(format!("Operation not permitted: {err}"));
            }
            Err(_) => {}
        }
    }
    let local_issues = scan_local_tickets_in_dir(cwd, git_root.as_deref())?;
    let issues = if enabled(AuthProvider::Gh) && git_root.is_some() {
        let output = executor.run_probe(
            "gh",
            &[
                "issue",
                "list",
                "--state",
                "open",
                "--limit",
                "25",
                "--json",
                "number,title,state,labels,body,url",
            ],
        );
        if output.exit_ok {
            let gh_rows = serde_json::from_str::<Vec<Value>>(&output.stdout)
                .ok()
                .map(|mut rows| {
                    for row in &mut rows {
                        if let Some(body) = row.get("body").and_then(Value::as_str) {
                            row["body"] = Value::String(body.chars().take(1024).collect());
                        }
                    }
                    rows
                });
            match (gh_rows, local_issues) {
                (Some(gh), Some(local)) => Some(merge_gh_and_local_issues(gh, local)),
                (Some(gh), None) => Some(gh),
                (None, Some(local)) => Some(local),
                (None, None) => None,
            }
        } else if owo_ctl::is_permission_denied_message(&output.stderr) {
            return Err("Operation not permitted".to_owned());
        } else {
            local_issues
        }
    } else {
        // Non-git workspace or `gh` disabled: emit local markdown tickets if present,
        // else empty issues so Cache::apply clears failed/stale.
        Some(local_issues.unwrap_or_default())
    };
    let profiles = [AuthProvider::Gh, AuthProvider::Agy, AuthProvider::Tailscale]
        .into_iter()
        .filter(|p| enabled(*p))
        .flat_map(|p| probe_provider_with_executor(executor, p, &[], now))
        .collect::<Vec<_>>();
    let quota = if enabled(AuthProvider::Agy) {
        let usage = executor.run_probe("agy", &["usage", "--json"]);
        usage
            .exit_ok
            .then(|| owo_ctl::agent_profile::parse_agy_usage_json(&usage.stdout, now))
            .flatten()
    } else {
        None
    };
    Ok(serde_json::json!({
        "profiles": profiles,
        "issues": issues,
        "quota": quota
    }))
}

fn run() -> Result<(), String> {
    if std::env::args().nth(1).as_deref() == Some("--workspace") {
        let report = workspace(
            &std::env::args().skip(2).collect::<Vec<_>>(),
            &SystemCliProbeExecutor,
        )?;
        println!("{report}");
        return Ok(());
    }
    let cli = parse_args(std::env::args())?;
    if cli.version {
        println!(
            "owo-auth-probe {} (protocol {})",
            env!("CARGO_PKG_VERSION"),
            owo_ctl::PROTOCOL_VERSION
        );
        return Ok(());
    }

    let now_ms = current_unix_ms();
    let executor = SystemCliProbeExecutor;

    if cli.dry_run {
        let providers = if cli.providers.is_empty() {
            ALL_PROVIDERS.to_vec()
        } else {
            cli.providers
        };
        let mut known_by_provider = BTreeMap::new();
        if !cli.profiles.is_empty() {
            for &provider in &providers {
                known_by_provider.insert(provider, cli.profiles.clone());
            }
        }
        let obs = collect_observations(&executor, &providers, &known_by_provider, now_ms);
        let mut payloads = Vec::with_capacity(obs.len());
        for item in &obs {
            let map = build_probe_report_payload(&cli.host_id, item).map_err(|e| e.to_string())?;
            payloads.push(Value::Object(map));
        }
        let encoded = serde_json::to_string_pretty(&payloads).map_err(|e| e.to_string())?;
        println!("{encoded}");
        return Ok(());
    }

    let sock = match cli.socket_path {
        Some(p) => p,
        None => owo_ctl::resolve_socket_path().map_err(|e| e.to_string())?,
    };
    let timeout = Duration::from_secs(2);
    let discovered =
        fetch_auth_targets_from_owod(&sock, timeout, &cli.host_id).unwrap_or_else(|err| {
            eprintln!("owo-auth-probe warning: auth.list failed, probing all providers: {err}");
            AuthProbeTargets {
                enabled_providers: ALL_PROVIDERS.to_vec(),
                profiles_by_provider: BTreeMap::new(),
            }
        });
    let providers = if cli.providers.is_empty() {
        if discovered.enabled_providers.is_empty() {
            ALL_PROVIDERS.to_vec()
        } else {
            discovered.enabled_providers
        }
    } else {
        cli.providers
    };

    let obs = collect_observations(
        &executor,
        &providers,
        &discovered.profiles_by_provider,
        now_ms,
    );
    let (reportable, skipped): (Vec<_>, Vec<_>) = obs
        .into_iter()
        .partition(|o| is_reportable(o, &discovered.profiles_by_provider));
    let outcome = submit_probe_reports_to_owod(&sock, timeout, &cli.host_id, &reportable)
        .map_err(|e| e.to_string())?;
    println!(
        "probed {} profile(s), submitted {} report(s), skipped {} unregistered",
        reportable.len() + skipped.len(),
        outcome.submitted,
        skipped.len()
    );
    rejected_reports_error(&outcome.failures)
}

/// A report is worth sending when `owo-authd` knows the profile, or when it is a logged-in Tier 1
/// CLI account that `auth.probe_report` upserts. Anything else would only come back NOT_FOUND.
fn is_reportable(obs: &ProbeObservation, known: &BTreeMap<AuthProvider, Vec<String>>) -> bool {
    let registered = known
        .get(&obs.provider)
        .is_some_and(|profiles| profiles.contains(&obs.profile));
    let discoverable = obs.provider.kind() == ProviderKind::InfraCli
        && matches!(obs.status, ProfileStatus::Fresh | ProfileStatus::Expiring);
    registered || discoverable
}

/// Prints each rejected report to stderr and fails the run when any report was rejected.
fn rejected_reports_error(failures: &[String]) -> Result<(), String> {
    for failure in failures {
        eprintln!("owo-auth-probe rejected report: {failure}");
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("{} report(s) rejected", failures.len()))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("owo-auth-probe error: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_authd::probe::{
        parse_agy_status, parse_gh_status, parse_rfc3339_unix_ms, parse_tailscale_status,
        CliProbeOutput,
    };
    use owo_authd::{reject_raw_credentials, ProfileStatus};

    fn synthetic_gh_token() -> String {
        let prefix = ["g", "h", "o", "_"].concat();
        format!("{prefix}FakeTokenShouldNeverLeak1234567890")
    }

    #[test]
    fn workspace_filters_disabled_providers_and_caps_issue_previews() -> Result<(), String> {
        struct Fixture;
        impl CliProbeExecutor for Fixture {
            fn run_probe(&self, program: &str, args: &[&str]) -> CliProbeOutput {
                assert_eq!(program, "gh");
                if args.starts_with(&["issue", "list"]) {
                    return CliProbeOutput{exit_ok:true,stdout:serde_json::json!([{"number":1,"title":"Issue","body":"æ".repeat(4000)}]).to_string(),stderr:String::new()};
                }
                MockProbeExecutor.run_probe(program, args)
            }
        }
        let report = workspace(&["gh".to_owned()], &Fixture)?;
        assert_eq!(report["profiles"][0]["profile"], "octocat");
        assert!(!report.to_string().contains(&synthetic_gh_token()));
        // A source archive may be tested without a Git checkout.
        if std::env::current_dir()
            .map_err(|e| e.to_string())?
            .ancestors()
            .any(|dir| dir.join(".git").exists())
        {
            assert_eq!(
                report["issues"][0]["body"]
                    .as_str()
                    .map(|s| s.chars().count()),
                Some(1024)
            );
        }
        let disabled = workspace(&[], &Fixture)?;
        assert_eq!(disabled["profiles"], serde_json::json!([]));
        assert_eq!(disabled["issues"], serde_json::json!([]));
        Ok(())
    }

    #[test]
    fn workspace_distinguishes_non_git_dir_from_actual_gh_cli_failure() -> Result<(), String> {
        struct FailingIssuesFixture;
        impl CliProbeExecutor for FailingIssuesFixture {
            fn run_probe(&self, program: &str, args: &[&str]) -> CliProbeOutput {
                if program == "gh" && args.starts_with(&["issue", "list"]) {
                    return CliProbeOutput {
                        exit_ok: false,
                        stdout: String::new(),
                        stderr: "error connecting to api.github.com".to_owned(),
                    };
                }
                MockProbeExecutor.run_probe(program, args)
            }
        }

        let base = std::env::temp_dir().join(format!("owo-probe-nongit-{}", std::process::id()));
        let non_git = base.join("plain-folder");
        let git_repo = base.join("with-git");
        std::fs::create_dir_all(&non_git).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(git_repo.join(".git")).map_err(|e| e.to_string())?;

        // Non-git folder with `gh` enabled must return empty issues.
        let non_git_report = workspace_in_dir(&non_git, &["gh".to_owned()], &FailingIssuesFixture)?;
        assert_eq!(non_git_report["issues"], serde_json::json!([]));

        // Git repo where `gh issue list` fails must return `issues: null`.
        let git_err_report =
            workspace_in_dir(&git_repo, &["gh".to_owned()], &FailingIssuesFixture)?;
        assert!(git_err_report["issues"].is_null());

        // Git repo with `gh` disabled must return empty issues.
        let disabled_report = workspace_in_dir(&git_repo, &[], &FailingIssuesFixture)?;
        assert_eq!(disabled_report["issues"], serde_json::json!([]));

        std::fs::remove_dir_all(&base).map_err(|e| e.to_string())?;
        Ok(())
    }

    struct MockProbeExecutor;

    impl CliProbeExecutor for MockProbeExecutor {
        fn run_probe(&self, program: &str, _args: &[&str]) -> CliProbeOutput {
            match program {
                "gh" => CliProbeOutput {
                    exit_ok: true,
                    stdout: format!(
                        "github.com\n  ✓ Logged in to github.com account octocat (keyring)\n  - Active account: true\n  - Token: {}\n",
                        synthetic_gh_token()
                    ),
                    stderr: String::new(),
                },
                "tailscale" => CliProbeOutput {
                    exit_ok: true,
                    stdout: r#"{"BackendState":"Running","Self":{"HostName":"dev-mac","KeyExpiry":"2027-01-15T00:30:00Z"},"AuthURL":"https://login.tailscale.com/a/secret"}"#.to_owned(),
                    stderr: String::new(),
                },
                "agy" => CliProbeOutput {
                    exit_ok: true,
                    stdout: r#"{"logged_in":true,"account":"dev@example.com","expires_at":"2027-01-15T00:15:00Z"}"#.to_owned(),
                    stderr: String::new(),
                },
                _ => CliProbeOutput {
                    exit_ok: false,
                    stdout: "not installed".to_owned(),
                    stderr: String::new(),
                },
            }
        }
    }

    #[test]
    fn parses_gh_tailscale_and_agy_and_emits_secret_free_probe_reports(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let now_ms = parse_rfc3339_unix_ms("2027-01-15T00:00:00Z").ok_or("parse now_ms")?;
        let token = synthetic_gh_token();

        let gh = parse_gh_status(
            true,
            &format!(
                "github.com\n  ✓ Logged in to github.com account octocat (keyring)\n  - Active account: true\n  - Token: {token}\n"
            ),
            now_ms,
            None,
        );
        assert_eq!(gh.len(), 1);
        assert_eq!(gh[0].provider, AuthProvider::Gh);
        assert_eq!(gh[0].profile, "octocat");
        assert_eq!(gh[0].status, ProfileStatus::Fresh);

        // Tailscale key expiring in 30 minutes -> Expiring with exact unix_ms.
        let ts_exp = parse_rfc3339_unix_ms("2027-01-15T00:30:00Z").ok_or("parse ts_exp")?;
        let ts = parse_tailscale_status(
            true,
            r#"{"BackendState":"Running","Self":{"HostName":"dev-mac","KeyExpiry":"2027-01-15T00:30:00Z"},"AuthURL":"https://login.tailscale.com/a/secret"}"#,
            now_ms,
            None,
        );
        assert_eq!(ts.len(), 1);
        assert_eq!(ts[0].provider, AuthProvider::Tailscale);
        assert_eq!(ts[0].profile, "dev-mac");
        assert_eq!(ts[0].status, ProfileStatus::Expiring);
        assert_eq!(ts[0].expires_at_unix_ms, Some(ts_exp));

        // Tailscale NeedsLogin maps to NeedsLogin.
        let ts_down = parse_tailscale_status(
            true,
            r#"{"BackendState":"NeedsLogin","Self":{"HostName":"dev-mac","KeyExpiry":"0001-01-01T00:00:00Z"}}"#,
            now_ms,
            Some("corp"),
        );
        assert_eq!(ts_down[0].profile, "corp");
        assert_eq!(ts_down[0].status, ProfileStatus::NeedsLogin);
        assert_eq!(ts_down[0].expires_at_unix_ms, None);

        // AGY JSON status with 15m remaining -> Expiring; expired -> NeedsLogin.
        let agy_exp = parse_rfc3339_unix_ms("2027-01-15T00:15:00Z").ok_or("parse agy_exp")?;
        let agy = parse_agy_status(
            true,
            r#"{"logged_in":true,"account":"dev@example.com","expires_at":"2027-01-15T00:15:00Z"}"#,
            now_ms,
            None,
        );
        assert_eq!(agy[0].provider, AuthProvider::Agy);
        assert_eq!(agy[0].profile, "dev@example.com");
        assert_eq!(agy[0].status, ProfileStatus::Expiring);
        assert_eq!(agy[0].expires_at_unix_ms, Some(agy_exp));

        let agy_text_expired =
            parse_agy_status(false, "Status: not logged in", now_ms, Some("work"));
        assert_eq!(agy_text_expired[0].profile, "work");
        assert_eq!(agy_text_expired[0].status, ProfileStatus::NeedsLogin);

        // Full mock collection emits valid, secret-free `auth.probe_report` payloads.
        let collected = collect_observations(
            &MockProbeExecutor,
            &[AuthProvider::Gh, AuthProvider::Tailscale, AuthProvider::Agy],
            &BTreeMap::new(),
            now_ms,
        );
        assert_eq!(collected.len(), 3);
        for obs in &collected {
            let payload = build_probe_report_payload(RESERVED_HOST_LOCAL, obs)?;
            let serialized = serde_json::to_string(&payload)?;
            reject_raw_credentials("probe_report", &serialized)?;
            assert!(!serialized.contains(&token));
            assert!(!serialized.contains("AuthURL"));
        }
        Ok(())
    }

    #[test]
    fn only_registered_or_discoverable_observations_are_reported() {
        let obs = |provider, profile: &str, status| ProbeObservation {
            provider,
            profile: profile.to_owned(),
            status,
            expires_at_unix_ms: None,
            is_active: None,
        };
        let known = BTreeMap::from([(AuthProvider::Claude, vec!["personal".to_owned()])]);
        assert!(is_reportable(
            &obs(AuthProvider::Gh, "octocat", ProfileStatus::Fresh),
            &known
        ));
        assert!(is_reportable(
            &obs(AuthProvider::Claude, "personal", ProfileStatus::NeedsLogin),
            &known
        ));
        assert!(!is_reportable(
            &obs(AuthProvider::Claude, "default", ProfileStatus::Fresh),
            &known
        ));
        assert!(!is_reportable(
            &obs(
                AuthProvider::Tailscale,
                "dev-mac",
                ProfileStatus::NeedsLogin
            ),
            &known
        ));
    }

    #[test]
    fn rejected_reports_fail_the_run() {
        assert_eq!(rejected_reports_error(&[]), Ok(()));
        assert_eq!(
            rejected_reports_error(&["claude/ghost: NOT_FOUND".to_owned()]),
            Err("1 report(s) rejected".to_owned())
        );
    }

    #[test]
    fn cli_arg_parser_validates_flags_and_rejects_wildcard_host() {
        let parsed = parse_args([
            "owo-auth-probe".into(),
            "--once".into(),
            "--dry-run".into(),
            "--host-id".into(),
            "local".into(),
            "--provider".into(),
            "gh".into(),
            "--profile".into(),
            "octocat".into(),
            "--profile".into(),
            "hubot".into(),
        ]);
        assert!(parsed.is_ok());
        if let Ok(args) = parsed {
            assert_eq!(args.profiles, vec!["octocat".to_owned(), "hubot".to_owned()]);
        }
        assert!(parse_args(["owo-auth-probe".into(), "--host-id".into(), "all".into()]).is_err());
        assert!(parse_args(["owo-auth-probe".into(), "--profile".into(), "../bad".into()]).is_err());
        assert!(parse_args(["owo-auth-probe".into(), "--bogus".into()]).is_err());
    }

    #[test]
    fn workspace_scans_local_issue_tracker_and_tickets_dir_without_git() -> Result<(), String> {
        let base = std::env::temp_dir().join(format!(
            "owo-probe-local-tickets-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);

        // 1. docs/agents/issue-tracker.md (table + checklist) in a non-git directory.
        let tracker_ws = base.join("alpha-project");
        std::fs::create_dir_all(tracker_ws.join("docs").join("agents"))
            .map_err(|e| e.to_string())?;
        std::fs::write(
            tracker_ws
                .join("docs")
                .join("agents")
                .join("issue-tracker.md"),
            "\
| ID | Title | Status | Labels |
|---|---|---|---|
| #101 | Ship local tracker parity | in_progress | `mux`, `authd` |
| T-2 | Handle blocked task | open | blocked |
- [ ] #103 Checklist open item
- [x] T-4 Checklist done item
",
        )
        .map_err(|e| e.to_string())?;

        let report = workspace_in_dir(&tracker_ws, &[], &MockProbeExecutor)?;
        let issues = report["issues"]
            .as_array()
            .ok_or_else(|| "expected issues array".to_owned())?;
        assert_eq!(issues.len(), 4);
        assert_eq!(issues[0]["id"], "#101");
        assert_eq!(issues[0]["number"], 101);
        assert_eq!(issues[0]["state"], "in_progress");
        assert_eq!(issues[0]["repo"], "alpha-project");
        assert_eq!(issues[1]["id"], "T-2");
        assert_eq!(issues[1]["state"], "blocked");
        assert_eq!(issues[2]["id"], "#103");
        assert_eq!(issues[2]["state"], "open");
        assert_eq!(issues[3]["id"], "T-4");
        assert_eq!(issues[3]["state"], "closed");

        // 2. tickets/*.md directory with heading, status, labels, and >1024-char body cap.
        let dir_ws = base.join("beta-project");
        std::fs::create_dir_all(dir_ws.join("tickets")).map_err(|e| e.to_string())?;
        let long_desc = "x".repeat(2000);
        std::fs::write(
            dir_ws.join("tickets").join("007.md"),
            format!("# Fix TCC refresh\nstatus: in-progress\nlabels: [tcc, mux]\n\n{long_desc}\n"),
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(
            dir_ws.join("tickets").join("t-next.md"),
            "# Second ticket\nstate: blocked\n",
        )
        .map_err(|e| e.to_string())?;

        let dir_report = workspace_in_dir(&dir_ws, &["gh".to_owned()], &MockProbeExecutor)?;
        let dir_issues = dir_report["issues"]
            .as_array()
            .ok_or_else(|| "expected dir issues array".to_owned())?;
        assert_eq!(dir_issues.len(), 2);
        assert_eq!(dir_issues[0]["id"], "#007");
        assert_eq!(dir_issues[0]["number"], 7);
        assert_eq!(dir_issues[0]["title"], "Fix TCC refresh");
        assert_eq!(dir_issues[0]["state"], "in_progress");
        assert_eq!(dir_issues[0]["repo"], "beta-project");
        assert_eq!(
            dir_issues[0]["body"].as_str().map(|s| s.chars().count()),
            Some(1024)
        );
        assert_eq!(dir_issues[1]["id"], "t-next");
        assert_eq!(dir_issues[1]["state"], "blocked");

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn workspace_merges_gh_and_local_tickets_and_falls_back_when_gh_fails() -> Result<(), String> {
        struct GhIssuesFixture {
            fail_issues: bool,
        }
        impl CliProbeExecutor for GhIssuesFixture {
            fn run_probe(&self, program: &str, args: &[&str]) -> CliProbeOutput {
                if program == "gh" && args.starts_with(&["issue", "list"]) {
                    if self.fail_issues {
                        return CliProbeOutput {
                            exit_ok: false,
                            stdout: String::new(),
                            stderr: "no github remotes found".to_owned(),
                        };
                    }
                    return CliProbeOutput {
                        exit_ok: true,
                        stdout: serde_json::json!([
                            {
                                "number": 42,
                                "title": "Remote GH issue",
                                "state": "OPEN",
                                "labels": [{"name": "bug"}],
                                "body": "from github",
                                "url": "https://github.com/OwO-Workshop/owo-core/issues/42"
                            }
                        ])
                        .to_string(),
                        stderr: String::new(),
                    };
                }
                MockProbeExecutor.run_probe(program, args)
            }
        }

        let base = std::env::temp_dir().join(format!(
            "owo-probe-merge-local-gh-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("hybrid-repo");
        let sub = repo.join("crates").join("sub");
        std::fs::create_dir_all(repo.join(".git")).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(repo.join("docs").join("agents")).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&sub).map_err(|e| e.to_string())?;
        std::fs::write(
            repo.join("docs").join("agents").join("issue-tracker.md"),
            "| ID | Title | Status | Labels |\n|---|---|---|---|\n| #42 | Duplicate of GH #42 | open | |\n| L-9 | Local-only ticket | open | local |\n",
        )
        .map_err(|e| e.to_string())?;

        // Merging GH + local from a subdirectory deduplicates #42 and keeps L-9.
        let merged = workspace_in_dir(
            &sub,
            &["gh".to_owned()],
            &GhIssuesFixture { fail_issues: false },
        )?;
        let merged_issues = merged["issues"]
            .as_array()
            .ok_or_else(|| "expected merged issues".to_owned())?;
        assert_eq!(merged_issues.len(), 2);
        assert_eq!(merged_issues[0]["number"], 42);
        assert_eq!(merged_issues[0]["title"], "Remote GH issue");
        assert_eq!(merged_issues[1]["id"], "L-9");
        assert_eq!(merged_issues[1]["title"], "Local-only ticket");

        // When `gh issue list` fails in a git repo with local tickets, fall back to local tickets.
        let fallback = workspace_in_dir(
            &sub,
            &["gh".to_owned()],
            &GhIssuesFixture { fail_issues: true },
        )?;
        let fallback_issues = fallback["issues"]
            .as_array()
            .ok_or_else(|| "expected local fallback issues".to_owned())?;
        assert_eq!(fallback_issues.len(), 2);
        assert_eq!(fallback_issues[1]["id"], "L-9");

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }
}
