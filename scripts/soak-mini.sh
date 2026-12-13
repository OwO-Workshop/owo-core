#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

REPORT_OUT="${OWO_SOAK_REPORT_JSON:-}"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --report)
      if [ "$#" -lt 2 ]; then
        echo "soak-mini.sh: --report requires a file path" >&2
        exit 2
      fi
      REPORT_OUT="$2"
      shift 2
      ;;
    -h|--help)
      echo "Usage: scripts/soak-mini.sh [--report <metrics.json>]"
      exit 0
      ;;
    *)
      echo "soak-mini.sh: unknown option '$1'" >&2
      exit 2
      ;;
  esac
done

TMP_SOAK="$(mktemp -d "${TMPDIR:-/tmp}/owo-soak-mini.XXXXXX")"
cleanup() {
  rm -rf "$TMP_SOAK"
}
trap cleanup EXIT

chmod 700 "$TMP_SOAK"
export OWO_HOME="$TMP_SOAK/owo-home"
mkdir -p "$OWO_HOME/global/captures"
chmod 700 "$OWO_HOME" "$OWO_HOME/global" "$OWO_HOME/global/captures"

if [ -z "$REPORT_OUT" ]; then
  REPORT_OUT="$TMP_SOAK/soak-1000-report.json"
fi
export OWO_SOAK_REPORT_JSON="$REPORT_OUT"

echo "==> [soak-mini] host=$(hostname -s) os=$(uname -s) arch=$(uname -m)"
echo "==> [soak-mini 1/3] Running 1,000-cycle mode/pack/shm/WAL soak suite..."
cargo test --locked --test soak_1000 -- --nocapture

echo "==> [soak-mini 2/3] Verifying headless binary surface captures..."
cargo run --locked -p owo-mux --bin owo-mux -- --owo-home "$OWO_HOME" --headless-capture "$TMP_SOAK/mux-smoke.png" >/dev/null
cargo run --locked -p owo-hw-broker --bin owo-hw-broker -- --owo-home "$OWO_HOME" --headless-capture "$TMP_SOAK/hw-smoke.png" >/dev/null

echo "==> [soak-mini 3/3] Soak summary report ($REPORT_OUT):"
cat "$REPORT_OUT"
echo ""
echo "==> [soak-mini] Passed cleanly!"
