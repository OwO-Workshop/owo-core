//! Read-only CLI auth status probing, RFC3339/duration expiry parsing, and secret-free
//! `auth.probe_report` payload builders shared by `owo-auth-probe` and `owo-authd`.
//!
//! Strictly zero HTTP/network crates and zero TCP/UDP sockets (Zone B1 boundary compliant);
//! never reads raw credential/token/SSH files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use owo_ctl::{
    ClientIdentity, CtlClient, HelloParams, PeerRole, MAX_FRAME_BYTES, PROTOCOL_NAME,
    PROTOCOL_VERSION,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::AuthError;
use crate::model::{
    validate_concrete_host_id, validate_slug, AuthProvider, ProfileStatus, AUTH_SERVICE_ID,
};
use crate::secret_guard::reject_raw_credentials;

/// Window (`1 hour`) within which a non-expired token is classified as [`ProfileStatus::Expiring`].
pub const PROBE_EXPIRING_WINDOW_MS: u64 = 3_600_000;

/// Metadata-only probe observation for a single `(provider, profile)` pair (zero secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeObservation {
    pub provider: AuthProvider,
    pub profile: String,
    pub status: ProfileStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<u64>,
    /// Whether the CLI itself marks this account active (`None` when the CLI doesn't say).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_active: Option<bool>,
}

/// Captured output from a read-only CLI probe command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliProbeOutput {
    pub exit_ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl CliProbeOutput {
    /// Combines `stdout` and `stderr` with a newline separator when both are non-empty.
    #[must_use]
    pub fn combined(&self) -> String {
        if self.stderr.is_empty() {
            self.stdout.clone()
        } else if self.stdout.is_empty() {
            self.stderr.clone()
        } else {
            format!("{}\n{}", self.stdout, self.stderr)
        }
    }
}

/// Injectable read-only CLI runner seam so `owo-auth-probe` tests stay 100% mock/deterministic.
pub trait CliProbeExecutor: Send + Sync {
    fn run_probe(&self, program: &str, args: &[&str]) -> CliProbeOutput;
}

/// Production [`CliProbeExecutor`] invoking direct argv subprocesses without shell interpolation.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCliProbeExecutor;

impl CliProbeExecutor for SystemCliProbeExecutor {
    fn run_probe(&self, program: &str, args: &[&str]) -> CliProbeOutput {
        match Command::new(program).args(args).output() {
            Ok(out) => CliProbeOutput {
                exit_ok: out.status.success(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            },
            Err(_) => CliProbeOutput {
                exit_ok: false,
                stdout: "not installed".to_owned(),
                stderr: String::new(),
            },
        }
    }
}

/// Parses an RFC3339 UTC/offset timestamp (e.g. `"2027-01-15T12:30:00Z"` or
/// `"2027-01-15T12:30:00+02:00"`) into Unix epoch milliseconds. Returns `None` for malformed
/// inputs or pre-1970 sentinel values (such as Tailscale's `"0001-01-01T00:00:00Z"`).
#[must_use]
pub fn parse_rfc3339_unix_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || !matches!(bytes.get(10), Some(b'T' | b't' | b' '))
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    let minute: u32 = s.get(14..16)?.parse().ok()?;
    let second: u32 = s.get(17..19)?.parse().ok()?;
    if year < 1970
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let rest = s.get(19..)?;
    let (frac_ms, tz_str) = if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            return None;
        }
        let frac_digits = after_dot.get(..digits_len)?;
        let ms = match frac_digits.len() {
            1 => frac_digits.parse::<u64>().ok()?.checked_mul(100)?,
            2 => frac_digits.parse::<u64>().ok()?.checked_mul(10)?,
            _ => frac_digits.get(..3)?.parse::<u64>().ok()?,
        };
        (ms, after_dot.get(digits_len..)?)
    } else {
        (0u64, rest)
    };

    let tz_offset_secs: i64 = if tz_str.eq_ignore_ascii_case("Z") {
        0
    } else {
        let sign = match tz_str.as_bytes().first() {
            Some(b'+') => 1i64,
            Some(b'-') => -1i64,
            _ => return None,
        };
        let tz_body = tz_str.get(1..)?;
        if tz_body.len() != 5 || tz_body.as_bytes().get(2) != Some(&b':') {
            return None;
        }
        let tz_h: i64 = tz_body.get(0..2)?.parse().ok()?;
        let tz_m: i64 = tz_body.get(3..5)?.parse().ok()?;
        if tz_h > 23 || tz_m > 59 {
            return None;
        }
        sign.checked_mul(tz_h.checked_mul(3600)?.checked_add(tz_m.checked_mul(60)?)?)?
    };

    let days = days_from_civil(year, month, day)?;
    let secs_utc = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour).checked_mul(3_600)?)?
        .checked_add(i64::from(minute).checked_mul(60)?)?
        .checked_add(i64::from(second.min(59)))?
        .checked_sub(tz_offset_secs)?;
    if secs_utc < 0 {
        return None;
    }
    u64::try_from(secs_utc)
        .ok()?
        .checked_mul(1_000)?
        .checked_add(frac_ms)
}

