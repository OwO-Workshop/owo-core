#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "==> [1/8] cargo test --workspace --locked --all-features (launchd state must not change)"
bash scripts/launchd-snapshot.sh cargo test --workspace --locked --all-features

echo "==> Tier 5 OwO Control audit and replay evidence"
python3 -B scripts/test_companion_inventory.py
python3 -B scripts/test_cutting_edge.py
python3 -B scripts/test_updater_install.py
# Keep the historical exception list frozen even if the inventory changes.
echo '8430e890e1e2fe42130e764cc997f8f1d61879bf53b825c17d367be7cdacf88d  spec/control-parity/debt-ed089b7.txt' | shasum -a 256 -c -
cargo test --locked --all-features -p owo-mux --test control_parity -- --show-output

echo "==> [2/8] cargo clippy --workspace --locked --all-targets --all-features -- -D warnings"
cargo clippy --workspace --locked --all-targets --all-features -- -D warnings

echo "==> [3/8] Schema & workspace component manifest validation"
python3 scripts/validate-schemas.py

echo "==> [4/8] Micro-benchmark smoke gate (buddy_sprites_bench --test)"
cargo bench -p owo-mux --locked --bench buddy_sprites_bench -- --test

echo "==> [5/8] OwO Mux .app bundle layout check"
bash scripts/package-mux-app.sh --check

echo "==> [6/8] Boundary check: zero rusqlite in crates/owo-cli"
CLI_TREE="$(cargo tree -p owo-cli --locked --all-features --prefix none)"
if printf '%s\n' "$CLI_TREE" | grep -Eq '^rusqlite\b'; then
  echo "ERROR: crates/owo-cli MUST NOT depend on rusqlite" >&2
  exit 1
fi
if grep -Eq '\brusqlite\b' crates/owo-cli/Cargo.toml; then
  echo "ERROR: rusqlite found in crates/owo-cli/Cargo.toml" >&2
  exit 1
fi

echo "==> [7/8] Boundary check: zero HTTP/network crates or std::net:: in Zone B1 crates"
for pkg in owod owo-ctl owo-packs owo-buddyd owo-hw-broker owo-stats owo-mux owo-authd owo-ptyd; do
  PKG_TREE="$(cargo tree -p "$pkg" --locked --all-features --prefix none)"
  if printf '%s\n' "$PKG_TREE" | grep -Eq '^(reqwest|hyper|ureq|surf|isahc|awc)\b'; then
    echo "ERROR: Zone B1 crate '$pkg' MUST NOT depend on HTTP/network crates (reqwest/hyper/ureq/surf/isahc/awc)" >&2
    exit 1
  fi
  if [ ! -d "crates/$pkg/src" ]; then
    echo "ERROR: expected source directory crates/$pkg/src not found" >&2
    exit 1
  fi
  if grep -rnE '\bstd::net::' "crates/$pkg/src"; then
    echo "ERROR: Zone B1 crate '$pkg' MUST NOT use std::net:: in crates/$pkg/src" >&2
    exit 1
  fi
done

echo "==> [8/8] ADR-0002 check: zero personal/machine paths in tracked files"
# Build regex segments dynamically so this script itself never contains forbidden path literals.
FORBIDDEN_REGEX="(/""Users/|/""Volumes/|/""opt/homebrew)"
TRACKED_FILES="$(git ls-files -- ':!*.ttf' ':!*.png' ':!*.icns')"
if [ -n "$TRACKED_FILES" ]; then
  if printf '%s\n' "$TRACKED_FILES" | xargs grep -nE "$FORBIDDEN_REGEX"; then
    echo "ERROR: ADR-0002 violation — personal or machine-specific path found in tracked files" >&2
    exit 1
  fi
fi

echo "==> All CI checks passed!"
