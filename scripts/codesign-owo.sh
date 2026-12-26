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
#   - Post-sign verification (--verify --deep --strict -v + Identifier + runtime + DR OU == TeamID).
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/codesign-owo.sh [OPTIONS] <target-path>
       scripts/codesign-owo.sh --heal-installed [OPTIONS]

Options:
  -i, --identifier <id>             Explicit canonical signing identifier (inferred for known OwO targets)
  -s, --identity <id>               Explicit signing identity (overrides env & Keychain auto-detection)
  -t, --team-id <team>              Explicit Apple Team ID (subject.OU); falls back to OWO_TEAM_ID / OWO_DEVELOPMENT_TEAM / APPLE_TEAM_ID
      --entitlements <path>         Apply explicit entitlements plist instead of preserving existing ones
      --entitlements-if-missing <p> Preserve existing entitlements if present, else apply <p>
      --timestamp                   Force Apple secure timestamp server (auto-enabled for Developer ID Application*)
      --no-timestamp                Disable Apple secure timestamp server (--timestamp=none)
      --allow-adhoc                 Allow ad-hoc "-" signing when no Apple cert is present (CI smoke checks only)
      --heal-installed       Safely re-sign legacy DR-mismatched OwO core binaries and .app bundles
                             (stop running OwO daemons/apps before healing and restart afterward)
      --owo-home <path>      OwO home root for --heal-installed (default: ${OWO_HOME:-$HOME/.owo})
      --apps-dir <path>      Applications directory for --heal-installed (default: /Applications)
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
    "OwO Pty.app"|owo-ptyd)           printf '%s\n' "dev.owo.ptyd" ;;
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
    "OwO Print.app"|owo-printd)       printf '%s\n' "dev.owo.printd" ;;
    "OwO OSRS.app"|owo-osrsd)         printf '%s\n' "dev.owo.osrsd" ;;
    "dev.owo-workshop.owo-core-xpc.xpc"|owo-core-xpc)
                                      printf '%s\n' "dev.owo-workshop.owo-core-xpc" ;;
    "dev.owo-workshop.owo-speak.camera-extension.systemextension"|dev.owo-workshop.owo-speak.camera-extension)
                                      printf '%s\n' "dev.owo-workshop.owo-speak.camera-extension" ;;
    *)                                return 1 ;;
  esac
}

EXPLICIT_IDENTIFIER=""
EXPLICIT_IDENTITY=""
EXPLICIT_TEAM_ID="${OWO_TEAM_ID:-${OWO_DEVELOPMENT_TEAM:-${APPLE_TEAM_ID:-}}}"
ENTITLEMENTS_PATH=""
ENTITLEMENTS_IF_MISSING_PATH=""
TIMESTAMP_MODE="auto"
ALLOW_ADHOC=0
HEAL_INSTALLED=0
HEAL_OWO_HOME=""
HEAL_APPS_DIR=""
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
    --entitlements-if-missing)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "missing value for --entitlements-if-missing" "entitlements path cannot be empty." "pass a valid .plist path after --entitlements-if-missing." 2
      ENTITLEMENTS_IF_MISSING_PATH="$2"
      shift 2
      ;;
    --timestamp)
      TIMESTAMP_MODE="on"
      shift
      ;;
    --no-timestamp)
      TIMESTAMP_MODE="off"
      shift
      ;;
    --allow-adhoc)
      ALLOW_ADHOC=1
      shift
      ;;
    --heal-installed)
      HEAL_INSTALLED=1
      shift
      ;;
    --owo-home)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "missing value for --owo-home" "OwO home path cannot be empty." "pass a valid directory path after --owo-home." 2
      HEAL_OWO_HOME="$2"
      shift 2
      ;;
    --apps-dir)
      [ "$#" -ge 2 ] && [ -n "$2" ] || die "missing value for --apps-dir" "Applications directory path cannot be empty." "pass a valid directory path after --apps-dir." 2
      HEAL_APPS_DIR="$2"
      shift 2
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
      if [ "$HEAL_INSTALLED" -eq 1 ]; then
        [ "$#" -eq 0 ] || die "unexpected target argument with --heal-installed" "--heal-installed discovers OwO core targets automatically." "omit target paths when passing --heal-installed." 2
      else
        if [ -n "$TARGET_PATH" ] || [ "$#" -ne 1 ]; then
          die "expected exactly one target path" "got duplicate or missing target arguments around --." "invoke scripts/codesign-owo.sh [OPTIONS] <target-path>." 2
        fi
        TARGET_PATH="$1"
        shift
      fi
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

