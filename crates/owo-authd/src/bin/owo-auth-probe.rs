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
    let mut in_git_repo = false;
    for dir in cwd.ancestors() {
        match std::fs::symlink_metadata(dir.join(".git")) {
            Ok(_) => {
                in_git_repo = true;
                break;
            }
            Err(err) if owo_ctl::is_permission_denied_io_error(&err) => {
                return Err(format!("Operation not permitted: {err}"));
            }
            Err(_) => {}
        }
    }
    let issues = if enabled(AuthProvider::Gh) && in_git_repo {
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
            serde_json::from_str::<Vec<Value>>(&output.stdout)
                .ok()
                .map(|mut rows| {
                    for row in &mut rows {
                        if let Some(body) = row.get("body").and_then(Value::as_str) {
                            row["body"] = Value::String(body.chars().take(1024).collect());
                        }
                    }
                    rows
                })
        } else if owo_ctl::is_permission_denied_message(&output.stderr) {
            return Err("Operation not permitted".to_owned());
        } else {
            None
        }
    } else {
        // Non-git workspace or `gh` disabled: emit empty issues so Cache::apply clears failed/stale.
        Some(Vec::new())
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
}
