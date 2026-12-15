#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/dev-swap.sh [--no-sign] [--release | --dev-fast] [--debug-metrics]

Builds the Cargo workspace with --locked, stages binaries + libexec/ hardlinks,
OwO Mux.app, OwO Buddy.app, fresh share/owo/components/*.json manifests, and
runtime biome/buddy packs under $HOME/.owo/global/releases/<rev>/ (and syncs
runtime packs into $HOME/.owo/packs/biomes/ and $HOME/.owo/buddy/global/buddies/)
with 0700 permissions, signs them with
${OWO_CODESIGN_IDENTITY:-${OWO_DEV_CERT:-Apple Development}} (unless --no-sign
is passed), and atomically swaps $HOME/.owo/global/releases/current.

Options:
  --no-sign                 Skip macOS codesigning
  --release                 Build optimized release binaries (--release)
  --dev-fast                Build incremental opt-level=2 binaries (--profile dev-fast)
  --debug-metrics           Enable owo-ctl/debug-metrics timings & live FPS readout
  -h, --help                Show this help message
EOF
}

die() {
  echo "Error: $1" >&2
  [ -n "${2:-}" ] && echo "Cause: $2" >&2
  [ -n "${3:-}" ] && echo "Fix: $3" >&2
  exit 1
}

no_sign=0
build_profile="dev"
debug_metrics=0
while [ $# -gt 0 ]; do
  case "$1" in
    --no-sign)
      no_sign=1
      shift
      ;;
    --release)
      [ "$build_profile" = "dev-fast" ] && die "--release and --dev-fast cannot be combined" "mutually exclusive Cargo build profiles." "pass either --release or --dev-fast."
      build_profile="release"
      shift
      ;;
    --dev-fast)
      [ "$build_profile" = "release" ] && die "--release and --dev-fast cannot be combined" "mutually exclusive Cargo build profiles." "pass either --release or --dev-fast."
      build_profile="dev-fast"
      shift
      ;;
    --debug-metrics)
      debug_metrics=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      die "unknown option '$1'" "unsupported CLI argument passed to dev-swap.sh." "pass --no-sign, --release, --dev-fast, --debug-metrics, or --help."
      ;;
  esac
done

[ -n "${HOME:-}" ] || die "HOME is unset or empty" "cannot resolve \$HOME/.owo/global/releases." "export HOME before running scripts/dev-swap.sh."
command -v cargo >/dev/null 2>&1 || die "cargo not found" "Rust toolchain is not on PATH." "install Rust and ensure cargo is on PATH."
command -v python3 >/dev/null 2>&1 || die "python3 not found" "python3 is required to parse cargo build artifacts." "ensure python3 is available on PATH."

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

codesign_identity="${OWO_CODESIGN_IDENTITY:-${OWO_DEV_CERT:-Apple Development}}"
if [ "$no_sign" -eq 0 ]; then
  command -v codesign >/dev/null 2>&1 || die "codesign not found" "macOS codesign tool is missing from PATH." "run on macOS with Xcode Command Line Tools or pass --no-sign."
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

releases_dir="$HOME/.owo/global/releases"
current_link="$releases_dir/current"

if [ -e "$current_link" ] && [ ! -L "$current_link" ]; then
  die "'$current_link' exists and is not a symlink" "refusing to overwrite a non-symlink release pointer." "move or remove '$current_link' manually, then retry."
fi

cargo_args=(build --workspace --locked --bins --message-format=json-render-diagnostics)
if [ "$build_profile" = "release" ]; then
  cargo_args+=(--release)
elif [ "$build_profile" = "dev-fast" ]; then
  cargo_args+=(--profile dev-fast)
fi
feature_list=()
if [ "$debug_metrics" -eq 1 ]; then
  feature_list+=(owo-ctl/debug-metrics)
fi
if [ "${#feature_list[@]}" -gt 0 ]; then
  joined_features="$(IFS=,; printf '%s' "${feature_list[*]}")"
  cargo_args+=(--features "$joined_features")
fi

build_output="$(cargo "${cargo_args[@]}")"

parsed_bins="$(
  printf '%s\n' "$build_output" | python3 -c '
import json, os, sys
seen = []
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("reason") != "compiler-artifact":
        continue
    kinds = msg.get("target", {}).get("kind", [])
    exe = msg.get("executable")
    if "bin" in kinds and exe and os.path.isfile(exe) and os.access(exe, os.X_OK):
        if exe not in seen:
            seen.append(exe)
for exe in sorted(seen):
    print(exe)
'
)"

bin_paths=()
while IFS= read -r bin_path; do
  [ -n "$bin_path" ] && bin_paths+=("$bin_path")
done <<< "$parsed_bins"

[ "${#bin_paths[@]}" -gt 0 ] || die "no workspace binaries built" "cargo build produced zero executable binary targets." "check Cargo.toml binary targets and retry."

git_sha="$(git -C "$ROOT_DIR" rev-parse --short HEAD 2>/dev/null || echo "dev")"
timestamp="$(date -u +%Y%m%dT%H%M%SZ)"
base_rev="${git_sha}-${timestamp}"
rev="$base_rev"

install -d -m 0700 "$HOME/.owo" "$HOME/.owo/global" "$releases_dir"

suffix=1
while [ -e "$releases_dir/$rev" ]; do
  rev="${base_rev}-${suffix}"
  suffix=$((suffix + 1))
done

staging_dir="$(mktemp -d "$releases_dir/.staging.XXXXXX")"
tmp_link_dir=""
cleanup() {
  local rc=$?
  if [ -n "${staging_dir:-}" ]; then
    rm -rf "$staging_dir"
  fi
  if [ -n "${tmp_link_dir:-}" ]; then
    rm -rf "$tmp_link_dir"
  fi
  return "$rc"
}
trap cleanup EXIT

chmod 0700 "$staging_dir"
install -d -m 0700 "$staging_dir/libexec" "$staging_dir/share" "$staging_dir/share/owo" "$staging_dir/share/owo/components"

for bin_path in "${bin_paths[@]}"; do
  bin_name="$(basename "$bin_path")"
  staged_bin="$staging_dir/$bin_name"
  install -m 0700 "$bin_path" "$staged_bin"
  if [ "$no_sign" -eq 0 ]; then
    if ! codesign --force --timestamp=none --sign "$codesign_identity" "$staged_bin"; then
      die "codesign failed for '$bin_name'" "signing identity '$codesign_identity' could not sign the binary." "create or unlock '$codesign_identity' in Keychain, set OWO_CODESIGN_IDENTITY or OWO_DEV_CERT, or pass --no-sign."
    fi
    if ! codesign --verify --strict "$staged_bin"; then
      die "codesign verification failed for '$bin_name'" "binary signature failed strict verification." "re-check signing identity '$codesign_identity' and retry."
    fi
  fi
  ln "$staged_bin" "$staging_dir/libexec/$bin_name"
done

for required_bin in owo-mux owo-buddy-app; do
  [ -x "$staging_dir/$required_bin" ] || die "missing built binary '$required_bin'" "workspace build did not emit required app binary '$required_bin'." "verify Cargo.toml binary targets and retry."
done

for helper in cutting-edge-worker.sh cutting_edge.py; do
  install -m 0700 "$ROOT_DIR/scripts/$helper" "$staging_dir/$helper"
done

staged_manifests="$(
  python3 - "$ROOT_DIR" "$staging_dir/share/owo/components" <<'PY'
import json
import re
import shutil
import sys
from pathlib import Path

root_dir = Path(sys.argv[1])
dest_dir = Path(sys.argv[2])
manifests = sorted((root_dir / "crates").glob("*/owo-component.json"))
if not manifests:
    raise SystemExit("no workspace crates/*/owo-component.json manifests found")