/// Howard Hinnant civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let y = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = if y >= 0 { y } else { y.checked_sub(399)? } / 400;
    let yoe = y.checked_sub(era.checked_mul(400)?)?;
    let m_adj = if month > 2 {
        i64::from(month - 3)
    } else {
        i64::from(month + 9)
    };
    let doy = (153 * m_adj + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

fn sanitize_profile_slug(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | ':') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let candidate = if trimmed.len() > 64 {
        trimmed.get(..64).unwrap_or(fallback)
    } else {
        trimmed
    };
    if !candidate.is_empty() && validate_slug("profile", candidate).is_ok() {
        candidate.to_owned()
    } else {
        fallback.to_owned()
    }
}

fn status_for_expiry(
    base_fresh: bool,
    expires_at_unix_ms: Option<u64>,
    now_ms: u64,
) -> ProfileStatus {
    if !base_fresh {
        return ProfileStatus::NeedsLogin;
    }
    match expires_at_unix_ms {
        Some(exp) if exp <= now_ms => ProfileStatus::NeedsLogin,
        Some(exp) if exp.saturating_sub(now_ms) <= PROBE_EXPIRING_WINDOW_MS => {
            ProfileStatus::Expiring
        }
        _ => ProfileStatus::Fresh,
    }
}

fn parse_relative_expiry_ms(text: &str, now_ms: u64) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("expires in ")?;
    let rest = lower.get(idx + "expires in ".len()..)?;
    let token = rest.split_whitespace().next()?;
    let trimmed = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if trimmed.len() < 2 {
        return None;
    }
    let unit = trimmed.as_bytes().last().copied()?;
    let num: u64 = trimmed.get(..trimmed.len() - 1)?.parse().ok()?;
    let mult_ms: u64 = match unit {
        b's' => 1_000,
        b'm' => 60_000,
        b'h' => 3_600_000,
        b'd' => 86_400_000,
        _ => return None,
    };
    now_ms.checked_add(num.checked_mul(mult_ms)?)
}

