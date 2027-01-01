#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

WITH_JAVA=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --with-java)
      WITH_JAVA=1
      shift
      ;;
    -h|--help)
      echo "Usage: bash scripts/ci.sh [--with-java]"
      exit 0
      ;;
    *)
      echo "ERROR: unknown option '$1' (expected optional --with-java)" >&2
      exit 2
      ;;
  esac
done

# Hermetic local CI isolation (#380): prevent host env leaks, LaunchAgents/app launches,
# and /Applications/OwO *.app bundle contamination on developer Macs.
# Preserve a staged offline libghostty-vt archive under custom OWO_HOME before unsetting OWO_HOME.
if [ -z "${OWO_LIBGHOSTTY_VT_DIR:-}" ] && [ -n "${OWO_HOME:-}" ] && [ -f "$OWO_HOME/cache/libghostty-vt/1.1.0/libghostty-vt.a" ]; then
  export OWO_LIBGHOSTTY_VT_DIR="$OWO_HOME/cache/libghostty-vt/1.1.0"
fi
unset OWO_HOME OWO_CTL_SOCK OWO_PREFIX OWO_DEV_CERT OWO_CODESIGN_IDENTITY OWO_TEAM_ID OWO_DEVELOPMENT_TEAM APPLE_TEAM_ID HOMEBREW_PREFIX OWO_TEST_BIN_DIR OWO_MACROS_BIN OWOD_BIN OWO_BIN
export OWO_LAUNCHCTL=forbid
export OWO_APP_LAUNCH=forbid
export OWO_APP_BUNDLE_DIRS=""

echo "==> [1/8] cargo test --workspace --locked --all-features (control_parity runs once in Tier 5)"
cargo build --locked --bin owod --bin owo
OWO_REQUIRE_OWOD_CONFORMANCE=1 cargo test --workspace --exclude owo-mux --locked --all-features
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

echo "==> Tier 5 OwO Control audit and replay evidence"
python3 -B scripts/test_companion_inventory.py
python3 -B scripts/check_companions.py --monorepo
if ! git rev-parse --verify --quiet origin/main >/dev/null; then
  git fetch --no-tags origin main:refs/remotes/origin/main
fi
python3 -B scripts/owo_workspace_spec.py debt
python3 -B scripts/owo_workspace_spec.py artifact
python3 -B scripts/owo_workspace_spec.py handoff
python3 -B scripts/test_cutting_edge.py
python3 -B scripts/test_updater_install.py
cargo test --locked --all-features -p owo-mux --test control_parity -- --show-output

echo "==> [2/8] cargo clippy --workspace --locked --all-targets --all-features -- -D warnings"
cargo clippy --workspace --locked --all-targets --all-features -- -D warnings

echo "==> [3/8] Schema, BiomeCatalog codegen & workspace component manifest validation"
python3 scripts/validate-schemas.py
python3 -B scripts/gen_biome_catalog.py --check

echo "==> [4/8] Micro-benchmark smoke gate (buddy_sprites_bench --test & calc_eval_bench)"
cargo test -p owo-mux --locked --all-features --bench buddy_sprites_bench -- --test
cargo test -p owo-calcd --locked --all-features --bench calc_eval_bench -- --test
cargo bench -p owo-calcd --locked --bench calc_eval_bench

echo "==> [5/8] OwO Mux, Buddy, Print & OSRS .app bundle layout & runtime biome pack checks"
cargo build -p owo-mux --locked --bin owo-mux
MUX_BIN_PATH="${CARGO_TARGET_DIR:-$ROOT_DIR/target}/debug/owo-mux"
python3 -B scripts/package-owo.py package --product mux --check --no-sign --binary "$MUX_BIN_PATH"
python3 -B scripts/package-owo.py package --product buddy --check --no-sign
python3 -B scripts/package-owo.py package --product print --check --no-sign
python3 -B scripts/package-owo.py package --product osrs --check --no-sign
python3 -B scripts/package-owo.py package --product macros --check --no-sign
python3 -B scripts/package-owo.py package --product frame --check --no-sign
python3 -B scripts/package-owo.py package --product speak --check --no-sign
if [ "$WITH_JAVA" -eq 1 ]; then
  echo "==> [5/8 +java] RuneLite plugin Java 11 tests, JAR build & OwO OSRS.app --plugin-jar check"
  (
    cd "$ROOT_DIR/apps/owo-osrs/runelite-plugin"
    ./gradlew --no-daemon test jar
  )
  python3 -B scripts/package-owo.py package --product osrs --check --no-sign \
    --plugin-jar "$ROOT_DIR/apps/owo-osrs/runelite-plugin/build/libs/owo-osrs-bridge.jar"
fi
python3 -B scripts/test_owo_packaging.py
python3 -B scripts/test_codesign_owo.py
# #297 / #537 / #589 / #596: embedded-fun-assets must stay deleted and all 11 shipped biome packs (Biome #1 Minimal + 10 pixel biomes) must validate strictly.
for check_file in crates/owo-mux/Cargo.toml scripts/dev-swap.sh scripts/dev-watch.sh scripts/cutting_edge.py; do
  if grep -Fq 'embedded-fun-assets' "$check_file"; then
    echo "ERROR: $check_file must not reference deleted embedded-fun-assets feature (#297)" >&2
    exit 1
  fi
