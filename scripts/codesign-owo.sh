#!/usr/bin/env bash
# Unified macOS code-signing helper for OwO Line v2 binaries and .app bundles.
#
# Enforces:
#   - Identity precedence: --identity -> OWO_CODESIGN_IDENTITY -> OWO_DEV_CERT ->
#     Developer ID Application (auto-detected) -> Apple Development (auto-detected).
#   - Zero silent fallback to ad-hoc "-" or self-signed "OwO Dev" (requires --allow-adhoc).
#   - --sign strictly BEFORE --options runtime (macOS 15.7 codesign(1) requirement).
#   - Explicit canonical --identifier (-i) for every OwO binary / .app bundle.
#   - Unified --requirements (-r) DR binding both Developer ID and Apple Development OIDs
#     so Dev <-> Prod transitions never reset macOS TCC or Keychain grants.
#   - Entitlement preservation (--preserve-metadata=entitlements) unless --entitlements is given.
#   - Post-sign verification (--verify --deep --strict + Identifier + runtime + DR).
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/codesign-owo.sh [OPTIONS] <target-path>

Options:
  -i, --identifier <id>      Explicit canonical signing identifier (inferred for known OwO targets)
  -s, --identity <id>        Explicit signing identity (overrides env & Keychain auto-detection)
  -t, --team-id <team>       Explicit Apple Team ID (subject.OU) for disambiguation / DR stamping
      --entitlements <path>  Apply explicit entitlements plist instead of preserving existing ones
      --timestamp            Use Apple secure timestamp server (default: --timestamp=none for offline dev)
      --allow-adhoc          Allow ad-hoc "-" signing when no Apple cert is present (CI smoke checks only)
      --dry-run              Resolve identity, identifier, and DR and print the codesign command without signing
  -h, --help                 Show this help message

Identity resolution order:
  1. --identity / -s
  2. OWO_CODESIGN_IDENTITY
  3. OWO_DEV_CERT
  4. Keychain "Developer ID Application" (auto-detected)
  5. Keychain "Apple Development" (auto-detected)
EOF
}

die() {
  echo "Error: $1" >&2
  [ -n "${2:-}" ] && echo "Cause: $2" >&2
  [ -n "${3:-}" ] && echo "Fix: $3" >&2
  exit "${4:-1}"
}

canonical_identifier_for_basename() {
  case "$1" in
    "OwO Mux.app"|owo-mux)            printf '%s\n' "dev.owo.mux" ;;
    "OwO Buddy.app"|owo-buddy-app)    printf '%s\n' "dev.owo.buddy" ;;
    owod)                             printf '%s\n' "dev.owo.owod" ;;
    owo)                              printf '%s\n' "dev.owo.cli" ;;
    owo-ptyd)                         printf '%s\n' "dev.owo.ptyd" ;;
    owo-authd)                        printf '%s\n' "dev.owo.authd" ;;
    owo-hw-broker)                    printf '%s\n' "dev.owo.hw-broker" ;;
    owo-stats)                        printf '%s\n' "dev.owo.stats" ;;
    owo-buddyd)                       printf '%s\n' "dev.owo.buddyd" ;;
    owo-updater)                      printf '%s\n' "dev.owo.updater" ;;
    owo-ssh-bridge)                   printf '%s\n' "dev.owo.ssh-bridge" ;;
    owo-auth-probe)                   printf '%s\n' "dev.owo.auth-probe" ;;
    "OwO Macros.app"|owo-macrosd)     printf '%s\n' "dev.owo.macrosd" ;;
    "OwO Speak.app"|owo-speak|owo-speakd)
                                      printf '%s\n' "dev.owo-workshop.owo-speak" ;;
    "OwO Frame.app"|owo-frame)        printf '%s\n' "dev.owo.frame" ;;
    *)                                return 1 ;;
  esac
}