/// Extracts `(raw_user, header_failed)` from a `gh auth status` account header line such as
/// `✓ Logged in to github.com account octocat (keyring)` or
/// `X Failed to log in to github.com account hubot (keyring)`.
fn parse_gh_account_header(trimmed: &str, lower: &str) -> Option<(String, bool)> {
    let (rest, header_failed) = if let Some(idx) = lower.find("failed to log in to ") {
        (trimmed.get(idx + "failed to log in to ".len()..)?, true)
    } else {
        let idx = lower.find("logged in to ")?;
        let failed = lower.contains("failed")
            || lower.contains("expired")
            || trimmed.starts_with('✗')
            || trimmed.starts_with("X ")
            || trimmed.starts_with("x ");
        (trimmed.get(idx + "logged in to ".len()..)?, failed)
    };

    let mut tokens = rest.split_whitespace();
    let _host = tokens.next();
    let kw = tokens.next().map(str::to_ascii_lowercase);
    if !matches!(kw.as_deref(), Some("account" | "as")) {
        return None;
    }
    let raw_user = tokens.next()?;
    let user_clean = raw_user.trim_matches(|c: char| {
        matches!(c, '.' | ',' | ';' | ':' | '(' | ')' | '\'' | '"')
    });
    if user_clean.is_empty() {
        return None;
    }
    Some((user_clean.to_owned(), header_failed))
}

fn parse_gh_status_accounts(
    combined: &str,
    now_ms: u64,
    default_prof: &str,
) -> Vec<ProbeObservation> {
    let mut observations: Vec<ProbeObservation> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut last_idx: Option<usize> = None;

    for raw_line in combined.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            last_idx = None;
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("token:") {
            continue;
        }
        if let Some((user_clean, header_failed)) = parse_gh_account_header(trimmed, &lower) {
            if reject_raw_credentials("profile", &user_clean).is_ok() {
                let slug = sanitize_profile_slug(&user_clean, default_prof);
                if seen.insert(slug.clone()) {
                    observations.push(ProbeObservation {
                        provider: AuthProvider::Gh,
                        profile: slug,
                        status: if header_failed {
                            ProfileStatus::NeedsLogin
                        } else {
                            ProfileStatus::Fresh
                        },
                        expires_at_unix_ms: None,
                        is_active: None,
                    });
                    last_idx = Some(observations.len() - 1);
                }
            }
        } else if lower.contains("failed to log in to ") {
            // Unparsed failure block for another account/host must not poison the previous account.
            last_idx = None;
        } else if let Some(idx) = last_idx {
            if let Some(obs) = observations.get_mut(idx) {
                if lower.contains("failed to log in")
                    || (lower.contains("token") && lower.contains("invalid"))
                    || lower.contains("token is expired")
                    || lower.contains("token has expired")
                {
                    obs.status = ProfileStatus::NeedsLogin;
                } else if let Some(flag) = lower.strip_prefix("- active account:") {
                    obs.is_active = Some(flag.trim() == "true");
                } else if let Some(exp) = extract_expiry_from_line(trimmed, now_ms) {
                    obs.expires_at_unix_ms = Some(exp);
                    obs.status = status_for_expiry(
                        obs.status != ProfileStatus::NeedsLogin,
                        Some(exp),
                        now_ms,
                    );
                }
            }
        }
    }

    observations
}

/// Pure parser for read-only `gh auth status` output. Ignores any masked/raw token lines and
/// maps every parsed account independently to [`ProbeObservation`] (one failed account never
/// marks healthy accounts `needs_login`).
#[must_use]
pub fn parse_gh_status(
    exit_ok: bool,
    combined: &str,
    now_ms: u64,
    fallback_profile: Option<&str>,
) -> Vec<ProbeObservation> {
    let default_prof = fallback_profile
        .map(|p| sanitize_profile_slug(p, "default"))
        .unwrap_or_else(|| "default".to_owned());
    let mut observations = parse_gh_status_accounts(combined, now_ms, &default_prof);

    if observations.is_empty() {
        let status = if exit_ok {
            ProfileStatus::Fresh
        } else {
            ProfileStatus::NeedsLogin
        };
        observations.push(ProbeObservation {
            provider: AuthProvider::Gh,
            profile: default_prof,
            status,
            expires_at_unix_ms: None,
            is_active: None,
        });
    }
    observations
}

