#!/usr/bin/env bash
# Compatibility shim: OwO Mux.app packaging lives in scripts/owo_packaging.
set -euo pipefail
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
for arg in "$@"; do
  if [ "$arg" = "-h" ] || [ "$arg" = "--help" ]; then
    echo "Usage: scripts/package-mux-app.sh [--check | --out <dir> [--binary <path>] [--ptyd-binary <path>] [--version <ver>] [--bundle-version <ver>] [--sign | --no-sign]]"
    exit 0
  fi
done
exec python3 -B "$ROOT_DIR/scripts/package-owo.py" package --product mux "$@"
