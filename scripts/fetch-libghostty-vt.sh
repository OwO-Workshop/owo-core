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
  --check       Verify staged libghostty-vt.a checksum and headers without downloading
  --force       Re-download and re-extract even if already verified
  -h, --help    Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --dir)
      if [ $# -lt 2 ]; then
        echo "ERROR: --dir requires a path argument" >&2
        exit 2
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
      echo "ERROR: unknown argument '$1' (run with --help)" >&2
      exit 2
      ;;
  esac
done

sha256_file() {
  shasum -a 256 "$1" | awk '{print $1}'
}

is_staged_valid() {
  [ -f "$DEST_DIR/libghostty-vt.a" ] \
    && [ ! -L "$DEST_DIR/libghostty-vt.a" ] \
    && [ -f "$DEST_DIR/Headers/ghostty/vt.h" ] \
    && [ "$(sha256_file "$DEST_DIR/libghostty-vt.a")" = "$LIB_SHA256" ]
}

if [ -L "$DEST_DIR" ]; then
  echo "ERROR: refusing symlinked destination directory '$DEST_DIR'" >&2
  exit 1
fi

if [ "$CHECK_ONLY" -eq 1 ]; then
  if is_staged_valid; then
    echo "==> Verified staged libghostty-vt v${VERSION} at $DEST_DIR"
    exit 0
  fi
  echo "ERROR: libghostty-vt v${VERSION} is missing or failed SHA-256 check at $DEST_DIR" >&2
  echo "Fix:   bash scripts/fetch-libghostty-vt.sh" >&2
  exit 1
fi

if [ "$FORCE" -eq 0 ] && is_staged_valid; then
  echo "==> Using verified cached libghostty-vt v${VERSION} at $DEST_DIR"
  exit 0
fi

for tool in curl unzip shasum; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "ERROR: '$tool' is required to stage libghostty-vt v${VERSION}" >&2
    exit 1
  fi
done

umask 077
PARENT_DIR="$(dirname "$DEST_DIR")"
mkdir -p "$PARENT_DIR"
WORK_DIR="$(mktemp -d "${PARENT_DIR}/.libghostty-vt-stage.XXXXXX")"

cleanup() {
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

ZIP_PATH="${WORK_DIR}/${ARCHIVE_NAME}"
UNPACK_DIR="${WORK_DIR}/unpack"
STAGE_DIR="${WORK_DIR}/stage"
mkdir -p "$UNPACK_DIR" "$STAGE_DIR"

echo "==> Fetching ${ARCHIVE_NAME} (${ARCHIVE_URL})"
curl -fL --retry 3 --retry-delay 2 --silent --show-error "$ARCHIVE_URL" -o "$ZIP_PATH"

ACTUAL_ZIP_SHA="$(sha256_file "$ZIP_PATH")"
if [ "$ACTUAL_ZIP_SHA" != "$ARCHIVE_SHA256" ]; then
  echo "ERROR: SHA-256 mismatch for ${ARCHIVE_NAME}" >&2
  echo "  expected: ${ARCHIVE_SHA256}" >&2
  echo "  actual:   ${ACTUAL_ZIP_SHA}" >&2
  exit 1
fi

unzip -q "$ZIP_PATH" -d "$UNPACK_DIR"

SLICE_DIR="${UNPACK_DIR}/ghostty-vt.xcframework/macos-arm64_x86_64"
if [ ! -f "${SLICE_DIR}/libghostty-vt.a" ] || [ ! -f "${SLICE_DIR}/Headers/ghostty/vt.h" ]; then
  echo "ERROR: expected macos-arm64_x86_64 slice not found inside ${ARCHIVE_NAME}" >&2
  exit 1
fi

ACTUAL_LIB_SHA="$(sha256_file "${SLICE_DIR}/libghostty-vt.a")"
if [ "$ACTUAL_LIB_SHA" != "$LIB_SHA256" ]; then
  echo "ERROR: SHA-256 mismatch for macos-arm64_x86_64/libghostty-vt.a" >&2
  echo "  expected: ${LIB_SHA256}" >&2
  echo "  actual:   ${ACTUAL_LIB_SHA}" >&2
  exit 1
fi

cp "${SLICE_DIR}/libghostty-vt.a" "${STAGE_DIR}/libghostty-vt.a"
cp -R "${SLICE_DIR}/Headers" "${STAGE_DIR}/Headers"
printf '%s\n' "$VERSION" > "${STAGE_DIR}/VERSION"
printf '%s  libghostty-vt.a\n' "$LIB_SHA256" > "${STAGE_DIR}/SHA256SUMS"

chmod 700 "$STAGE_DIR"
chmod 600 "${STAGE_DIR}/libghostty-vt.a" "${STAGE_DIR}/VERSION" "${STAGE_DIR}/SHA256SUMS"
find "${STAGE_DIR}/Headers" -type d -exec chmod 700 {} +
find "${STAGE_DIR}/Headers" -type f -exec chmod 600 {} +

if [ -d "$DEST_DIR" ]; then
  OLD_BACKUP="${WORK_DIR}/old"
  mv "$DEST_DIR" "$OLD_BACKUP"
fi
mv "$STAGE_DIR" "$DEST_DIR"

echo "==> Staged libghostty-vt v${VERSION} successfully:"
echo "    Dir:     $DEST_DIR"
echo "    Archive: $DEST_DIR/libghostty-vt.a (sha256=${LIB_SHA256})"
echo "    Headers: $DEST_DIR/Headers/ghostty/vt.h"
