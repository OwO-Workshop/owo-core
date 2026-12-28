#!/usr/bin/env bash
# Compatibility shim: signing policy lives in scripts/owo_packaging.
# Delegated invariants kept visible for callers that inspect this helper:
#   codesign --verify --deep --strict -v
#   unified DR OIDs 1.2.840.113635.100.6.2.6 / 1.2.840.113635.100.6.1.13
#   and 1.2.840.113635.100.6.2.1 / 1.2.840.113635.100.6.1.2
#   fail closed when a unified DR pins cdhash
set -euo pipefail
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Compatibility for callers that extract this function from this file.
extract_dr_ou_unique() {
  PYTHONPATH="$(cd "$(dirname "${script_path:-$ROOT_DIR/scripts/codesign-owo.sh}")" && pwd)" python3 -c 'import sys; from owo_packaging.dr import extract_dr_ou_unique; sys.stdout.write(extract_dr_ou_unique(sys.argv[1]))' "$1"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  for arg in "$@"; do
    if [ "$arg" = "-h" ] || [ "$arg" = "--help" ]; then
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
      exit 0
    fi
  done
  exec python3 -B "$ROOT_DIR/scripts/package-owo.py" sign "$@"
fi
