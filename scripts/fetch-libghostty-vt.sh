#!/usr/bin/env bash
# Zone B2 offline staging helper for official libghostty-vt v1.1.0 (aarch64/x86_64 macOS).
# Kept strictly outside Rust crates so Zone B1 crates and `cargo build --locked` stay 100% offline.
set -euo pipefail

VERSION="1.1.0"
ARCHIVE_NAME="ghostty-vt-${VERSION}.xcframework.zip"
ARCHIVE_URL="https://release.files.ghostty.org/libghostty-vt/${VERSION}/${ARCHIVE_NAME}"
ARCHIVE_SHA256="b5f38b438b152a9814ecb17b97b8303e61a56533613034f4486af4395def236a"
LIB_SHA256="b73904a976fb070864d218dded72f265585426824c164e7faa71c90c0873e78f"

DEST_DIR="${OWO_LIBGHOSTTY_VT_DIR:-${OWO_HOME:-$HOME/.owo}/cache/libghostty-vt/${VERSION}}"
CHECK_ONLY=0
FORCE=0

usage() {
  cat <<'EOF'
Usage: scripts/fetch-libghostty-vt.sh [OPTIONS]

Downloads and SHA-256 verifies official libghostty-vt v1.1.0 (macos-arm64_x86_64
static archive + C headers) into a deterministic local cache directory so
`cargo build --locked` and `cargo test --locked` execute 100% offline.

Options:
  --dir <path>  Destination directory
                (default: ${OWO_LIBGHOSTTY_VT_DIR:-${OWO_HOME:-$HOME/.owo}/cache/libghostty-vt/1.1.0})
  --check       Verify staged libghostty-vt.a checksum, VERSION, and headers without downloading
  --force       Re-download and re-extract even if already verified
  -h, --help    Show this help
EOF
}

fail3() {
  echo "Error: $1" >&2
  echo "Cause: $2" >&2
  echo "Fix:   $3" >&2
  exit "${4:-1}"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --dir)
      if [ $# -lt 2 ] || [ -z "$2" ]; then
        fail3 "missing destination path for --dir" "empty or omitted path argument" "pass a non-empty directory path after --dir" 2
      fi
      DEST_DIR="$2"
      shift 2
      ;;
    --check)
      CHECK_ONLY=1
      shift
      ;;
    --force)
      FORCE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      fail3 "unknown argument '$1'" "unrecognized CLI flag" "run 'bash scripts/fetch-libghostty-vt.sh --help'" 2
      ;;
  esac
done

# Strip trailing slashes (preserving root "/") so `[ -L "$DEST_DIR" ]` cannot be bypassed.
while [ "$DEST_DIR" != "/" ] && [ "${DEST_DIR%/}" != "$DEST_DIR" ]; do
  DEST_DIR="${DEST_DIR%/}"
done

if [ -z "$DEST_DIR" ] || [ "$DEST_DIR" = "/" ]; then
  fail3 "invalid destination directory '$DEST_DIR'" "destination must be a dedicated cache subdirectory" "set OWO_LIBGHOSTTY_VT_DIR or --dir to a non-root cache path" 2
fi

if [ -L "$DEST_DIR" ]; then
  fail3 "refusing symlinked destination directory '$DEST_DIR'" "staging into a symlink is blocked for host safety" "pass a real non-symlink directory path" 1
fi

if [ -e "$DEST_DIR" ] && [ ! -d "$DEST_DIR" ]; then
  fail3 "destination '$DEST_DIR' exists and is not a directory" "a regular file or special node occupies the cache path" "remove '$DEST_DIR' or pass a different --dir path" 1
fi

if ! command -v shasum >/dev/null 2>&1; then
  fail3 "'shasum' is required to verify libghostty-vt v${VERSION}" "shasum was not found on PATH" "ensure standard macOS /usr/bin tools are on PATH" 1
fi

sha256_file() {
  shasum -a 256 "$1" | awk '{print $1}'
}

is_staged_valid() {
  [ -f "$DEST_DIR/libghostty-vt.a" ] \
    && [ ! -L "$DEST_DIR/libghostty-vt.a" ] \
    && [ -d "$DEST_DIR/Headers" ] \
    && [ ! -L "$DEST_DIR/Headers" ] \
    && [ -f "$DEST_DIR/Headers/ghostty/vt.h" ] \
    && [ ! -L "$DEST_DIR/Headers/ghostty/vt.h" ] \
    && [ -f "$DEST_DIR/VERSION" ] \
    && [ ! -L "$DEST_DIR/VERSION" ] \
    && [ "$(cat "$DEST_DIR/VERSION")" = "$VERSION" ] \
    && [ "$(sha256_file "$DEST_DIR/libghostty-vt.a")" = "$LIB_SHA256" ]
}

if [ "$CHECK_ONLY" -eq 1 ]; then
  if is_staged_valid; then
    echo "==> Verified staged libghostty-vt v${VERSION} at $DEST_DIR"
    exit 0
  fi
  fail3 \
    "libghostty-vt v${VERSION} is missing or failed integrity check at $DEST_DIR" \
    "archive, headers, VERSION, or SHA-256 did not match pinned release ${VERSION}" \
    "run 'bash scripts/fetch-libghostty-vt.sh'" 1
fi

if [ "$FORCE" -eq 0 ] && is_staged_valid; then
  echo "==> Using verified cached libghostty-vt v${VERSION} at $DEST_DIR"
  exit 0
fi

for tool in curl unzip; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    fail3 "'$tool' is required to stage libghostty-vt v${VERSION}" "'$tool' was not found on PATH" "install '$tool' and re-run 'bash scripts/fetch-libghostty-vt.sh'" 1
  fi
done