/// Pure parser for read-only `tailscale status --json` output.
/// Reads ONLY `BackendState`, `Self.HostName`, and `Self.KeyExpiry`; never reads keys or `AuthURL`.
#[must_use]
pub fn parse_tailscale_status(
    exit_ok: bool,
    stdout: &str,
    now_ms: u64,
    fallback_profile: Option<&str>,
) -> Vec<ProbeObservation> {
    let default_prof = fallback_profile
        .map(|p| sanitize_profile_slug(p, "default"))
        .unwrap_or_else(|| "default".to_owned());

    if !exit_ok {
        return vec![ProbeObservation {
            provider: AuthProvider::Tailscale,
            profile: default_prof,
            status: ProfileStatus::NeedsLogin,
            expires_at_unix_ms: None,
            is_active: None,
        }];
    }

    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(stdout) else {
        return vec![ProbeObservation {
            provider: AuthProvider::Tailscale,
            profile: default_prof,
            status: ProfileStatus::Unknown,
            expires_at_unix_ms: None,
            is_active: None,
        }];
    };

    let self_obj = obj.get("Self").and_then(Value::as_object);
    let profile = fallback_profile
        .map(|p| sanitize_profile_slug(p, "default"))
        .or_else(|| {
            self_obj
                .and_then(|s| s.get("HostName"))
                .and_then(Value::as_str)
                .filter(|h| reject_raw_credentials("profile", h).is_ok())
                .map(|h| sanitize_profile_slug(h, "default"))
        })
        .unwrap_or(default_prof);

    let expires_at_unix_ms = self_obj
        .and_then(|s| s.get("KeyExpiry"))
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_unix_ms);

    let backend_state = obj
        .get("BackendState")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let status = match backend_state {
        "Running" => status_for_expiry(true, expires_at_unix_ms, now_ms),
        "Starting" => ProfileStatus::Reconnecting,
        "NeedsLogin" | "NeedsMachineAuth" | "Stopped" | "NoState" => ProfileStatus::NeedsLogin,
        _ => ProfileStatus::Unknown,
    };

    vec![ProbeObservation {
        provider: AuthProvider::Tailscale,
        profile,
        status,
        expires_at_unix_ms,
        is_active: None,
    }]
}

/// Pure parser for read-only `agy login --status` output (JSON or key-value text).
#[must_use]
pub fn parse_agy_status(
    exit_ok: bool,
    combined: &str,
    now_ms: u64,
    fallback_profile: Option<&str>,
) -> Vec<ProbeObservation> {
    let default_prof = fallback_profile
        .map(|p| sanitize_profile_slug(p, "default"))
        .unwrap_or_else(|| "default".to_owned());

    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(combined.trim()) {
        let logged_in = obj
            .get("logged_in")
            .or_else(|| obj.get("authenticated"))
            .and_then(Value::as_bool)
            .unwrap_or(exit_ok);
        let profile = fallback_profile
            .map(|p| sanitize_profile_slug(p, "default"))
            .or_else(|| {
                ["profile", "account", "email", "user"]
                    .into_iter()
                    .find_map(|k| obj.get(k).and_then(Value::as_str))
                    .filter(|v| reject_raw_credentials("profile", v).is_ok())
                    .map(|v| sanitize_profile_slug(v, "default"))
            })
            .unwrap_or(default_prof);
        let expires_at_unix_ms = obj
            .get("expires_at_unix_ms")
            .and_then(Value::as_u64)
            .or_else(|| {
                obj.get("expires_at")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_unix_ms)
            });
        let status = status_for_expiry(exit_ok && logged_in, expires_at_unix_ms, now_ms);
        return vec![ProbeObservation {
            provider: AuthProvider::Agy,
            profile,
            status,
            expires_at_unix_ms,
            is_active: None,
        }];
    }

    let lower = combined.to_ascii_lowercase();
    let explicitly_unauth = lower.contains("not logged in")
        || lower.contains("not signed in")
        || lower.contains("logged out")
        || lower.contains("expired")
        || lower.contains("not installed");

    let mut parsed_account: Option<String> = None;
    let mut expires_at_unix_ms: Option<u64> = None;
    for line in combined.lines() {
        let trimmed = line.trim();
        let low = trimmed.to_ascii_lowercase();
        if low.contains("token:") || low.contains("secret") || low.contains("api_key") {
            continue;
        }
        if expires_at_unix_ms.is_none() {
            expires_at_unix_ms = extract_expiry_from_line(trimmed, now_ms);
        }
        if parsed_account.is_none() {
            for prefix in ["account:", "email:", "user:", "profile:", "logged in as "] {
                if let Some(idx) = low.find(prefix) {
                    let val = trimmed
                        .get(idx + prefix.len()..)
                        .unwrap_or("")
                        .split_whitespace()
                        .next()
                        .unwrap_or("");
                    if !val.is_empty() && reject_raw_credentials("profile", val).is_ok() {
                        parsed_account = Some(sanitize_profile_slug(val, &default_prof));
                        break;
                    }
                }
            }
        }
    }

    let profile = fallback_profile
        .map(|p| sanitize_profile_slug(p, "default"))
        .or(parsed_account)
        .unwrap_or(default_prof);
    let status = status_for_expiry(exit_ok && !explicitly_unauth, expires_at_unix_ms, now_ms);

    vec![ProbeObservation {
        provider: AuthProvider::Agy,
        profile,
        status,
        expires_at_unix_ms,
        is_active: None,
    }]
}

