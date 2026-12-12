#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "==> [1/5] cargo test --workspace"
cargo test --workspace

echo "==> [2/5] cargo clippy --workspace --all-targets -- -D warnings"
cargo clippy --workspace --all-targets -- -D warnings

echo "==> [3/5] Boundary check: zero rusqlite in crates/owo-cli"
if cargo tree -p owo-cli --prefix none | grep -Eq '^rusqlite\b'; then
  echo "ERROR: crates/owo-cli MUST NOT depend on rusqlite" >&2
  exit 1
fi
if grep -Eq '\brusqlite\b' crates/owo-cli/Cargo.toml; then
  echo "ERROR: rusqlite found in crates/owo-cli/Cargo.toml" >&2
  exit 1
fi

echo "==> [4/5] Boundary check: zero HTTP/network crates in Zone B1 core crates"
for pkg in owod owo-ctl owo-buddyd owo-hw-broker; do
  if cargo tree -p "$pkg" --prefix none | grep -Eq '^(reqwest|hyper|ureq)\b'; then
    echo "ERROR: Zone B1 crate '$pkg' MUST NOT depend on HTTP/network crates (reqwest/hyper/ureq)" >&2
    exit 1
  fi
done

echo "==> [5/5] ADR-0002 check: zero personal/machine paths in tracked files"
# Build regex segments dynamically so this script itself never contains forbidden path literals.
FORBIDDEN_REGEX="(/""Users/|/""Volumes/|/""opt/homebrew)"
TRACKED_FILES="$(git ls-files -- ':!*.ttf' ':!*.png')"
if [ -n "$TRACKED_FILES" ]; then
  if printf '%s\n' "$TRACKED_FILES" | xargs grep -nE "$FORBIDDEN_REGEX"; then
    echo "ERROR: ADR-0002 violation — personal or machine-specific path found in tracked files" >&2
    exit 1
  fi
fi

echo "==> All Wave 0 CI checks passed!"