umask 077
PARENT_DIR="$(dirname "$DEST_DIR")"
mkdir -p "$PARENT_DIR"
LOCK_DIR="${PARENT_DIR}/.libghostty-vt-stage.lock"
LOCK_ACQUIRED=0
WORK_DIR=""

cleanup() {
  if [ -n "$WORK_DIR" ] && [ -d "$WORK_DIR" ]; then
    rm -rf "$WORK_DIR"
  fi
  if [ "$LOCK_ACQUIRED" -eq 1 ]; then
    rmdir "$LOCK_DIR" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

# Serialize concurrent invocations with an atomic mkdir lock (up to 30s).
LOCK_ATTEMPTS=0
while ! mkdir "$LOCK_DIR" 2>/dev/null; do
  LOCK_ATTEMPTS=$((LOCK_ATTEMPTS + 1))
  if [ "$LOCK_ATTEMPTS" -ge 300 ]; then
    fail3 "timed out waiting for staging lock $LOCK_DIR" "another staging process held the lock for >30s" "check for stuck processes or remove stale lock directory $LOCK_DIR" 1
  fi
  sleep 0.1
done
LOCK_ACQUIRED=1

# Re-check cache after acquiring the lock (a sibling process may have just finished staging).
if [ "$FORCE" -eq 0 ] && is_staged_valid; then
  echo "==> Using verified cached libghostty-vt v${VERSION} at $DEST_DIR"
  exit 0
fi

WORK_DIR="$(mktemp -d "${PARENT_DIR}/.libghostty-vt-stage.XXXXXX")"
ZIP_PATH="${WORK_DIR}/${ARCHIVE_NAME}"
UNPACK_DIR="${WORK_DIR}/unpack"
STAGE_DIR="${WORK_DIR}/stage"
mkdir -p "$UNPACK_DIR" "$STAGE_DIR"

echo "==> Fetching ${ARCHIVE_NAME} (${ARCHIVE_URL})"
curl -fL \
  --proto '=https' \
  --tlsv1.2 \
  --connect-timeout 15 \
  --max-time 300 \
  --retry 3 \
  --retry-delay 2 \
  --silent \
  --show-error \
  "$ARCHIVE_URL" \
  -o "$ZIP_PATH"

ACTUAL_ZIP_SHA="$(sha256_file "$ZIP_PATH")"
if [ "$ACTUAL_ZIP_SHA" != "$ARCHIVE_SHA256" ]; then
  fail3 \
    "SHA-256 mismatch for ${ARCHIVE_NAME}" \
    "expected ${ARCHIVE_SHA256}, got ${ACTUAL_ZIP_SHA}" \
    "retry 'bash scripts/fetch-libghostty-vt.sh --force' on a trusted network" 1
fi

unzip -q "$ZIP_PATH" -d "$UNPACK_DIR"

SLICE_DIR="${UNPACK_DIR}/ghostty-vt.xcframework/macos-arm64_x86_64"
if [ ! -f "${SLICE_DIR}/libghostty-vt.a" ] || [ ! -f "${SLICE_DIR}/Headers/ghostty/vt.h" ]; then
  fail3 \
    "expected macos-arm64_x86_64 slice not found inside ${ARCHIVE_NAME}" \
    "archive layout does not match libghostty-vt v${VERSION}" \
    "verify upstream archive URL and checksum in scripts/fetch-libghostty-vt.sh" 1
fi

ACTUAL_LIB_SHA="$(sha256_file "${SLICE_DIR}/libghostty-vt.a")"
if [ "$ACTUAL_LIB_SHA" != "$LIB_SHA256" ]; then
  fail3 \
    "SHA-256 mismatch for macos-arm64_x86_64/libghostty-vt.a" \
    "expected ${LIB_SHA256}, got ${ACTUAL_LIB_SHA}" \
    "retry 'bash scripts/fetch-libghostty-vt.sh --force'" 1
fi

cp "${SLICE_DIR}/libghostty-vt.a" "${STAGE_DIR}/libghostty-vt.a"
cp -R "${SLICE_DIR}/Headers" "${STAGE_DIR}/Headers"
printf '%s\n' "$VERSION" > "${STAGE_DIR}/VERSION"
printf '%s  libghostty-vt.a\n' "$LIB_SHA256" > "${STAGE_DIR}/SHA256SUMS"

chmod 700 "$STAGE_DIR"
chmod 600 "${STAGE_DIR}/libghostty-vt.a" "${STAGE_DIR}/VERSION" "${STAGE_DIR}/SHA256SUMS"
find "${STAGE_DIR}/Headers" -type d -exec chmod 700 {} +
find "${STAGE_DIR}/Headers" -type f -exec chmod 600 {} +

OLD_BACKUP=""
if [ -d "$DEST_DIR" ]; then
  OLD_BACKUP="${WORK_DIR}/old"
  mv "$DEST_DIR" "$OLD_BACKUP"
fi

if ! mv "$STAGE_DIR" "$DEST_DIR"; then
  if [ -n "$OLD_BACKUP" ] && [ -d "$OLD_BACKUP" ]; then
    mv "$OLD_BACKUP" "$DEST_DIR" 2>/dev/null || true
  fi
  fail3 \
    "failed to move staged libghostty-vt v${VERSION} into $DEST_DIR" \
    "atomic directory swap failed (previous cache restored if present)" \
    "check permissions on $(dirname "$DEST_DIR") and retry" 1
fi

echo "==> Staged libghostty-vt v${VERSION} successfully:"
echo "    Dir:     $DEST_DIR"
echo "    Archive: $DEST_DIR/libghostty-vt.a (sha256=${LIB_SHA256})"
echo "    Headers: $DEST_DIR/Headers/ghostty/vt.h"