/// Pure parser for read-only `claude auth status --json` output (falling back to generic CLI text).
/// Reads only `loggedIn`/`logged_in`/`authenticated`, account/email/org metadata, and optional expiry.
#[must_use]
pub fn parse_claude_auth_status(
    exit_ok: bool,
    combined: &str,
    now_ms: u64,
    fallback_profile: Option<&str>,
) -> ProbeObservation {
    let default_prof = fallback_profile
        .map(|p| sanitize_profile_slug(p, "default"))
        .unwrap_or_else(|| "default".to_owned());

    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(combined.trim()) {
        let logged_in = obj
            .get("loggedIn")
            .or_else(|| obj.get("logged_in"))
            .or_else(|| obj.get("authenticated"))
            .and_then(Value::as_bool)
            .unwrap_or(exit_ok);
        let profile = fallback_profile
            .map(|p| sanitize_profile_slug(p, "default"))
            .or_else(|| {
                ["email", "account", "user", "profile", "orgName"]
                    .into_iter()
                    .find_map(|k| obj.get(k).and_then(Value::as_str))
                    .filter(|v| reject_raw_credentials("profile", v).is_ok())
                    .map(|v| sanitize_profile_slug(v, "default"))
            })
            .unwrap_or(default_prof);
        let expires_at_unix_ms = obj
            .get("expires_at_unix_ms")
            .and_then(Value::as_u64)
            .or_else(|| {
                obj.get("expiresAt")
                    .or_else(|| obj.get("expires_at"))
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_unix_ms)
            });
        let status = status_for_expiry(exit_ok && logged_in, expires_at_unix_ms, now_ms);
        return ProbeObservation {
            provider: AuthProvider::Claude,
            profile,
            status,
            expires_at_unix_ms,
            is_active: None,
        };
    }

    parse_generic_cli_status(
        AuthProvider::Claude,
        &default_prof,
        exit_ok,
        combined,
        now_ms,
    )
}