if [ "$HEAL_INSTALLED" -eq 1 ]; then
  if [ -n "$TARGET_PATH" ]; then
    die "unexpected target path with --heal-installed" "--heal-installed discovers OwO core targets automatically." "omit target paths when passing --heal-installed." 2
  fi
  if [ -n "$EXPLICIT_IDENTIFIER" ]; then
    die "--identifier cannot be combined with --heal-installed" "each installed target uses its own canonical identifier." "omit --identifier when using --heal-installed." 2
  fi
  if [ -n "$ENTITLEMENTS_PATH" ] || [ -n "$ENTITLEMENTS_IF_MISSING_PATH" ]; then
    die "--entitlements and --entitlements-if-missing cannot be combined with --heal-installed" "--heal-installed preserves each installed target's existing entitlements." "omit --entitlements / --entitlements-if-missing when using --heal-installed." 2
  fi
else
  if [ -n "$HEAL_OWO_HOME" ] || [ -n "$HEAL_APPS_DIR" ]; then
    die "--owo-home and --apps-dir require --heal-installed" "install discovery directories only apply to --heal-installed mode." "add --heal-installed or omit --owo-home / --apps-dir." 2
  fi
  [ -n "$TARGET_PATH" ] || die "missing target path" "no binary or .app bundle path was provided." "run 'bash scripts/codesign-owo.sh [OPTIONS] <target-path>'." 2

  # Strip trailing slashes (preserving "/") so "OwO Mux.app/" resolves its canonical basename.
  while [ "$TARGET_PATH" != "/" ] && [ "${TARGET_PATH%/}" != "$TARGET_PATH" ]; do
    TARGET_PATH="${TARGET_PATH%/}"
  done

  if [ "$DRY_RUN" -eq 0 ] && [ ! -e "$TARGET_PATH" ]; then
    die "signing target not found: $TARGET_PATH" "path does not exist on disk." "build or stage the binary/.app bundle before invoking scripts/codesign-owo.sh." 1
  fi
fi

if [ -n "$ENTITLEMENTS_PATH" ] && [ -n "$ENTITLEMENTS_IF_MISSING_PATH" ]; then
  die "--entitlements and --entitlements-if-missing are mutually exclusive" "both explicit replacement and conditional fallback entitlements were passed." "pass either --entitlements or --entitlements-if-missing, not both." 2
fi
if [ -n "$ENTITLEMENTS_PATH" ] && [ ! -f "$ENTITLEMENTS_PATH" ]; then
  die "entitlements file not found: $ENTITLEMENTS_PATH" "explicit --entitlements path does not exist or is not a regular file." "provide a valid entitlements .plist file or omit --entitlements to preserve existing entitlements." 1
fi
if [ -n "$ENTITLEMENTS_IF_MISSING_PATH" ] && [ ! -f "$ENTITLEMENTS_IF_MISSING_PATH" ]; then
  die "entitlements file not found: $ENTITLEMENTS_IF_MISSING_PATH" "explicit --entitlements-if-missing path does not exist or is not a regular file." "provide a valid entitlements .plist file or omit --entitlements-if-missing." 1
fi

command -v codesign >/dev/null 2>&1 || die "codesign not found" "macOS codesign tool is missing from PATH." "run on macOS with Xcode Command Line Tools installed." 1
command -v python3 >/dev/null 2>&1 || die "python3 not found" "python3 is required for identity resolution." "ensure python3 is available on PATH." 1

IDENTIFIER=""
if [ "$HEAL_INSTALLED" -eq 0 ]; then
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


def is_dev_id_cn(cn: str) -> bool:
    return cn == "Developer ID Application" or cn.startswith("Developer ID Application:")