done
SHIPPED_BIOMES=(
  minimal
  ancient-temple
  space
  christmas
  cozy-studio
  deep-ocean
  sakura-shrine
  cyber-arcade
  enchanted-forest
  fourth-of-july
  halloween
)
for biome_id in "${SHIPPED_BIOMES[@]}"; do
  biome_dir="spec/packs/biomes/$biome_id"
  if [ ! -f "$biome_dir/biome.json" ]; then
    echo "ERROR: missing shipped biome pack $biome_dir/biome.json" >&2
    exit 1
  fi
  cargo run -q --locked -p owo-cli -- pack validate "$biome_dir" --strict >/dev/null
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

echo "==> [7/8] Boundary check: zero HTTP/network crates, std::net::, or forbidden shell/socket usage in Zone B1 crates"
for pkg in owod owo-ctl owo-packs owo-buddyd owo-hw-broker owo-stats owo-mux owo-authd owo-ptyd owo-ghostty-vt; do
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
# Zone B1 app boundary: owo-osrsd (Rust) + RuneLite bridge plugin (Java). apps/owo-print remains Zone B2.
OSRS_TREE="$(cargo tree -p owo-osrsd --locked --all-features --prefix none)"
if printf '%s\n' "$OSRS_TREE" | grep -Eq '^(reqwest|hyper|ureq|surf|isahc|awc)\b'; then
  echo "ERROR: Zone B1 app 'owo-osrsd' MUST NOT depend on HTTP/network crates (reqwest/hyper/ureq/surf/isahc/awc)" >&2
  exit 1
fi
if [ ! -d "apps/owo-osrs/src" ]; then
  echo "ERROR: expected source directory apps/owo-osrs/src not found" >&2
  exit 1
fi
if grep -rnE '\bstd::net::' apps/owo-osrs/src; then
  echo "ERROR: Zone B1 app 'owo-osrsd' MUST NOT use std::net:: in apps/owo-osrs/src" >&2
  exit 1
fi
if grep -rnE '\bCommand::new\("(/bin/)?(sh|bash|zsh)"\)' apps/owo-osrs/src; then
  echo "ERROR: Zone B1 app 'owo-osrsd' MUST NOT invoke shells via Command::new in apps/owo-osrs/src" >&2
  exit 1
fi
if [ ! -d "apps/owo-osrs/runelite-plugin/src/main" ]; then
  echo "ERROR: expected source directory apps/owo-osrs/runelite-plugin/src/main not found" >&2
  exit 1
fi
if grep -rnE '\b(java\.net\.(Socket|ServerSocket|DatagramSocket|HttpURLConnection|URLConnection|URL)|java\.nio\.channels\.(SocketChannel|ServerSocketChannel)|java\.net\.http\.HttpClient|Runtime\.getRuntime\(\)\.exec)\b' apps/owo-osrs/runelite-plugin/src/main/; then
  echo "ERROR: apps/owo-osrs/runelite-plugin/src/main MUST NOT open network sockets/HTTP or invoke Runtime.exec" >&2
  exit 1
fi
# Zone B1 app boundary: owo-calcd (strictly offline, zero network/HTTP, zero regex, zero std::net::, zero Command::new).
CALC_TREE="$(cargo tree -p owo-calcd --locked --all-features --prefix none)"
if printf '%s\n' "$CALC_TREE" | grep -Eq '^(reqwest|hyper|ureq|surf|isahc|awc|regex)\b'; then
  echo "ERROR: Zone B1 app 'owo-calcd' MUST NOT depend on HTTP/network crates or regex" >&2
  exit 1
fi
if [ ! -d "apps/owo-calc/src" ]; then
  echo "ERROR: expected source directory apps/owo-calc/src not found" >&2
  exit 1
fi
if grep -rnE '\bstd::net::' apps/owo-calc/src; then
  echo "ERROR: Zone B1 app 'owo-calcd' MUST NOT use std::net:: in apps/owo-calc/src" >&2
  exit 1
fi
if grep -rnE '\bCommand::new\b' apps/owo-calc/src; then
  echo "ERROR: Zone B1 app 'owo-calcd' MUST NOT spawn subprocesses via Command::new in apps/owo-calc/src" >&2
  exit 1
fi

echo "==> [8/8] ADR-0002 check: zero personal/machine paths in tracked files"
# Build regex segments dynamically so this script itself never contains forbidden path literals.
FORBIDDEN_REGEX="(/""Users/|/""Volumes/|/""opt/homebrew)"
GATE8_RC=0
GATE8_MATCHES="$(git ls-files -z -- ':!*.ttf' ':!*.png' ':!*.icns' ':!*.jar' ':!*.stl' | xargs -0 grep -nIE "$FORBIDDEN_REGEX")" || GATE8_RC=$?
if [ -n "$GATE8_MATCHES" ]; then
  printf '%s\n' "$GATE8_MATCHES"
  echo "ERROR: ADR-0002 violation — personal or machine-specific path found in tracked files" >&2
  exit 1
fi
# grep exits 1 (and BSD xargs exits 1 or 123) when no matches are found; any other status fails closed.
if [ "$GATE8_RC" -ne 0 ] && [ "$GATE8_RC" -ne 1 ] && [ "$GATE8_RC" -ne 123 ]; then
  echo "ERROR: ADR-0002 scan failed unexpectedly (exit $GATE8_RC)" >&2
  exit 1
fi

echo "==> All CI checks passed!"