/// Pure parser for read-only CLI status probes for `aws`, `claude`, `codex`, `gemini`, `kimi`, `grok`.
#[must_use]
pub fn parse_generic_cli_status(
    provider: AuthProvider,
    profile: &str,
    exit_ok: bool,
    combined: &str,
    now_ms: u64,
) -> ProbeObservation {
    let slug = sanitize_profile_slug(profile, "default");
    let lower = combined.to_ascii_lowercase();
    let explicitly_unauth = lower.contains("not logged in")
        || lower.contains("not signed in")
        || lower.contains("expired")
        || lower.contains("could not be found")
        || lower.contains("not installed")
        || lower.contains("unauthorized");
    let expires_at_unix_ms = combined
        .lines()
        .find_map(|line| extract_expiry_from_line(line.trim(), now_ms));
    let status = status_for_expiry(exit_ok && !explicitly_unauth, expires_at_unix_ms, now_ms);
    ProbeObservation {
        provider,
        profile: slug,
        status,
        expires_at_unix_ms,
        is_active: None,
    }
}

fn extract_expiry_from_line(line: &str, now_ms: u64) -> Option<u64> {
    if let Some(rel) = parse_relative_expiry_ms(line, now_ms) {
        return Some(rel);
    }
    let low = line.to_ascii_lowercase();
    if !(low.contains("expir") || low.contains("valid until") || low.contains("valid_until")) {
        return None;
    }
    for token in line.split_whitespace() {
        let candidate =
            token.trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '"' | '\''));
        if let Some(ms) = parse_rfc3339_unix_ms(candidate) {
            return Some(ms);
        }
    }
    None
}

/// Probes a single configured provider using the injected [`CliProbeExecutor`].
#[must_use]
pub fn probe_provider_with_executor(
    executor: &dyn CliProbeExecutor,
    provider: AuthProvider,
    known_profiles: &[String],
    now_ms: u64,
) -> Vec<ProbeObservation> {
    let primary = known_profiles.first().map(String::as_str);
    match provider {
        AuthProvider::Gh => {
            let out = executor.run_probe("gh", &["auth", "status"]);
            let default_prof = primary
                .map(|p| sanitize_profile_slug(p, "default"))
                .unwrap_or_else(|| "default".to_owned());
            let mut obs = parse_gh_status_accounts(&out.combined(), now_ms, &default_prof);
            if obs.is_empty() {
                if known_profiles.is_empty() {
                    obs.push(ProbeObservation {
                        provider: AuthProvider::Gh,
                        profile: default_prof,
                        status: if out.exit_ok {
                            ProfileStatus::Fresh
                        } else {
                            ProfileStatus::NeedsLogin
                        },
                        expires_at_unix_ms: None,
                        is_active: None,
                    });
                } else {
                    let status = if out.exit_ok {
                        ProfileStatus::Fresh
                    } else {
                        ProfileStatus::NeedsLogin
                    };
                    let is_active = if out.exit_ok { None } else { Some(false) };
                    for prof in known_profiles {
                        obs.push(ProbeObservation {
                            provider: AuthProvider::Gh,
                            profile: sanitize_profile_slug(prof, "default"),
                            status,
                            expires_at_unix_ms: None,
                            is_active,
                        });
                    }
                }
            } else {
                // Report known non-placeholder accounts missing from `gh auth status` (logged out).
                for prof in known_profiles {
                    let slug = sanitize_profile_slug(prof, "default");
                    if slug != "default" && !obs.iter().any(|item| item.profile == slug) {
                        obs.push(ProbeObservation {
                            provider: AuthProvider::Gh,
                            profile: slug,
                            status: ProfileStatus::NeedsLogin,
                            expires_at_unix_ms: None,
                            is_active: Some(false),
                        });
                    }
                }
            }
            obs
        }
        AuthProvider::Tailscale => {
            let out = executor.run_probe("tailscale", &["status", "--json"]);
            parse_tailscale_status(out.exit_ok, &out.stdout, now_ms, primary)
        }
        AuthProvider::Agy => {
            let out = executor.run_probe("agy", &["login", "--status"]);
            parse_agy_status(out.exit_ok, &out.combined(), now_ms, primary)
        }
        AuthProvider::Aws => {
            let targets: Vec<&str> = if known_profiles.is_empty() {
                vec!["default"]
            } else {
                known_profiles.iter().map(String::as_str).collect()
            };
            targets
                .into_iter()
                .map(|prof| {
                    let out = executor.run_probe("aws", &["configure", "list", "--profile", prof]);
                    parse_generic_cli_status(
                        AuthProvider::Aws,
                        prof,
                        out.exit_ok,
                        &out.combined(),
                        now_ms,
                    )
                })
                .collect()
        }
        AuthProvider::Claude => {
            let out = executor.run_probe("claude", &["auth", "status", "--json"]);
            vec![parse_claude_auth_status(
                out.exit_ok,
                &out.combined(),
                now_ms,
                primary,
            )]
        }
        AuthProvider::Codex => {
            let out = executor.run_probe("codex", &["login", "status"]);
            let prof = primary.unwrap_or("default");
            vec![parse_generic_cli_status(
                AuthProvider::Codex,
                prof,
                out.exit_ok,
                &out.combined(),
                now_ms,
            )]
        }
        AuthProvider::Gemini => {
            let out = executor.run_probe("gemini", &["--version"]);
            let prof = primary.unwrap_or("default");
            vec![parse_generic_cli_status(
                AuthProvider::Gemini,
                prof,
                out.exit_ok,
                &out.combined(),
                now_ms,
            )]
        }
        AuthProvider::Grok => {
            let out = executor.run_probe("grok", &["--version"]);
            let prof = primary.unwrap_or("default");
            vec![parse_generic_cli_status(
                AuthProvider::Grok,
                prof,
                out.exit_ok,
                &out.combined(),
                now_ms,
            )]
        }
        // `ModelApi` and `CloudAuth` providers are probed inside `owo-authd` by Keychain presence,
        // `expires_at_unix_ms`, and non-secret metadata — never via fake `<bin> --version` calls.
        AuthProvider::Anthropic
        | AuthProvider::Openai
        | AuthProvider::Google
        | AuthProvider::Bedrock
        | AuthProvider::Vertex
        | AuthProvider::Openrouter
        | AuthProvider::Xai
        | AuthProvider::Kimi
        | AuthProvider::Local => Vec::new(),
    }
}

