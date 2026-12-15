#!/usr/bin/env bash
# Runs a command and fails if it changed the developer's live OwO launchd state (#309):
# any ~/Library/LaunchAgents/dev.owo.* mtime/ctime, or the state, pid or path that
# `launchctl print` reports for those labels. Read-only.
# Usage: scripts/launchd-snapshot.sh <command...>
# OWO_SNAPSHOT_SKIP_LAUNCHCTL=1 compares the plist times only.
set -euo pipefail

if [ "$#" -eq 0 ]; then
  echo "usage: $0 <command...>" >&2
  exit 2
fi

AGENTS_DIR="$HOME/Library/LaunchAgents"

snapshot() {
  local plist label
  for plist in "$AGENTS_DIR"/dev.owo.*.plist; do
    [ -e "$plist" ] || continue
    stat -f '%N mtime=%m ctime=%c' "$plist"
    if [ "${OWO_SNAPSHOT_SKIP_LAUNCHCTL:-0}" != "1" ] && [ -x /bin/launchctl ]; then
      label="$(basename "$plist" .plist)"
      { /bin/launchctl print "gui/$(id -u)/$label" 2>&1 || true; } |
        grep -E '^[[:space:]]*(state|pid|path) = ' | sed "s|^[[:space:]]*|$label |" || true
    fi
  done
}

BEFORE="$(snapshot)"
set +e
"$@"
RC=$?
set -e
AFTER="$(snapshot)"

if [ "$BEFORE" != "$AFTER" ]; then
  echo "ERROR: '$*' changed live OwO launchd state:" >&2
  diff <(printf '%s\n' "$BEFORE") <(printf '%s\n' "$AFTER") >&2 || true
  exit 1
fi
echo "==> launchd snapshot unchanged ($(printf '%s\n' "$BEFORE" | grep -c . || true) lines)"
exit "$RC"