def is_apple_signing_cn(cn: str) -> bool:
    return (
        is_dev_id_cn(cn)
        or cn == "Apple Development"
        or cn.startswith("Apple Development:")
    )


def extract_team_id_from_cn(cn: str) -> str:
    # Only Developer ID Application CN parentheticals carry Team ID; Apple Development CN
    # parentheticals carry a personal User ID and must come from X.509 subject.OU.
    if not is_dev_id_cn(cn):
        return ""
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
    subj_line = re.sub(r"^subject\s*=\s*", "", subj.stdout.strip())
    parts: list[str] = []
    if subj_line.startswith("/"):
        # LibreSSL slash-delimited RDN list: split on unescaped '/'.
        buf: list[str] = []
        esc = False
        for ch in subj_line[1:]:
            if esc:
                buf.append(ch)
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == "/":
                parts.append("".join(buf).strip())
                buf = []
            else:
                buf.append(ch)
        if buf:
            parts.append("".join(buf).strip())
    else:
        # OpenSSL 3 comma-delimited RDN list: split on commas outside quotes/escapes.
        buf = []
        in_quotes = False
        esc = False
        for ch in subj_line:
            if esc:
                buf.append(ch)
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == '"':
                in_quotes = not in_quotes
            elif ch == "," and not in_quotes:
                parts.append("".join(buf).strip())
                buf = []
            else:
                buf.append(ch)
        if buf:
            parts.append("".join(buf).strip())
    for rdn in parts:
        m = re.fullmatch(r"OU\s*=\s*([A-Z0-9]{10})", rdn)
        if m:
            return m.group(1)
    return ""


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
        found = extract_team_id_from_cert(sha1, cn) or extract_team_id_from_cn(cn)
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
team_id = team_override or extract_team_id_from_cert(sha1, cn) or extract_team_id_from_cn(cn)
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

if [ "$TIMESTAMP_MODE" = "on" ]; then
  TIMESTAMP_ARG="--timestamp"
elif [ "$TIMESTAMP_MODE" = "off" ]; then
  TIMESTAMP_ARG="--timestamp=none"
else
  case "$RESOLVED_CN" in
    "Developer ID Application"|"Developer ID Application:"*)
      TIMESTAMP_ARG="--timestamp"
      ;;
    *)
      TIMESTAMP_ARG="--timestamp=none"
      ;;
  esac
fi

extract_dvv_team_id() {
  printf '%s\n' "$1" | sed -n 's/^TeamIdentifier=//p' | head -n 1 | tr -d '\r'
}

extract_dr_ou_unique() {
  # Fail-closed Designated Requirement subject.OU parser matching Rust's extract_dr_subject_ou:
  # skips quoted strings and /* ... */ comments, validates every bare subject.OU clause, and
  # prints the single consistent OU (or prints nothing if missing, malformed, or conflicting).
  python3 - "$1" <<'PY'
import sys

dr = sys.argv[1]
n = len(dr)
i = 0
found = None

while i < n:
    ch = dr[i]
    if ch == '"':
        i += 1
        closed = False
        while i < n:
            if dr[i] == "\\" and i + 1 < n:
                i += 2
                continue
            if dr[i] == '"':
                i += 1
                closed = True
                break
            i += 1
        if not closed:
            sys.exit(0)
        continue
    if ch == "/" and i + 1 < n and dr[i + 1] == "*":
        end = dr.find("*/", i + 2)
        if end == -1:
            sys.exit(0)
        i = end + 2
        continue
    if dr.startswith("subject.OU", i):
        prev_ok = i > 0 and dr[i - 1] == "["
        after = i + len("subject.OU")
        if not prev_ok or after >= n or dr[after] != "]":
            sys.exit(0)
        j = after + 1
        while j < n and dr[j].isspace():
            j += 1
        if j >= n or dr[j] != "=":
            sys.exit(0)
        j += 1
        while j < n and dr[j].isspace():
            j += 1
        if j >= n:
            sys.exit(0)
        if dr[j] == '"':
            j += 1
            start = j
            end_q = dr.find('"', start)
            if end_q == -1:
                sys.exit(0)
            tok = dr[start:end_q]
            j = end_q + 1
        else:
            start = j
            while j < n and dr[j].isascii() and dr[j].isalnum():
                j += 1
            tok = dr[start:j]
            if j < n and not (dr[j].isspace() or dr[j] == ")" or dr.startswith("/*", j)):
                sys.exit(0)
        if not tok or not (tok.isascii() and tok.isalnum()):
            sys.exit(0)
        if found is None:
            found = tok
        elif found != tok:
            sys.exit(0)
        i = j
        continue
    i += 1

if found:
    print(found)
PY
}