/// Builds a validated, secret-free `auth.probe_report` argument object ready for `owod`
/// `service.call` (`service_id = "auth"`, `action = "probe_report"`).
pub fn build_probe_report_payload(
    host_id: &str,
    obs: &ProbeObservation,
) -> Result<Map<String, Value>, AuthError> {
    let valid_host = validate_concrete_host_id(Some(host_id))?;
    validate_slug("profile", &obs.profile)?;

    let mut payload = Map::new();
    payload.insert("host_id".to_owned(), Value::String(valid_host));
    payload.insert(
        "provider".to_owned(),
        Value::String(obs.provider.as_str().to_owned()),
    );
    payload.insert("profile".to_owned(), Value::String(obs.profile.clone()));
    payload.insert(
        "status".to_owned(),
        Value::String(obs.status.as_str().to_owned()),
    );
    if let Some(exp) = obs.expires_at_unix_ms {
        payload.insert("expires_at_unix_ms".to_owned(), Value::from(exp));
    }
    if let Some(active) = obs.is_active {
        payload.insert("is_active".to_owned(), Value::Bool(active));
    }

    let serialized = serde_json::to_string(&payload)
        .map_err(|err| AuthError::json("serialize probe_report payload", err))?;
    reject_raw_credentials("probe_report", &serialized)?;
    Ok(payload)
}

/// Accepted count and one `provider/profile: error` line per report `owod` did not accept.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProbeSubmitOutcome {
    pub submitted: usize,
    pub failures: Vec<String>,
}

