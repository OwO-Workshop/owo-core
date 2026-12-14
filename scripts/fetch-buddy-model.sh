#!/usr/bin/env bash
# Zone B2 one-time model fetch helper for `owo-buddyd` LocalLlmBrain (Metal GGUF).
# Kept strictly outside Rust crates so Zone B1 (`owo-buddyd`) retains zero network code.
set -euo pipefail

MODEL_VARIANT="default"
MODELS_DIR="${OWO_HOME:-$HOME/.owo}/buddy/models"

usage() {
  cat <<'EOF'
Usage: scripts/fetch-buddy-model.sh [OPTIONS]

Downloads a quantized Qwen2.5 GGUF model + tokenizer.json into ~/.owo/buddy/models/
with hardened 0700/0600 permissions, atomic temp-file swap, and GGUF/JSON verification.

Options:
  --tiny        Download Qwen2.5-0.5B-Instruct-Q4_K_M.gguf (~400 MB) instead of default 1.5B (~986 MB)
  --dir <path>  Destination directory (default: ${OWO_HOME:-$HOME/.owo}/buddy/models)
  -h, --help    Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --tiny)
      MODEL_VARIANT="tiny"
      shift
      ;;
    --dir)
      if [ $# -lt 2 ]; then
        echo "ERROR: --dir requires a path argument" >&2
        exit 2
      fi
      MODELS_DIR="$2"
      shift 2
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

if [ "$MODEL_VARIANT" = "tiny" ]; then
  GGUF_FILENAME="Qwen2.5-0.5B-Instruct-Q4_K_M.gguf"
  GGUF_URL="https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF/resolve/main/qwen2.5-0.5b-instruct-q4_k_m.gguf"
  TOK_URL="https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct/resolve/main/tokenizer.json"
else
  GGUF_FILENAME="Qwen2.5-1.5B-Instruct-Q4_K_M.gguf"
  GGUF_URL="https://huggingface.co/Qwen/Qwen2.5-1.5B-Instruct-GGUF/resolve/main/qwen2.5-1.5b-instruct-q4_k_m.gguf"
  TOK_URL="https://huggingface.co/Qwen/Qwen2.5-1.5B-Instruct/resolve/main/tokenizer.json"
fi

if ! command -v curl >/dev/null 2>&1; then
  echo "ERROR: curl is required to download model weights" >&2
  exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo "ERROR: python3 is required to validate tokenizer.json" >&2
  exit 1
fi

if [ -L "$MODELS_DIR" ]; then
  echo "ERROR: refusing symlinked models directory '$MODELS_DIR'" >&2
  exit 1
fi

umask 077
mkdir -p "$MODELS_DIR"
chmod 700 "$MODELS_DIR"

GGUF_DEST="$MODELS_DIR/$GGUF_FILENAME"
TOK_DEST="$MODELS_DIR/tokenizer.json"
GGUF_TMP="$MODELS_DIR/.${GGUF_FILENAME}.tmp.$$"
TOK_TMP="$MODELS_DIR/.tokenizer.json.tmp.$$"

cleanup() {
  rm -f "$GGUF_TMP" "$TOK_TMP"
}
trap cleanup EXIT

echo "==> Fetching $GGUF_FILENAME into $MODELS_DIR"
curl -fL --retry 3 --retry-delay 2 --progress-bar "$GGUF_URL" -o "$GGUF_TMP"

if [ ! -s "$GGUF_TMP" ]; then
  echo "ERROR: downloaded GGUF file is empty" >&2
  exit 1
fi

MAGIC_HEX="$(od -An -tx1 -N4 "$GGUF_TMP" | tr -d ' \n' | tr '[:upper:]' '[:lower:]')"
if [ "$MAGIC_HEX" != "47475546" ]; then
  echo "ERROR: invalid GGUF magic bytes (got '$MAGIC_HEX', expected '47475546' / GGUF)" >&2
  exit 1
fi

echo "==> Fetching tokenizer.json"
curl -fL --retry 3 --retry-delay 2 --progress-bar "$TOK_URL" -o "$TOK_TMP"

if [ ! -s "$TOK_TMP" ]; then
  echo "ERROR: downloaded tokenizer.json is empty" >&2
  exit 1
fi

python3 -c 'import json, sys; json.load(open(sys.argv[1], "r", encoding="utf-8"))' "$TOK_TMP"

chmod 600 "$GGUF_TMP" "$TOK_TMP"
mv -f "$TOK_TMP" "$TOK_DEST"
mv -f "$GGUF_TMP" "$GGUF_DEST"

GGUF_SIZE="$(ls -lh "$GGUF_DEST" | awk '{print $5}')"
TOK_SIZE="$(ls -lh "$TOK_DEST" | awk '{print $5}')"

echo ""
echo "==> Installed local Buddy model successfully:"
echo "    GGUF:      $GGUF_DEST ($GGUF_SIZE, magic=GGUF)"
echo "    Tokenizer: $TOK_DEST ($TOK_SIZE, valid JSON)"
echo ""
echo "Next step:"
echo "    owo buddy set-brain local_llm   # or switch Brain -> Local LLM in OwO Mux Settings"
echo "    (owo-buddyd watches ~/.owo/buddy/models/ and hot-reloads automatically)"