missing_unified_dr_token() {
  local dr_out="$1"
  local team_id="$2"
  local req_tok
  for req_tok in \
    "anchor apple generic" \
    "subject.OU" \
    "$team_id" \
    "1.2.840.113635.100.6.2.6" \
    "1.2.840.113635.100.6.1.13" \
    "1.2.840.113635.100.6.2.1" \
    "1.2.840.113635.100.6.1.2"; do
    if ! printf '%s\n' "$dr_out" | grep -Fq "$req_tok"; then
      printf '%s\n' "$req_tok"
      return 1
    fi
  done
  return 0
}

sign_and_verify_target() {
  local target_path="$1"
  local identifier="$2"
  local dr_expr expect_unified_dr requirements_arg

  if [ "$IS_ADHOC" -eq 0 ] && [ "$IS_APPLE" -eq 1 ] && [ -n "$RESOLVED_TEAM_ID" ]; then
    # Unified Dev <-> Prod Designated Requirement: matches BOTH Developer ID Application
    # (6.2.6 / 6.1.13) and Apple Development (6.2.1 / 6.1.2) under the same Team ID so macOS
    # TCC and Keychain permissions survive Dev <-> Prod transitions.
    dr_expr="identifier \"${identifier}\" and anchor apple generic and certificate leaf[subject.OU] = \"${RESOLVED_TEAM_ID}\" and ((certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */) or (certificate 1[field.1.2.840.113635.100.6.2.1] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.2] /* exists */))"
    expect_unified_dr=1
  else
    dr_expr="identifier \"${identifier}\""
    expect_unified_dr=0
  fi

  requirements_arg="=designated => ${dr_expr}"

  # CRITICAL (macOS 15.7 codesign(1)): --sign MUST appear BEFORE --options runtime.
  local codesign_cmd=(
    codesign
    --force
    --sign "$RESOLVED_IDENTITY"
    --options runtime
    "$TIMESTAMP_ARG"
    --identifier "$identifier"
    --requirements "$requirements_arg"
  )
  if [ -n "$ENTITLEMENTS_PATH" ]; then
    codesign_cmd+=(--entitlements "$ENTITLEMENTS_PATH")
  elif [ -n "$ENTITLEMENTS_IF_MISSING_PATH" ]; then
    if [ -e "$target_path" ] && codesign -d --entitlements - --xml -- "$target_path" 2>/dev/null | grep -Fq "<plist"; then
      codesign_cmd+=(--preserve-metadata=entitlements)
    else
      codesign_cmd+=(--entitlements "$ENTITLEMENTS_IF_MISSING_PATH")
    fi
  else
    codesign_cmd+=(--preserve-metadata=entitlements)
  fi
  codesign_cmd+=(-- "$target_path")

  if [ "$DRY_RUN" -eq 1 ]; then
    printf 'dry-run: identity=%s cn=%s team_id=%s identifier=%s\n' \
      "$RESOLVED_IDENTITY" "$RESOLVED_CN" "${RESOLVED_TEAM_ID:-none}" "$identifier"
    printf 'dry-run: dr=%s\n' "$requirements_arg"
    printf 'dry-run: cmd='
    printf '%q ' "${codesign_cmd[@]}"
    printf '\n'
    return 0
  fi

  # Strip quarantine/FinderInfo/provenance xattrs before sealing (-s avoids following symlinks).
  if command -v xattr >/dev/null 2>&1; then
    if ! xattr -crs -- "$target_path"; then
      die "failed to strip extended attributes on '$target_path'" "xattr -crs exited non-zero." "verify write permissions on '$target_path' and retry." 1
    fi
  fi

  if ! "${codesign_cmd[@]}"; then
    die "codesign failed for '$target_path'" "signing with identity '$RESOLVED_CN' ($RESOLVED_IDENTITY) failed." "unlock Keychain or check certificate validity via 'security find-identity -v -p codesigning'." 1
  fi

  # Post-sign verification: strict deep verify WITH -v (evaluates DR against signature),
  # Identifier, Hardened Runtime flag, and DR subject.OU == TeamIdentifier.
  if ! codesign --verify --deep --strict -v -- "$target_path"; then
    die "codesign verification failed for '$target_path'" "signed artifact failed 'codesign --verify --deep --strict -v'." "re-check bundle layout, nested executables, Designated Requirement subject.OU, and certificate chain." 1
  fi

  local dvv_out dr_out dvv_team_id dr_ou_values dr_ou_count
  dvv_out="$(codesign -dvv -- "$target_path" 2>&1)" || die "failed to inspect signature metadata for '$target_path'" "codesign -dvv exited non-zero." "inspect '$target_path' manually with 'codesign -dvv'." 1
  dr_out="$(codesign -d -r- -- "$target_path" 2>/dev/null)" || die "failed to inspect Designated Requirement for '$target_path'" "codesign -d -r- exited non-zero." "inspect '$target_path' manually with 'codesign -d -r-'." 1

  if ! printf '%s\n' "$dvv_out" | grep -Fqx "Identifier=$identifier"; then
    die "signed identifier mismatch for '$target_path'" "codesign -dvv did not report Identifier=$identifier." "ensure scripts/codesign-owo.sh stamps --identifier explicitly." 1
  fi

  if ! printf '%s\n' "$dvv_out" | grep -Eq '^CodeDirectory .*flags=0x[0-9a-fA-F]+\(([^)]*,)?runtime(,[^)]*)?\)'; then
    die "Hardened Runtime flag missing on '$target_path'" "codesign -dvv did not report 'runtime' in CodeDirectory flags." "ensure --sign precedes --options runtime on macOS 15.7+." 1
  fi

  # macOS csreq / codesign -d -r- quotes dotted identifiers ("dev.owo.mux") but omits quotes on
  # dotless alphanumeric identifiers (owod); accept both forms anchored on word/whitespace bounds.
  if ! printf '%s\n' "$dr_out" | grep -Fq "identifier \"$identifier\"" \
    && ! printf '%s\n' "$dr_out" | grep -Eq "(^|[[:space:]])identifier[[:space:]]+${identifier}([[:space:]]|\$)"; then
    die "Designated Requirement missing canonical identifier on '$target_path'" "codesign -d -r- output did not contain identifier '$identifier': $dr_out" "re-sign via scripts/codesign-owo.sh." 1
  fi

  if [ "$expect_unified_dr" -eq 1 ]; then
    local missing_tok
    if ! missing_tok="$(missing_unified_dr_token "$dr_out" "$RESOLVED_TEAM_ID")"; then
      die "Designated Requirement missing unified Dev <-> Prod token '$missing_tok' on '$target_path'" "codesign -d -r- output: $dr_out" "re-sign via scripts/codesign-owo.sh with a valid Apple Team ID." 1
    fi
    if printf '%s\n' "$dr_out" | grep -Eiq '\bcdhash\b'; then
      die "Designated Requirement unexpectedly pins cdhash on '$target_path'" "codesign -d -r- output: $dr_out" "re-sign via scripts/codesign-owo.sh with a valid Apple signing certificate." 1
    fi

    dvv_team_id="$(extract_dvv_team_id "$dvv_out")"
    if [ -z "$dvv_team_id" ] || [ "$dvv_team_id" = "not set" ]; then
      die "missing TeamIdentifier on '$target_path'" "codesign -dvv reported '${dvv_team_id:-empty}' instead of Apple Team ID '$RESOLVED_TEAM_ID'." "re-sign with a valid Developer ID Application or Apple Development certificate." 1
    fi

    dr_ou_values="$(extract_dr_ou_unique "$dr_out")"
    if [ -z "$dr_ou_values" ] || [ "$dr_ou_values" != "$dvv_team_id" ] || [ "$dr_ou_values" != "$RESOLVED_TEAM_ID" ]; then
      die "Designated Requirement subject.OU mismatch on '$target_path'" "DR subject.OU='${dr_ou_values:-none}' does not match TeamIdentifier='$dvv_team_id' (expected '$RESOLVED_TEAM_ID')." "ensure X.509 subject.OU is extracted and re-sign via scripts/codesign-owo.sh." 1
    fi
  fi

  echo "ok: signed & verified $target_path (id=$identifier, identity=$RESOLVED_CN, team=${RESOLVED_TEAM_ID:-adhoc}, runtime=yes)"
}

