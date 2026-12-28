#!/usr/bin/env bash
# Compatibility shim: OwO Macros.app packaging lives in scripts/owo_packaging.
# Signing still follows scripts/codesign-owo.sh policy through the unified module.
set -euo pipefail
WS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
exec python3 -B "$WS_ROOT/scripts/package-owo.py" package --product macros --legacy-swift "$@"