/// Connects to `owod.sock` (`PeerRole::Client`) and submits validated `auth.probe_report` RPCs
/// to `service_id = "auth"`. Connection errors abort; per-report errors land in `failures`.
pub fn submit_probe_reports_to_owod(
    socket_path: &Path,
    timeout: Duration,
    host_id: &str,
    observations: &[ProbeObservation],
) -> Result<ProbeSubmitOutcome, AuthError> {
    let mut client = CtlClient::connect(socket_path, timeout)?;
    let hello = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            instance_id: format!("owo-auth-probe-{}", std::process::id()),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            service_id: None,
        },
        capabilities: Vec::new(),
        features: Vec::new(),
        required_features: Vec::new(),
    };
    let _ = client.handshake(&hello)?;

    let mut outcome = ProbeSubmitOutcome::default();
    for obs in observations {
        let sent = build_probe_report_payload(host_id, obs).and_then(|args| {
            let mut params = Map::new();
            params.insert(
                "service_id".to_owned(),
                Value::String(AUTH_SERVICE_ID.to_owned()),
            );
            params.insert(
                "action".to_owned(),
                Value::String("probe_report".to_owned()),
            );
            params.insert("arguments".to_owned(), Value::Object(args));
            params.insert(
                "idempotency_key".to_owned(),
                Value::String(owo_ctl::generate_idempotency_key("auth-probe")),
            );
            Ok(client.call("service.call", params)?)
        });
        match sent {
            Ok(_) => outcome.submitted = outcome.submitted.saturating_add(1),
            Err(err) => {
                outcome
                    .failures
                    .push(format!("{}/{}: {err}", obs.provider.as_str(), obs.profile))
            }
        }
    }
    Ok(outcome)
}

/// Discovered enabled providers and known profiles fetched from `owo-authd` (`auth.list`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AuthProbeTargets {
    pub enabled_providers: Vec<AuthProvider>,
    pub profiles_by_provider: BTreeMap<AuthProvider, Vec<String>>,
}

/// Queries `auth.list` via `owod.sock` to discover enabled providers and known profiles for `host_id`.
pub fn fetch_auth_targets_from_owod(
    socket_path: &Path,
    timeout: Duration,
    host_id: &str,
) -> Result<AuthProbeTargets, AuthError> {
    let valid_host = validate_concrete_host_id(Some(host_id))?;
    let mut client = CtlClient::connect(socket_path, timeout)?;
    let hello = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            instance_id: format!("owo-auth-probe-list-{}", std::process::id()),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            service_id: None,
        },
        capabilities: Vec::new(),
        features: Vec::new(),
        required_features: Vec::new(),
    };
    let _ = client.handshake(&hello)?;

    let mut args = Map::new();
    args.insert("host_id".to_owned(), Value::String(valid_host));
    let mut params = Map::new();
    params.insert(
        "service_id".to_owned(),
        Value::String(AUTH_SERVICE_ID.to_owned()),
    );
    params.insert("action".to_owned(), Value::String("list".to_owned()));
    params.insert("arguments".to_owned(), Value::Object(args));

    let res = client.call("service.call", params)?;
    let mut enabled_providers = Vec::new();
    if let Some(arr) = res.get("enabled_providers").and_then(Value::as_array) {
        for item in arr {
            if let Some(name) = item.as_str() {
                if let Ok(p) = name.parse::<AuthProvider>() {
                    enabled_providers.push(p);
                }
            }
        }
    }
    let mut profiles_by_provider: BTreeMap<AuthProvider, Vec<String>> = BTreeMap::new();
    if let Some(arr) = res.get("profiles").and_then(Value::as_array) {
        for item in arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(prov) = obj
                .get("provider")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<AuthProvider>().ok())
            else {
                continue;
            };
            let Some(prof) = obj.get("profile").and_then(Value::as_str) else {
                continue;
            };
            let list = profiles_by_provider.entry(prov).or_default();
            if !list.iter().any(|existing| existing == prof) {
                list.push(prof.to_owned());
            }
        }
    }
    Ok(AuthProbeTargets {
        enabled_providers,
        profiles_by_provider,
    })
}
