#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/dev-swap.sh [--no-sign] [--no-app-swap] [--release | --dev-fast] [--debug-metrics]

Builds the Cargo workspace with --locked, stages canonical bin/{owo,owod},
libexec/<daemon>, share/owo/components/*.json manifests, and runtime biome/buddy
packs under ${OWO_HOME:-$HOME/.owo}/global/releases/<YYYYMMDDTHHMMSSZ-seq-sha12>/
(with release.json and 0700 permissions), signs via scripts/codesign-owo.sh
(unless --no-sign), swaps OwO Mux.app and OwO Buddy.app into canonical
/Applications/ via `owo activate --swap-app` (unless --no-app-swap or
OWO_APP_LAUNCH=forbid), and atomically swaps releases/current under .activate.lock.

Options:
  --no-sign                 Skip macOS codesigning
  --no-app-swap             Skip swapping OwO Mux.app / OwO Buddy.app into /Applications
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

ORIG_ARGS=("$@")
no_sign=0
no_app_swap=0
build_profile="dev"
debug_metrics=0
while [ $# -gt 0 ]; do
  case "$1" in
    --no-sign)
      no_sign=1
      shift
      ;;
    --no-app-swap)
      no_app_swap=1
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
      die "unknown option '$1'" "unsupported CLI argument passed to dev-swap.sh." "pass --no-sign, --no-app-swap, --release, --dev-fast, --debug-metrics, or --help."
      ;;
  esac
done

[ -n "${OWO_HOME:-}" ] || [ -n "${HOME:-}" ] || die "HOME and OWO_HOME are unset" "cannot resolve OwO data root." "export OWO_HOME or HOME before running scripts/dev-swap.sh."
command -v cargo >/dev/null 2>&1 || die "cargo not found" "Rust toolchain is not on PATH." "install Rust and ensure cargo is on PATH."
command -v python3 >/dev/null 2>&1 || die "python3 not found" "python3 is required to parse cargo build artifacts." "ensure python3 is available on PATH."

OWO_HOME="${OWO_HOME:-$HOME/.owo}"
export OWO_HOME

# Preserve rustup/cargo homes derived from PATH when HOME is overridden (e.g. temp-HOME tests).
cargo_bin_dir="$(cd "$(dirname "$(command -v cargo)")" && pwd)"
inferred_cargo_home="$(dirname "$cargo_bin_dir")"
if [ "$(basename "$inferred_cargo_home")" = ".cargo" ]; then
  inferred_user_home="$(dirname "$inferred_cargo_home")"
  if [ -z "${CARGO_HOME:-}" ] && [ -n "${HOME:-}" ] && [ ! -d "$HOME/.cargo" ] && [ -d "$inferred_cargo_home" ]; then
    export CARGO_HOME="$inferred_cargo_home"
  fi
  if [ -z "${RUSTUP_HOME:-}" ] && [ -n "${HOME:-}" ] && [ ! -d "$HOME/.rustup" ] && [ -d "$inferred_user_home/.rustup" ]; then
    export RUSTUP_HOME="$inferred_user_home/.rustup"
  fi
fi

if [ "$no_sign" -eq 0 ]; then
  command -v codesign >/dev/null 2>&1 || die "codesign not found" "macOS codesign tool is missing from PATH." "run on macOS with Xcode Command Line Tools or pass --no-sign."
fi

SCRIPT_PATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")"
ROOT_DIR="$(cd "$(dirname "$SCRIPT_PATH")/.." && pwd)"
cd "$ROOT_DIR"

releases_dir="$OWO_HOME/global/releases"
current_link="$releases_dir/current"
install -d -m 0700 "$OWO_HOME" "$OWO_HOME/global" "$releases_dir"

# Serialize with `owo activate`, `cutting_edge.py`, `owo update`, and `install-updater.sh`
# via the shared `$OWO_HOME/global/releases/.activate.lock`.
if [ "${OWO_DEV_SWAP_LOCKED:-0}" != "1" ]; then
  exec python3 - "$releases_dir/.activate.lock" "$SCRIPT_PATH" ${ORIG_ARGS[@]+"${ORIG_ARGS[@]}"} <<'PY'
import fcntl
import os
import sys

lock_path = sys.argv[1]
script_path = sys.argv[2]
script_args = sys.argv[3:]
flags = os.O_CREAT | os.O_RDWR
if hasattr(os, "O_NOFOLLOW"):
    flags |= os.O_NOFOLLOW
fd = os.open(lock_path, flags, 0o600)
try:
    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    sys.stderr.write(
        f"Error: another OwO activation or update holds '{lock_path}'\n"
        "Cause: .activate.lock is currently held by another process.\n"
        "Fix: wait for the active update or activation to finish, then retry.\n"
    )
    sys.exit(1)
os.set_inheritable(fd, True)
env = dict(os.environ, OWO_DEV_SWAP_LOCKED="1")
os.execvpe("bash", ["bash", script_path, *script_args], env)
PY
fi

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

git_full_sha="$(git -C "$ROOT_DIR" rev-parse HEAD 2>/dev/null || echo "")"
rev="$(
  python3 - "$releases_dir" "$git_full_sha" <<'PY'
from datetime import datetime, timezone
from pathlib import Path
import re
import sys

releases = Path(sys.argv[1])
sha = re.sub(r"[^0-9a-f]", "", sys.argv[2].lower())[:12]
sha12 = sha.ljust(12, "0") if sha else "0" * 12
ts = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
prefix = f"{ts}-"
max_seq = 0
for entry in releases.iterdir():
    if entry.name.startswith(prefix):
        part = entry.name[len(prefix):].split("-", 1)[0]
        if part.isdigit():
            max_seq = max(max_seq, int(part))
seq = max_seq + 1
while (releases / f"{ts}-{seq:04d}-{sha12}").exists():
    seq += 1
print(f"{ts}-{seq:04d}-{sha12}")
PY
)"

previous_release_id=""
if [ -L "$current_link" ]; then
  previous_release_id="$(basename "$(readlink "$current_link")")"
fi

staging_dir="$(mktemp -d "$releases_dir/.staging.XXXXXX")"
staged_apps_dir="$(mktemp -d "$releases_dir/.staged-apps.XXXXXX")"
tmp_link_dir=""
cleanup() {
  local rc=$?
  if [ -n "${staging_dir:-}" ]; then
    rm -rf "$staging_dir"
  fi
  if [ -n "${staged_apps_dir:-}" ]; then
    rm -rf "$staged_apps_dir"
  fi
  if [ -n "${tmp_link_dir:-}" ]; then
    rm -rf "$tmp_link_dir"
  fi
  return "$rc"
}
trap cleanup EXIT

chmod 0700 "$staging_dir" "$staged_apps_dir"
install -d -m 0700 "$staging_dir/bin" "$staging_dir/libexec" "$staging_dir/share" "$staging_dir/share/owo" "$staging_dir/share/owo/components"

mux_src_bin=""
buddy_src_bin=""
staged_bin_count=0
for bin_path in "${bin_paths[@]}"; do
  bin_name="$(basename "$bin_path")"
  case "$bin_name" in
    owo-mux)
      mux_src_bin="$bin_path"
      continue
      ;;
    owo-buddy-app)
      buddy_src_bin="$bin_path"
      continue
      ;;
    owo-speak|owo-macrosd)
      continue
      ;;
    owo|owod)
      staged_bin="$staging_dir/bin/$bin_name"
      ;;
    *)
      staged_bin="$staging_dir/libexec/$bin_name"
      ;;
  esac
  install -m 0700 "$bin_path" "$staged_bin"
  if [ "$no_sign" -eq 0 ]; then
    if ! bash "$ROOT_DIR/scripts/codesign-owo.sh" -- "$staged_bin"; then
      die "codesign failed for '$bin_name'" "scripts/codesign-owo.sh could not sign '$staged_bin'." "unlock your Apple signing certificate in Keychain, set OWO_CODESIGN_IDENTITY, or pass --no-sign."
    fi
  fi
  staged_bin_count=$((staged_bin_count + 1))
done

[ -n "$mux_src_bin" ] && [ -x "$mux_src_bin" ] || die "missing built binary 'owo-mux'" "workspace build did not emit required app binary 'owo-mux'." "verify Cargo.toml binary targets and retry."
[ -n "$buddy_src_bin" ] && [ -x "$buddy_src_bin" ] || die "missing built binary 'owo-buddy-app'" "workspace build did not emit required app binary 'owo-buddy-app'." "verify Cargo.toml binary targets and retry."

for helper in cutting-edge-worker.sh cutting_edge.py; do
  install -m 0700 "$ROOT_DIR/scripts/$helper" "$staging_dir/libexec/$helper"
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
  python3 - "$ROOT_DIR" "$staging_dir/share/owo/packs/biomes" "$staging_dir/share/owo/buddies" "$OWO_HOME" <<'PY'
import os
import shutil
import sys
import tempfile
from pathlib import Path

root_dir = Path(sys.argv[1])
release_biomes = Path(sys.argv[2])
release_buddies = Path(sys.argv[3])
owo_home = Path(sys.argv[4])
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
    release_buddies.mkdir(parents=True, mode=0o700, exist_ok=True)
    live_buddies = ensure_safe_dir(owo_home, ("buddy", "global", "buddies"))
    for entry in sorted(src_buddies.iterdir()):
        if not entry.is_dir() or entry.is_symlink():
            continue
        if not (entry / "buddy.json").is_file():
            continue
        copy_pack_tree(entry, release_buddies / entry.name)
        copy_pack_tree(entry, live_buddies / entry.name)

print(biome_count)
PY
)"

bundle_version="2.0.0.$(date -u +%s)"
sign_flag="--sign"
if [ "$no_sign" -eq 1 ]; then
  sign_flag="--no-sign"
fi

python3 -B "$ROOT_DIR/scripts/package-owo.py" package --product mux "$sign_flag" --bundle-version "$bundle_version" --binary "$mux_src_bin" --out "$staged_apps_dir"
python3 -B "$ROOT_DIR/scripts/package-owo.py" package --product buddy "$sign_flag" --bundle-version "$bundle_version" --binary "$buddy_src_bin" --out "$staged_apps_dir"

rev_dir="$releases_dir/$rev"
mv "$staging_dir" "$rev_dir"
staging_dir=""

swapped_apps_json="{}"
if [ "$no_app_swap" -eq 0 ] && [ "${OWO_APP_LAUNCH:-}" != "forbid" ]; then
  swap_extra_flags=(--lock-held)
  if [ "$no_sign" -eq 1 ]; then
    swap_extra_flags+=(--no-dr-check)
  fi
  mux_swap_out="$("$rev_dir/bin/owo" activate --swap-app "$staged_apps_dir/OwO Mux.app" --name "OwO Mux.app" --archive-dir "$rev_dir/apps-archive" "${swap_extra_flags[@]}")"
  if ! buddy_swap_out="$("$rev_dir/bin/owo" activate --swap-app "$staged_apps_dir/OwO Buddy.app" --name "OwO Buddy.app" --archive-dir "$rev_dir/apps-archive" "${swap_extra_flags[@]}")"; then
    # Roll back OwO Mux.app before removing failed release directory so apps-archive is never lost.
    if [ -d "$rev_dir/apps-archive/OwO Mux.archive" ]; then
      "$rev_dir/bin/owo" activate --swap-app "$rev_dir/apps-archive/OwO Mux.archive" --name "OwO Mux.app" --no-dr-check --lock-held >/dev/null 2>&1 || true
    fi
    rm -rf "$rev_dir"
    die "failed to swap OwO Buddy.app into canonical Applications" "rolled back OwO Mux.app to previous archive." "inspect codesign DR continuity and retry."
  fi
  swapped_apps_json="$(
    python3 - "$mux_swap_out" "$buddy_swap_out" <<'PY'
import json, sys
out = {}
for raw in sys.argv[1:]:
    parsed = json.loads(raw)
    for item in parsed.get("swapped_apps") or []:
        out[item["bundle_name"]] = item
print(json.dumps(out))
PY
  )"
fi

python3 - "$rev_dir/release.json" "$rev" "$previous_release_id" "$git_full_sha" "$swapped_apps_json" <<'PY'
import json, os, sys, time
from pathlib import Path

dest = Path(sys.argv[1])
rev = sys.argv[2]
prev = sys.argv[3] or None
sha = sys.argv[4]
apps = json.loads(sys.argv[5])
commits = {"core": sha.lower()} if sha else {}
payload = {
    "schema_version": 1,
    "release_id": rev,
    "created_unix_ms": int(time.time() * 1000),
    "source": "dev-swap",
    "previous_release_id": prev,
    "commits": commits,
    "apps": apps,
}
dest.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
os.chmod(dest, 0o600)
PY

tmp_link_dir="$(mktemp -d "$releases_dir/.current.XXXXXX")"
ln -s "$rev" "$tmp_link_dir/current"
mv -hf "$tmp_link_dir/current" "$current_link"
rmdir "$tmp_link_dir"
tmp_link_dir=""

echo "Staged ${staged_bin_count} CLI/daemon binaries (bin/ + libexec/, ${staged_manifests} manifests, ${staged_packs} biome packs, CFBundleVersion=${bundle_version}) into $rev_dir (0700, profile=$build_profile, debug_metrics=$debug_metrics)"
if [ "$no_sign" -eq 0 ]; then
  echo "Codesigned and verified via scripts/codesign-owo.sh"
else
  echo "Skipped codesigning (--no-sign)"
fi
echo "Swapped $current_link -> $rev"
