#!/usr/bin/env bash
# Compatibility shim: OwO Print.app packaging lives in scripts/owo_packaging.
set -euo pipefail
WS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
for arg in "$@"; do
  if [ "$arg" = "-h" ] || [ "$arg" = "--help" ]; then
    cat <<'EOF'
Usage: apps/owo-print/scripts/package-app.sh [OPTIONS]

Modes:
  --check                      Stage OwO Print.app in a temp dir and validate layout, plist, and manifest
  --out <dir>                  Assemble OwO Print.app into <dir>

Options:
  --binary <path>              Executable owo-printd Mach-O binary (default in --out: <workspace>/target/release/owo-printd)
  --version <ver>              Override CFBundleShortVersionString & manifest version
  --bundle-version <ver>       Override CFBundleVersion (defaults to --version)
  --sign                       Sign the bundle (default for --out; opt-in for --check)
  --no-sign                    Skip signing (default for --check)
  --allow-adhoc                Allow ad-hoc "-" signing when no Apple cert is available (CI/local smoke tests only)
  --identity <id>              Explicit signing identity (CN or 40-char SHA-1)
  --team-id <team>             Explicit 10-char Apple Team ID (subject.OU)
  --timestamp                  Force Apple secure timestamp server (auto-enabled for Developer ID Application*)
  --no-timestamp               Disable Apple secure timestamp server (--timestamp=none)
  --dry-run-sign               Resolve identity/Team ID/DR and print codesign command without signing
  --codesign-script <path>     Explicit path to OwO codesign-owo.sh helper
  -h, --help                   Show this help message
EOF
    exit 0
  fi
done
exec python3 -B "$WS_ROOT/scripts/package-owo.py" package --product print "$@"
