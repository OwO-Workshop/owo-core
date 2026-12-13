#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/dev-watch.sh [OPTIONS] [-- <owo-mux args...>]

Hot-reloads ONLY `owo-mux` when files under `crates/owo-mux/src` (or
`crates/owo-mux/Cargo.toml`) change. Never builds, swaps, or restarts
`owod`, `owo-ptyd`, `owo-hw-broker`, `owo-buddyd`, or `owo-speak`.

Options:
  --dev-fast          Build with Cargo `--profile dev-fast` (default; opt-level=2 + incremental)
  --release           Build with Cargo `--release`
  --dev               Build with default unoptimized `dev` profile
  --debug-metrics         Enable `owo-mux` `debug-metrics` feature (default: enabled)
  --no-debug-metrics      Disable `debug-metrics` feature
  --embedded-fun-assets   Enable `owo-mux` `embedded-fun-assets` feature (default: enabled for local Fun dev)
  --no-embedded-fun-assets Build pure Boring base `owo-mux` without embedded Fun assets
  --no-sign           Skip macOS codesigning (default for fast hot reload)
  --sign              Codesign `owo-mux` with ${OWO_DEV_CERT:-OwO Dev}
  --interval <sec>    Poll interval in seconds (default: 1)
  --once              Rebuild and atomically swap `owo-mux` once, then exit (no watch loop)
  --dry-run           Print watched paths, build/swap/launch plan, and exit 0
  -h, --help          Show this help message

Default launch flags (override after `--`):
  --window --buddy-installed --fun
EOF
}

die() {
  echo "Error: $1" >&2
  [ -n "${2:-}" ] && echo "Cause: $2" >&2
  [ -n "${3:-}" ] && echo "Fix: $3" >&2
  exit 1
}

build_profile="dev-fast"
debug_metrics=1
embedded_fun_assets=1
no_sign=1
interval="1"
run_once=0
dry_run=0
mux_args=()

while [ $# -gt 0 ]; do
  case "$1" in
    --dev-fast)
      build_profile="dev-fast"
      shift
      ;;
    --release)
      build_profile="release"
      shift
      ;;
    --dev)
      build_profile="dev"
      shift
      ;;
    --debug-metrics)
      debug_metrics=1
      shift
      ;;
    --no-debug-metrics)
      debug_metrics=0
      shift
      ;;
    --embedded-fun-assets)
      embedded_fun_assets=1
      shift
      ;;
    --no-embedded-fun-assets)
      embedded_fun_assets=0
      shift
      ;;
    --no-sign)
      no_sign=1
      shift
      ;;
    --sign)
      no_sign=0
      shift
      ;;
    --interval)
      [ $# -ge 2 ] || die "--interval requires a numeric value" "missing value after --interval." "pass e.g. --interval 1."
      interval="$2"
      [[ "$interval" =~ ^[0-9]+([.][0-9]+)?$ ]] || die "invalid --interval '$interval'" "interval must be a non-negative number of seconds." "pass e.g. --interval 1 or --interval 0.5."
      shift 2
      ;;
    --once)
      run_once=1
      shift
      ;;
    --dry-run)
      dry_run=1
      shift
      ;;
    --)
      shift
      mux_args=("$@")
      break
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      die "unknown option '$1'" "unsupported CLI argument passed to dev-watch.sh." "pass --help to see supported options, or put owo-mux flags after '--'."
      ;;
  esac
done

if [ "${#mux_args[@]}" -eq 0 ]; then
  mux_args=(--window --buddy-installed --fun)
fi

[ -n "${HOME:-}" ] || die "HOME is unset or empty" "cannot resolve \$HOME/.owo/global/releases." "export HOME before running scripts/dev-watch.sh."
command -v cargo >/dev/null 2>&1 || die "cargo not found" "Rust toolchain is not on PATH." "install Rust and ensure cargo is on PATH."
command -v python3 >/dev/null 2>&1 || die "python3 not found" "python3 is required for mtime hashing and build timing." "ensure python3 is available on PATH."