seen = set()
for manifest_path in manifests:
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    service_id = data.get("service_id") if isinstance(data, dict) else None
    if not isinstance(service_id, str) or not re.fullmatch(r"[a-z0-9-]+", service_id):
        raise SystemExit(f"invalid service_id in {manifest_path}")
    if service_id in seen:
        raise SystemExit(f"duplicate service_id '{service_id}' in {manifest_path}")
    seen.add(service_id)
    target = dest_dir / f"{service_id}.json"
    shutil.copyfile(manifest_path, target)
    target.chmod(0o600)
print(len(seen))
PY
)"

staged_packs="$(
  python3 - "$ROOT_DIR" "$staging_dir/share/owo/packs/biomes" "${OWO_HOME:-$HOME/.owo}" <<'PY'
import os
import shutil
import sys
import tempfile
from pathlib import Path

root_dir = Path(sys.argv[1])
release_biomes = Path(sys.argv[2])
owo_home = Path(sys.argv[3])
src_biomes = root_dir / "spec" / "packs" / "biomes"
src_buddies = root_dir / "spec" / "buddies"


def ensure_safe_dir(base: Path, parts: tuple[str, ...]) -> Path:
    base_resolved = base.resolve()
    cur = base
    for part in parts:
        cur = cur / part
        if cur.is_symlink() or cur.resolve() != base_resolved / cur.relative_to(base):
            raise SystemExit(f"refusing to traverse symlink pack parent dir: {cur}")
        if cur.exists() and not cur.is_dir():
            raise SystemExit(f"non-directory pack parent: {cur}")
        cur.mkdir(mode=0o700, exist_ok=True)
    return cur