EXPLICIT_IDENTIFIER=""
EXPLICIT_IDENTITY=""
EXPLICIT_TEAM_ID="${OWO_TEAM_ID:-}"
ENTITLEMENTS_PATH=""
USE_TIMESTAMP=0
ALLOW_ADHOC=0
DRY_RUN=0
TARGET_PATH=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    -i|--identifier)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "missing value for $1" "signing identifier cannot be empty." "pass e.g. --identifier dev.owo.mux." 2
      EXPLICIT_IDENTIFIER="$2"
      shift 2
      ;;
    -s|--identity)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "missing value for $1" "signing identity cannot be empty." "pass a certificate CN, 40-char SHA-1, or omit for auto-detection." 2
      EXPLICIT_IDENTITY="$2"
      shift 2
      ;;
    -t|--team-id)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "missing value for $1" "Team ID cannot be empty." "pass a 10-character Apple Team ID (subject.OU)." 2
      EXPLICIT_TEAM_ID="$2"
      shift 2
      ;;
    --entitlements)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "missing value for --entitlements" "entitlements path cannot be empty." "pass a valid .plist path after --entitlements." 2
      ENTITLEMENTS_PATH="$2"
      shift 2
      ;;
    --timestamp)
      USE_TIMESTAMP=1
      shift
      ;;
    --allow-adhoc)
      ALLOW_ADHOC=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      if [ -n "$TARGET_PATH" ] || [ "$#" -ne 1 ]; then
        die "expected exactly one target path" "got duplicate or missing target arguments around --." "invoke scripts/codesign-owo.sh [OPTIONS] <target-path>." 2
      fi
      TARGET_PATH="$1"
      shift
      ;;
    -*)
      die "unknown option '$1'" "unrecognized flag passed to scripts/codesign-owo.sh." "run 'bash scripts/codesign-owo.sh --help' for supported options." 2
      ;;
    *)
      if [ -n "$TARGET_PATH" ]; then
        die "unexpected extra argument '$1'" "only one signing target path may be passed per invocation." "run scripts/codesign-owo.sh once per binary or .app bundle." 2
      fi
      TARGET_PATH="$1"
      shift
      ;;
  esac
done

[ -n "$TARGET_PATH" ] || die "missing target path" "no binary or .app bundle path was provided." "run 'bash scripts/codesign-owo.sh [OPTIONS] <target-path>'." 2

# Strip trailing slashes (preserving "/") so "OwO Mux.app/" resolves its canonical basename.
while [ "$TARGET_PATH" != "/" ] && [ "${TARGET_PATH%/}" != "$TARGET_PATH" ]; do
  TARGET_PATH="${TARGET_PATH%/}"
done

if [ ! -e "$TARGET_PATH" ]; then
  die "signing target not found: $TARGET_PATH" "path does not exist on disk." "build or stage the binary/.app bundle before invoking scripts/codesign-owo.sh." 1
fi

if [ -n "$ENTITLEMENTS_PATH" ] && [ ! -f "$ENTITLEMENTS_PATH" ]; then
  die "entitlements file not found: $ENTITLEMENTS_PATH" "explicit --entitlements path does not exist or is not a regular file." "provide a valid entitlements .plist file or omit --entitlements to preserve existing entitlements." 1
fi

command -v codesign >/dev/null 2>&1 || die "codesign not found" "macOS codesign tool is missing from PATH." "run on macOS with Xcode Command Line Tools installed." 1
command -v python3 >/dev/null 2>&1 || die "python3 not found" "python3 is required for identity resolution." "ensure python3 is available on PATH." 1

TARGET_BASENAME="$(basename -- "$TARGET_PATH")"
if [ -n "$EXPLICIT_IDENTIFIER" ]; then
  IDENTIFIER="$EXPLICIT_IDENTIFIER"
else
  if ! IDENTIFIER="$(canonical_identifier_for_basename "$TARGET_BASENAME")"; then
    die "unknown signing target '$TARGET_BASENAME'" "refusing to infer a code-signing identifier from an unmapped or temporary filename." "stage under the canonical binary/.app name or pass --identifier <canonical-id> explicitly." 1
  fi
fi