# Preserve rustup/cargo homes derived from PATH when HOME is overridden (e.g. temp-HOME tests).
cargo_bin_dir="$(cd "$(dirname "$(command -v cargo)")" && pwd)"
inferred_cargo_home="$(dirname "$cargo_bin_dir")"
if [ "$(basename "$inferred_cargo_home")" = ".cargo" ]; then
  inferred_user_home="$(dirname "$inferred_cargo_home")"
  if [ -z "${CARGO_HOME:-}" ] && [ ! -d "$HOME/.cargo" ] && [ -d "$inferred_cargo_home" ]; then
    export CARGO_HOME="$inferred_cargo_home"
  fi
  if [ -z "${RUSTUP_HOME:-}" ] && [ ! -d "$HOME/.rustup" ] && [ -d "$inferred_user_home/.rustup" ]; then
    export RUSTUP_HOME="$inferred_user_home/.rustup"
  fi
fi

dev_cert="${OWO_DEV_CERT-OwO Dev}"
if [ "$no_sign" -eq 0 ]; then
  command -v codesign >/dev/null 2>&1 || die "codesign not found" "macOS codesign tool is missing from PATH." "run on macOS with Xcode Command Line Tools or pass --no-sign."
  [ -n "$dev_cert" ] || die "OWO_DEV_CERT is empty" "cannot codesign binaries with an empty identity." "set OWO_DEV_CERT or pass --no-sign."
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

watch_paths=("crates/owo-mux/src" "crates/owo-mux/Cargo.toml")
[ -d "crates/owo-mux/src" ] || die "crates/owo-mux/src not found" "must run inside owo-core-v2 repository." "invoke scripts/dev-watch.sh from the owo-core-v2 repo."

releases_dir="$HOME/.owo/global/releases"
current_link="$releases_dir/current"
if [ -e "$current_link" ] && [ ! -L "$current_link" ]; then
  die "'$current_link' exists and is not a symlink" "refusing to overwrite a non-symlink release pointer." "move or remove '$current_link' manually, then retry."
fi

cargo_args=(build --locked -p owo-mux --bin owo-mux --message-format=json-render-diagnostics)
if [ "$build_profile" = "release" ]; then
  cargo_args+=(--release)
elif [ "$build_profile" = "dev-fast" ]; then
  cargo_args+=(--profile dev-fast)
fi
feature_list=()
if [ "$debug_metrics" -eq 1 ]; then
  feature_list+=(debug-metrics)
fi
if [ "$embedded_fun_assets" -eq 1 ]; then
  feature_list+=(embedded-fun-assets)
fi
if [ "${#feature_list[@]}" -gt 0 ]; then
  joined_features="$(IFS=,; printf '%s' "${feature_list[*]}")"
  cargo_args+=(--features "$joined_features")
fi

if [ "$dry_run" -eq 1 ]; then
  echo "dev-watch dry-run (owo-mux ONLY):"
  echo "  watch:   ${watch_paths[*]}"
  echo "  build:   cargo ${cargo_args[*]}"
  echo "  swap:    $current_link/owo-mux (atomic single-binary swap; daemons untouched)"
  echo "  launch:  $current_link/owo-mux ${mux_args[*]}"
  echo "  poll:    ${interval}s (sign=$((1 - no_sign)), once=$run_once)"
  exit 0
fi

child_pid=""
stop_child() {
  if [ -n "${child_pid:-}" ] && kill -0 "$child_pid" 2>/dev/null; then
    kill -TERM "$child_pid" 2>/dev/null || true
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      if ! kill -0 "$child_pid" 2>/dev/null; then
        break
      fi
      sleep 0.1
    done
    if kill -0 "$child_pid" 2>/dev/null; then
      kill -KILL "$child_pid" 2>/dev/null || true
    fi
    wait "$child_pid" 2>/dev/null || true
  fi
  child_pid=""
}

cleanup() {
  stop_child
}
trap cleanup INT TERM EXIT

compute_fingerprint() {
  python3 - "$ROOT_DIR" "${watch_paths[@]}" <<'PY'
import hashlib, os, sys

root = sys.argv[1]
paths = sys.argv[2:]
entries = []
for rel in paths:
    full = os.path.join(root, rel)
    if os.path.isfile(full):
        st = os.stat(full)
        entries.append((rel, st.st_mtime_ns, st.st_size))
    elif os.path.isdir(full):
        for dirpath, dirnames, filenames in os.walk(full):
            dirnames.sort()
            for fname in sorted(filenames):
                if not (fname.endswith(".rs") or fname == "Cargo.toml"):
                    continue
                fpath = os.path.join(dirpath, fname)
                try:
                    st = os.stat(fpath)
                except FileNotFoundError:
                    continue
                entries.append((os.path.relpath(fpath, root), st.st_mtime_ns, st.st_size))
h = hashlib.sha256()
for item in sorted(entries):
    h.update(f"{item[0]}:{item[1]}:{item[2]}\n".encode("utf-8"))
print(h.hexdigest())
PY
}

