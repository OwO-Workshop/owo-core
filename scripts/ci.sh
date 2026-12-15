#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

<<<<<<< HEAD
echo "==> [1/8] cargo test --workspace --locked --all-features (control_parity runs once in Tier 5)"
cargo test --workspace --exclude owo-mux --locked --all-features
MUX_TESTS=()
while IFS= read -r test_name; do
  [ -n "$test_name" ] && MUX_TESTS+=(--test "$test_name")
done < <(
  cargo metadata --no-deps --format-version 1 | python3 -c '
import json, sys
meta = json.load(sys.stdin)
for pkg in meta["packages"]:
    if pkg["name"] == "owo-mux":
        for target in pkg["targets"]:
            if "test" in target["kind"] and target["name"] != "control_parity":
                print(target["name"])
'
)
if [ "${#MUX_TESTS[@]}" -eq 0 ]; then
  echo "ERROR: failed to discover owo-mux integration test targets" >&2
  exit 1
fi
cargo test -p owo-mux --locked --all-features --lib --bins "${MUX_TESTS[@]}"
cargo test -p owo-mux --locked --all-features --doc
=======
echo "==> [1/8] cargo test --workspace --locked --all-features (launchd state must not change)"
bash scripts/launchd-snapshot.sh cargo test --workspace --locked --all-features
>>>>>>> 8573f4c (wip: sandbox crate, manifests, snapshot script)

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
cargo test -p owo-mux --locked --all-features --bench buddy_sprites_bench -- --test

echo "==> [5/8] OwO Mux & OwO Buddy .app bundle layout & embedded-biomes checks"
bash scripts/package-mux-app.sh --check
bash scripts/package-buddy-app.sh --check
# Until #297 ships runtime biome packs, release/install build scripts must keep
# owo-mux/embedded-fun-assets enabled by default so installed OwO Mux ships all 10 biomes (#316).
if ! grep -Eq '^embedded_fun_assets=1$' scripts/dev-swap.sh; then
  echo "ERROR: scripts/dev-swap.sh must default embedded_fun_assets=1 until #297 ships biome packs (#316)" >&2
  exit 1
fi
for build_script in scripts/dev-swap.sh scripts/cutting_edge.py; do
  if ! grep -Fq 'owo-mux/embedded-fun-assets' "$build_script"; then
    echo "ERROR: $build_script must enable owo-mux/embedded-fun-assets until #297 ships biome packs (#316)" >&2
    exit 1
  fi
done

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