if [[ ! "$IDENTIFIER" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
  die "invalid signing identifier '$IDENTIFIER'" "identifier must match ^[A-Za-z0-9][A-Za-z0-9._-]*$." "pass a canonical reverse-DNS identifier such as dev.owo.mux." 2
fi

if [ -n "$EXPLICIT_TEAM_ID" ] && [[ ! "$EXPLICIT_TEAM_ID" =~ ^[A-Za-z0-9]+$ ]]; then
  die "invalid Team ID '$EXPLICIT_TEAM_ID'" "Team ID must be alphanumeric." "pass a valid Apple Team ID (subject.OU) via --team-id or OWO_TEAM_ID." 2
fi

REQUESTED_IDENTITY="$EXPLICIT_IDENTITY"
if [ -z "$REQUESTED_IDENTITY" ] && [ -n "${OWO_CODESIGN_IDENTITY:-}" ]; then
  REQUESTED_IDENTITY="$OWO_CODESIGN_IDENTITY"
elif [ -z "$REQUESTED_IDENTITY" ] && [ -n "${OWO_DEV_CERT:-}" ]; then
  REQUESTED_IDENTITY="$OWO_DEV_CERT"
fi

# Resolve signing identity and Team ID via Keychain (`security find-identity -v -p codesigning`).
RESOLVED_FIELDS="$(
  python3 - "$REQUESTED_IDENTITY" "$EXPLICIT_TEAM_ID" "$ALLOW_ADHOC" <<'PY'
import re
import shutil
import subprocess
import sys

raw_requested = sys.argv[1]
requested = raw_requested.strip()
team_override = sys.argv[2].strip()
allow_adhoc = sys.argv[3] == "1"

US = "\x1f"


def fail(err: str, cause: str, fix: str) -> None:
    sys.stderr.write(f"Error: {err}\nCause: {cause}\nFix: {fix}\n")
    sys.exit(1)


def emit(identity: str, cn: str, team_id: str, is_adhoc: bool, is_apple: bool) -> None:
    # ASCII Unit Separator (0x1f) is non-whitespace in bash IFS, so empty team_id never collapses.
    for val in (identity, cn, team_id):
        if any(ch in val for ch in (US, "\n", "\r")):
            fail("unexpected control character in signing identity", repr(val), "inspect Keychain certificate names.")
    print(f"{identity}{US}{cn}{US}{team_id}{US}{1 if is_adhoc else 0}{US}{1 if is_apple else 0}")


def is_apple_signing_cn(cn: str) -> bool:
    return (
        cn == "Developer ID Application"
        or cn.startswith("Developer ID Application:")
        or cn == "Apple Development"
        or cn.startswith("Apple Development:")
    )


def extract_team_id_from_cn(cn: str) -> str:
    m = re.search(r"\(([A-Z0-9]{10})\)\s*$", cn)
    return m.group(1) if m else ""


def extract_team_id_from_cert(sha1: str, cn: str) -> str:
    if not shutil.which("security") or not shutil.which("openssl"):
        return ""
    cert = subprocess.run(
        ["security", "find-certificate", "-a", "-Z", "-p", "-c", cn],
        capture_output=True,
        text=True,
    )
    if cert.returncode != 0 or not cert.stdout.strip():
        return ""
    pem_for_sha = ""
    current_sha = ""
    pem_lines: list[str] = []
    in_pem = False
    for line in cert.stdout.splitlines(keepends=True):
        m_sha = re.match(r"^SHA-1 hash:\s*([0-9A-Fa-f]{40})\b", line)
        if m_sha:
            current_sha = m_sha.group(1).upper()
            pem_lines = []
            in_pem = False
            continue
        if "-----BEGIN CERTIFICATE-----" in line:
            in_pem = True
            pem_lines = [line]
        elif in_pem:
            pem_lines.append(line)
            if "-----END CERTIFICATE-----" in line:
                in_pem = False
                if current_sha == sha1.upper():
                    pem_for_sha = "".join(pem_lines)
                    break
    if not pem_for_sha:
        return ""
    subj = subprocess.run(
        ["openssl", "x509", "-noout", "-subject"],
        input=pem_for_sha,
        capture_output=True,
        text=True,
    )
    if subj.returncode != 0:
        return ""
    m = re.search(r"\bOU\s*=\s*([A-Z0-9]{10})\b", subj.stdout)
    return m.group(1) if m else ""


def list_keychain_identities() -> list[tuple[str, str]]:
    if not shutil.which("security"):
        return []
    proc = subprocess.run(
        ["security", "find-identity", "-v", "-p", "codesigning"],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        return []
    seen: set[tuple[str, str]] = set()
    out: list[tuple[str, str]] = []
    for line in proc.stdout.splitlines():
        m = re.match(r'^\s*\d+\)\s+([0-9A-Fa-f]{40})\s+"([^"]+)"', line)
        if m:
            pair = (m.group(1).upper(), m.group(2))
            if pair not in seen:
                seen.add(pair)
                out.append(pair)
    return out


def match_prefix(identities: list[tuple[str, str]], prefix: str) -> list[tuple[str, str]]:
    return [
        (sha1, cn)
        for sha1, cn in identities
        if cn == prefix or cn.startswith(prefix + ":") or cn.startswith(prefix + " ")
    ]


def filter_by_team(
    identities: list[tuple[str, str]],
    team: str,
    *,
    allow_missing_ou: bool = False,
) -> list[tuple[str, str]]:
    if not team:
        return identities
    exact: list[tuple[str, str]] = []
    missing_ou: list[tuple[str, str]] = []
    for sha1, cn in identities:
        found = extract_team_id_from_cn(cn) or extract_team_id_from_cert(sha1, cn)
        if found == team:
            exact.append((sha1, cn))
        elif allow_missing_ou and not found:
            missing_ou.append((sha1, cn))
    return exact if exact else missing_ou


def select_single(candidates: list[tuple[str, str]], label: str) -> tuple[str, str]:
    unique_by_sha: dict[str, str] = {}
    for sha1, cn in candidates:
        unique_by_sha.setdefault(sha1, cn)
    if len(unique_by_sha) == 1:
        sha1, cn = next(iter(unique_by_sha.items()))
        return sha1, cn
    listed = "; ".join(f"{sha1} ({cn})" for sha1, cn in unique_by_sha.items())
    fail(
        f"ambiguous signing identity for '{label}'",
        f"multiple valid Keychain identities matched: {listed}",
        "pass --team-id <TEAM_ID> or set OWO_CODESIGN_IDENTITY to a specific 40-char SHA-1.",
    )


if raw_requested and not requested:
    fail(
        "signing identity is whitespace-only",
        "explicit --identity / OWO_CODESIGN_IDENTITY / OWO_DEV_CERT cannot be blank whitespace.",
        "unset the variable for Keychain auto-detection or pass a valid certificate identity.",
    )

if requested == "-":
    if not allow_adhoc:
        fail(
            "ad-hoc signing identity '-' is disallowed by default",
            "ad-hoc signatures break macOS TCC and Keychain grant stability across rebuilds.",
            "use a Developer ID Application or Apple Development certificate, or pass --allow-adhoc explicitly for CI smoke checks.",
        )
    emit("-", "-", "", True, False)
    sys.exit(0)

identities = list_keychain_identities()

if requested:
    req_upper = requested.upper()
    if re.fullmatch(r"[0-9A-F]{40}", req_upper):
        matches = [(sha1, cn) for sha1, cn in identities if sha1 == req_upper]
    else:
        exact = [(sha1, cn) for sha1, cn in identities if cn == requested]
        matches = exact if exact else match_prefix(identities, requested)
    matches = filter_by_team(matches, team_override, allow_missing_ou=True)
    if not matches:
        fail(
            f"signing identity '{requested}' not found in Keychain",
            "no valid codesigning certificate matched the requested identity (or --team-id filter).",
            "check `security find-identity -v -p codesigning`, unlock your Keychain, or unset OWO_CODESIGN_IDENTITY / OWO_DEV_CERT.",
        )
    sha1, cn = select_single(matches, requested)
else:
    dev_id_matches = filter_by_team(
        match_prefix(identities, "Developer ID Application"), team_override, allow_missing_ou=True
    )
    if dev_id_matches:
        sha1, cn = select_single(dev_id_matches, "Developer ID Application")
    else:
        apple_dev_matches = filter_by_team(
            match_prefix(identities, "Apple Development"), team_override, allow_missing_ou=True
        )
        if apple_dev_matches:
            sha1, cn = select_single(apple_dev_matches, "Apple Development")
        elif allow_adhoc:
            emit("-", "-", "", True, False)
            sys.exit(0)
        else:
            fail(
                "no Developer ID Application or Apple Development signing identity found",
                "refusing to silently fall back to ad-hoc '-' or self-signed 'OwO Dev'.",
                "install and unlock a Developer ID Application or Apple Development certificate in Keychain, set OWO_CODESIGN_IDENTITY, or pass --allow-adhoc for CI smoke checks.",
            )

is_apple = is_apple_signing_cn(cn)
team_id = team_override or extract_team_id_from_cn(cn) or extract_team_id_from_cert(sha1, cn)
if is_apple and not team_id:
    fail(
        f"unable to extract Apple Team ID (subject.OU) for '{cn}'",
        "the unified Dev <-> Prod Designated Requirement requires certificate leaf[subject.OU].",
        "pass --team-id <TEAM_ID> or export OWO_TEAM_ID=<TEAM_ID>.",
    )

emit(sha1, cn, team_id, False, is_apple)
PY
)"

IFS=$'\x1f' read -r RESOLVED_IDENTITY RESOLVED_CN RESOLVED_TEAM_ID IS_ADHOC IS_APPLE <<< "$RESOLVED_FIELDS"

if [ "$IS_ADHOC" -eq 0 ] && [ "$IS_APPLE" -eq 1 ] && [ -n "$RESOLVED_TEAM_ID" ]; then
  # Unified Dev <-> Prod Designated Requirement: matches BOTH Developer ID Application
  # (6.2.6 / 6.1.13) and Apple Development (6.2.1 / 6.1.2) under the same Team ID so macOS
  # TCC and Keychain permissions survive Dev <-> Prod transitions.
  DR_EXPR="identifier \"${IDENTIFIER}\" and anchor apple generic and certificate leaf[subject.OU] = \"${RESOLVED_TEAM_ID}\" and ((certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */) or (certificate 1[field.1.2.840.113635.100.6.2.1] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.2] /* exists */))"
  EXPECT_UNIFIED_DR=1
else
  DR_EXPR="identifier \"${IDENTIFIER}\""
  EXPECT_UNIFIED_DR=0
fi

REQUIREMENTS_ARG="=designated => ${DR_EXPR}"
TIMESTAMP_ARG="--timestamp=none"
if [ "$USE_TIMESTAMP" -eq 1 ]; then
  TIMESTAMP_ARG="--timestamp"
fi

# CRITICAL (macOS 15.7 codesign(1)): --sign MUST appear BEFORE --options runtime.
CODESIGN_CMD=(
  codesign
  --force
  --sign "$RESOLVED_IDENTITY"
  --options runtime
  "$TIMESTAMP_ARG"
  --identifier "$IDENTIFIER"
  --requirements "$REQUIREMENTS_ARG"
)
if [ -n "$ENTITLEMENTS_PATH" ]; then
  CODESIGN_CMD+=(--entitlements "$ENTITLEMENTS_PATH")
else
  CODESIGN_CMD+=(--preserve-metadata=entitlements)
fi
CODESIGN_CMD+=(-- "$TARGET_PATH")

if [ "$DRY_RUN" -eq 1 ]; then
  printf 'dry-run: identity=%s cn=%s team_id=%s identifier=%s\n' \
    "$RESOLVED_IDENTITY" "$RESOLVED_CN" "${RESOLVED_TEAM_ID:-none}" "$IDENTIFIER"
  printf 'dry-run: dr=%s\n' "$REQUIREMENTS_ARG"
  printf 'dry-run: cmd='
  printf '%q ' "${CODESIGN_CMD[@]}"
  printf '\n'
  exit 0
fi

if ! "${CODESIGN_CMD[@]}"; then
  die "codesign failed for '$TARGET_PATH'" "signing with identity '$RESOLVED_CN' ($RESOLVED_IDENTITY) failed." "unlock Keychain or check certificate validity via 'security find-identity -v -p codesigning'." 1
fi

# Post-sign verification: strict deep verify, Identifier, Hardened Runtime flag, and DR.
if ! codesign --verify --deep --strict -- "$TARGET_PATH"; then
  die "codesign verification failed for '$TARGET_PATH'" "signed artifact failed 'codesign --verify --deep --strict'." "re-check bundle layout, nested executables, and certificate chain." 1
fi

DVV_OUT="$(codesign -dvv -- "$TARGET_PATH" 2>&1)" || die "failed to inspect signature metadata for '$TARGET_PATH'" "codesign -dvv exited non-zero." "inspect '$TARGET_PATH' manually with 'codesign -dvv'." 1
DR_OUT="$(codesign -d -r- -- "$TARGET_PATH" 2>&1)" || die "failed to inspect Designated Requirement for '$TARGET_PATH'" "codesign -d -r- exited non-zero." "inspect '$TARGET_PATH' manually with 'codesign -d -r-'." 1

if ! printf '%s\n' "$DVV_OUT" | grep -Fqx "Identifier=$IDENTIFIER"; then
  die "signed identifier mismatch for '$TARGET_PATH'" "codesign -dvv did not report Identifier=$IDENTIFIER." "ensure scripts/codesign-owo.sh stamps --identifier explicitly." 1
fi

if ! printf '%s\n' "$DVV_OUT" | grep -Eq '^CodeDirectory .*flags=0x[0-9a-fA-F]+\(([^)]*,)?runtime(,[^)]*)?\)'; then
  die "Hardened Runtime flag missing on '$TARGET_PATH'" "codesign -dvv did not report 'runtime' in CodeDirectory flags." "ensure --sign precedes --options runtime on macOS 15.7+." 1
fi

# macOS csreq / codesign -d -r- quotes dotted identifiers ("dev.owo.mux") but omits quotes on
# dotless alphanumeric identifiers (owod); accept both forms anchored on word/whitespace bounds.
if ! printf '%s\n' "$DR_OUT" | grep -Fq "identifier \"$IDENTIFIER\"" \
  && ! printf '%s\n' "$DR_OUT" | grep -Eq "(^|[[:space:]])identifier[[:space:]]+${IDENTIFIER}([[:space:]]|\$)"; then
  die "Designated Requirement missing canonical identifier on '$TARGET_PATH'" "codesign -d -r- output did not contain identifier '$IDENTIFIER': $DR_OUT" "re-sign via scripts/codesign-owo.sh." 1
fi

if [ "$EXPECT_UNIFIED_DR" -eq 1 ]; then
  for req_tok in \
    "anchor apple generic" \
    "subject.OU" \
    "$RESOLVED_TEAM_ID" \
    "1.2.840.113635.100.6.2.6" \
    "1.2.840.113635.100.6.1.13" \
    "1.2.840.113635.100.6.2.1" \
    "1.2.840.113635.100.6.1.2"; do
    if ! printf '%s\n' "$DR_OUT" | grep -Fq "$req_tok"; then
      die "Designated Requirement missing unified Dev <-> Prod token '$req_tok' on '$TARGET_PATH'" "codesign -d -r- output: $DR_OUT" "re-sign via scripts/codesign-owo.sh with a valid Apple Team ID." 1
    fi
  done
fi

echo "ok: signed & verified $TARGET_PATH (id=$IDENTIFIER, identity=$RESOLVED_CN, team=${RESOLVED_TEAM_ID:-adhoc}, runtime=yes)"