resolve_swap_dir() {
  install -d -m 0700 "$HOME/.owo" "$HOME/.owo/global" "$releases_dir"
  if [ -L "$current_link" ]; then
    local target
    target="$(readlink "$current_link")"
    if [[ "$target" != /* ]]; then
      target="$releases_dir/$target"
    fi
    if [ -d "$target" ]; then
      printf '%s\n' "$target"
      return 0
    fi
  fi
  local fallback_rev="dev-watch-mux"
  local fallback_dir="$releases_dir/$fallback_rev"
  install -d -m 0700 "$fallback_dir"
  local tmp_link_dir
  tmp_link_dir="$(mktemp -d "$releases_dir/.current.XXXXXX")"
  ln -s "$fallback_rev" "$tmp_link_dir/current"
  mv -hf "$tmp_link_dir/current" "$current_link"
  rmdir "$tmp_link_dir"
  printf '%s\n' "$fallback_dir"
}

rebuild_and_swap_mux() {
  local t0 build_output built_bin swap_dir tmp_bin elapsed
  t0="$(python3 -c 'import time; print(time.time())')"
  if ! build_output="$(cargo "${cargo_args[@]}")"; then
    echo "[dev-watch] build failed; keeping existing owo-mux running" >&2
    return 1
  fi
  built_bin="$(
    printf '%s\n' "$build_output" | python3 -c '
import json, os, sys
found = ""
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("reason") != "compiler-artifact":
        continue
    target = msg.get("target", {})
    if target.get("name") == "owo-mux" and "bin" in target.get("kind", []):
        exe = msg.get("executable")
        if exe and os.path.isfile(exe) and os.access(exe, os.X_OK):
            found = exe
print(found)
'
  )"
  if [ -z "$built_bin" ]; then
    echo "[dev-watch] cargo build did not emit an executable owo-mux binary" >&2
    return 1
  fi

  swap_dir="$(resolve_swap_dir)"
  tmp_bin="$swap_dir/.owo-mux.tmp.$$"
  install -m 0700 "$built_bin" "$tmp_bin"
  if [ "$no_sign" -eq 0 ]; then
    if ! codesign --force --sign "$dev_cert" "$tmp_bin" || ! codesign --verify --strict "$tmp_bin"; then
      rm -f "$tmp_bin"
      echo "[dev-watch] codesign failed for owo-mux with '$dev_cert'" >&2
      return 1
    fi
  fi
  mv -f "$tmp_bin" "$swap_dir/owo-mux"

  elapsed="$(python3 -c "import time; print(f'{max(0.0, time.time() - float(\"$t0\")):.2f}s')")"
  echo "[dev-watch] rebuilt & swapped owo-mux ONLY in ${elapsed} -> $current_link/owo-mux (profile=$build_profile, debug_metrics=$debug_metrics)"
  return 0
}

launch_mux() {
  stop_child
  "$current_link/owo-mux" "${mux_args[@]}" &
  child_pid="$!"
  echo "[dev-watch] launched owo-mux PID=${child_pid} (${mux_args[*]})"
}

if ! rebuild_and_swap_mux; then
  if [ "$run_once" -eq 1 ]; then
    exit 1
  fi
fi

if [ "$run_once" -eq 1 ]; then
  exit 0
fi

launch_mux
last_fp="$(compute_fingerprint)"
echo "[dev-watch] watching ${watch_paths[*]} every ${interval}s (Ctrl+C to stop)"

while true; do
  sleep "$interval"
  cur_fp="$(compute_fingerprint)"
  if [ "$cur_fp" != "$last_fp" ]; then
    last_fp="$cur_fp"
    echo "[dev-watch] change detected in crates/owo-mux -> rebuilding owo-mux..."
    if rebuild_and_swap_mux; then
      launch_mux
    fi
  fi
done