def copy_pack_tree(src: Path, dst: Path) -> None:
    if dst.is_symlink():
        raise SystemExit(f"refusing to overwrite symlink pack dir: {dst}")
    tmp_dir = Path(tempfile.mkdtemp(prefix=f".{dst.name}.tmp.", dir=dst.parent))
    tmp_dir.chmod(0o700)
    backup_dir = None
    try:
        for dirpath, dirnames, filenames in os.walk(src, followlinks=False):
            rel = Path(dirpath).relative_to(src)
            cur_dst = tmp_dir / rel
            cur_dst.mkdir(mode=0o700, exist_ok=True)
            for d in dirnames:
                sub_src = Path(dirpath) / d
                if sub_src.is_symlink():
                    raise SystemExit(f"symlink disallowed in pack source: {sub_src}")
                (cur_dst / d).mkdir(mode=0o700, exist_ok=True)
            for f in filenames:
                fp_src = Path(dirpath) / f
                if fp_src.is_symlink():
                    raise SystemExit(f"symlink disallowed in pack source: {fp_src}")
                fp_dst = cur_dst / f
                shutil.copyfile(fp_src, fp_dst)
                fp_dst.chmod(0o600)
        if dst.exists():
            backup_dir = Path(tempfile.mkdtemp(prefix=f".{dst.name}.old.", dir=dst.parent))
            backup_dir.rmdir()
            os.replace(dst, backup_dir)
        os.replace(tmp_dir, dst)
        tmp_dir = None
        if backup_dir is not None and backup_dir.exists():
            shutil.rmtree(backup_dir, ignore_errors=True)
    except Exception:
        if backup_dir is not None and backup_dir.exists() and not dst.exists():
            try:
                os.replace(backup_dir, dst)
            except OSError:
                pass
        if tmp_dir is not None and tmp_dir.exists():
            shutil.rmtree(tmp_dir, ignore_errors=True)
        raise


biome_count = 0
if src_biomes.is_dir():
    release_biomes.mkdir(parents=True, mode=0o700, exist_ok=True)
    live_biomes = ensure_safe_dir(owo_home, ("packs", "biomes"))
    for entry in sorted(src_biomes.iterdir()):
        if not entry.is_dir() or entry.is_symlink() or entry.name == "starter-temple":
            continue
        if not (entry / "biome.json").is_file():
            continue
        copy_pack_tree(entry, release_biomes / entry.name)
        copy_pack_tree(entry, live_biomes / entry.name)
        biome_count += 1

if src_buddies.is_dir():
    live_buddies = ensure_safe_dir(owo_home, ("buddy", "global", "buddies"))
    for entry in sorted(src_buddies.iterdir()):
        if not entry.is_dir() or entry.is_symlink():
            continue
        if not (entry / "buddy.json").is_file():
            continue
        copy_pack_tree(entry, live_buddies / entry.name)

print(biome_count)
PY
)"

bash "$ROOT_DIR/scripts/package-mux-app.sh" --binary "$staging_dir/owo-mux" --out "$staging_dir"
bash "$ROOT_DIR/scripts/package-buddy-app.sh" --no-sign --binary "$staging_dir/owo-buddy-app" --out "$staging_dir"

if [ "$no_sign" -eq 0 ]; then
  for app_name in "OwO Mux.app" "OwO Buddy.app"; do
    staged_app="$staging_dir/$app_name"
    if ! codesign --force --timestamp=none --sign "$codesign_identity" "$staged_app"; then
      die "codesign failed for '$app_name'" "signing identity '$codesign_identity' could not sign the app bundle." "create or unlock '$codesign_identity' in Keychain, set OWO_CODESIGN_IDENTITY or OWO_DEV_CERT, or pass --no-sign."
    fi
    if ! codesign --verify --deep --strict "$staged_app"; then
      die "codesign verification failed for '$app_name'" "app bundle signature failed strict verification." "re-check signing identity '$codesign_identity' and retry."
    fi
  done
fi

rev_dir="$releases_dir/$rev"
mv "$staging_dir" "$rev_dir"
staging_dir=""

tmp_link_dir="$(mktemp -d "$releases_dir/.current.XXXXXX")"
ln -s "$rev" "$tmp_link_dir/current"
mv -hf "$tmp_link_dir/current" "$current_link"
rmdir "$tmp_link_dir"
tmp_link_dir=""

echo "Staged ${#bin_paths[@]} binaries (+ libexec/, OwO Mux.app, OwO Buddy.app, ${staged_manifests} manifests, ${staged_packs} biome packs) into $rev_dir (0700, profile=$build_profile, debug_metrics=$debug_metrics)"
if [ "$no_sign" -eq 0 ]; then
  echo "Codesigned and verified with '$codesign_identity'"
else
  echo "Skipped codesigning (--no-sign)"
fi
echo "Swapped $current_link -> $rev"