if [ "$HEAL_INSTALLED" -eq 1 ]; then
  if [ "$IS_ADHOC" -eq 1 ] || [ "$IS_APPLE" -ne 1 ] || [ -z "$RESOLVED_TEAM_ID" ]; then
    die "--heal-installed requires a valid Apple signing certificate" "refusing to heal installed OwO targets with ad-hoc or non-Apple identity '$RESOLVED_CN'." "unlock a Developer ID Application or Apple Development certificate in Keychain and retry." 1
  fi

  heal_home="${HEAL_OWO_HOME:-${OWO_HOME:-$HOME/.owo}}"
  heal_apps="${HEAL_APPS_DIR:-/Applications}"
  releases_dir="$heal_home/global/releases"
  current_rel="$releases_dir/current"
  if [ -d "$current_rel" ]; then
    releases_real="$(cd -- "$releases_dir" && pwd -P)"
    current_rel="$(cd -- "$current_rel" && pwd -P)"
    case "$current_rel" in
      "$releases_real"/*) ;;
      *)
        die "refusing to heal release outside '$releases_real'" "current release resolved to '$current_rel'." "repair '$releases_dir/current' before healing." 1
        ;;
    esac
    for sub in bin libexec; do
      if [ -L "$current_rel/$sub" ]; then
        die "refusing to heal symlinked directory '$current_rel/$sub'" "installed release subdirectories must be real directories." "re-activate the canonical release before healing." 1
      fi
    done
  fi

  # Heal nested OwO Pty.app strictly inside-out before outer OwO Mux.app.
  for sub in "$heal_apps/OwO Mux.app/Contents" "$heal_apps/OwO Mux.app/Contents/Helpers"; do
    if [ -L "$sub" ]; then
      die "refusing to heal symlink directory '$sub'" "OwO Mux.app bundle structure must not contain symlinks." "reinstall OwO Mux.app via scripts/package-mux-app.sh." 1
    fi
  done
  # Guard OwO Speak.app structure & SystemExtensions before healing nested XPC inside-out.
  for sub in "$heal_apps/OwO Speak.app/Contents" "$heal_apps/OwO Speak.app/Contents/XPCServices"; do
    if [ -L "$sub" ]; then
      die "refusing to heal symlink directory '$sub'" "OwO Speak.app bundle structure must not contain symlinks." "reinstall OwO Speak.app via swift/owo-speak/scripts/build-release-app.sh." 1
    fi
  done
  if [ ! -L "$heal_apps/OwO Speak.app" ] && [ -d "$heal_apps/OwO Speak.app/Contents/Library/SystemExtensions" ]; then
    die "refusing to heal bundle containing SystemExtensions: '$heal_apps/OwO Speak.app'" "in-place re-signing of SystemExtension bundles is disallowed." "rebuild and install via the official signed bundle pipeline." 1
  fi

  candidates=(
    "$heal_apps/OwO Mux.app/Contents/Helpers/OwO Pty.app"
    "$heal_apps/OwO Mux.app"
    "$heal_apps/OwO Buddy.app"
    "$heal_apps/OwO Macros.app"
    "$heal_apps/OwO Speak.app/Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc"
    "$heal_apps/OwO Speak.app"
    "$heal_apps/OwO Frame.app"
    "$heal_apps/OwO Print.app"
    "$heal_apps/OwO OSRS.app"
    "$current_rel/bin/owo"
    "$current_rel/bin/owod"
    "$current_rel/libexec/owo-ptyd"
    "$current_rel/libexec/owo-authd"
    "$current_rel/libexec/owo-hw-broker"
    "$current_rel/libexec/owo-stats"
    "$current_rel/libexec/owo-buddyd"
    "$current_rel/libexec/owo-updater"
    "$current_rel/libexec/owo-ssh-bridge"
    "$current_rel/libexec/owo-auth-probe"
  )

  healed=0
  already_ok=0
  skipped=0

  for cand in "${candidates[@]}"; do
    if [ -L "$cand" ]; then
      die "refusing to heal symlink target '$cand'" "installed OwO artifacts must be real files or .app directories." "reinstall or re-activate the canonical OwO release before healing." 1
    fi
    if [ ! -e "$cand" ]; then
      skipped=$((skipped + 1))
      continue
    fi
    if [ -d "$cand/Contents/Library/SystemExtensions" ]; then
      die "refusing to heal bundle containing SystemExtensions: '$cand'" "in-place re-signing of SystemExtension bundles is disallowed." "rebuild and install via the official signed bundle pipeline." 1
    fi

    cand_base="$(basename -- "$cand")"
    cand_id="$(canonical_identifier_for_basename "$cand_base")"

    dvv_existing="$(codesign -dvv -- "$cand" 2>&1 || true)"
    dr_existing="$(codesign -d -r- -- "$cand" 2>/dev/null || true)"
    existing_team="$(extract_dvv_team_id "$dvv_existing")"
    existing_dr_ou="$(extract_dr_ou_unique "$dr_existing")"

    if codesign --verify --deep --strict -v -- "$cand" >/dev/null 2>&1 \
      && printf '%s\n' "$dvv_existing" | grep -Fqx "Identifier=$cand_id" \
      && printf '%s\n' "$dvv_existing" | grep -Eq '^CodeDirectory .*flags=0x[0-9a-fA-F]+\(([^)]*,)?runtime(,[^)]*)?\)' \
      && [ "$existing_team" = "$RESOLVED_TEAM_ID" ] \
      && [ -n "$existing_dr_ou" ] \
      && [ "$existing_dr_ou" = "$RESOLVED_TEAM_ID" ] \
      && missing_unified_dr_token "$dr_existing" "$RESOLVED_TEAM_ID" >/dev/null; then
      already_ok=$((already_ok + 1))
      continue
    fi

    if [ -z "$existing_team" ] || [ "$existing_team" = "not set" ]; then
      die "refusing to heal unsigned or ad-hoc target '$cand'" "installed artifact has no Apple TeamIdentifier to verify ownership." "reinstall or explicitly sign '$cand' via scripts/codesign-owo.sh." 1
    fi
    if [ "$existing_team" != "$RESOLVED_TEAM_ID" ]; then
      die "refusing cross-team heal for '$cand'" "installed TeamIdentifier='$existing_team' does not match active signing Team ID '$RESOLVED_TEAM_ID'." "sign with the owning Team ID certificate or pass --team-id '$existing_team'." 1
    fi
    if ! codesign --verify --deep --strict -- "$cand" >/dev/null 2>&1; then
      die "refusing to heal tampered artifact '$cand'" "on-disk cryptographic seal failed 'codesign --verify --deep --strict'." "rebuild and reinstall '$cand' cleanly rather than re-signing in place." 1
    fi

    if [ "$DRY_RUN" -eq 1 ]; then
      printf 'dry-run: heal %s (id=%s existing_team=%s existing_dr_ou=%s -> team=%s)\n' \
        "$cand" "$cand_id" "$existing_team" "${existing_dr_ou:-none}" "$RESOLVED_TEAM_ID"
      healed=$((healed + 1))
    else
      sign_and_verify_target "$cand" "$cand_id"
      healed=$((healed + 1))
    fi
  done

  echo "ok: heal-installed complete (healed=$healed already_ok=$already_ok skipped=$skipped team=$RESOLVED_TEAM_ID)"
  exit 0
fi

sign_and_verify_target "$TARGET_PATH" "$IDENTIFIER"
