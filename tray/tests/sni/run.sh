#!/bin/bash
# Shows the tray (the `show` example) on a private session bus with a
# stand-in StatusNotifierWatcher, reads it the way a panel does (registered
# item, icon sizes, menu lines) and clicks Quit, which must end the example.
# Needs dbus-run-session, gdbus and python3 with dbus and gi.
# usage: run.sh SHOW_BINARY
set -euo pipefail
BIN=$(realpath "${1:?usage: run.sh SHOW_BINARY}")
HERE=$(cd "$(dirname "$0")" && pwd)
if [ -z "${SNI_TEST_BUS:-}" ]; then
  exec env SNI_TEST_BUS=1 dbus-run-session -- "$0" "$BIN"
fi
LOG=$(mktemp -d)
python3 "$HERE/watcher.py" > "$LOG/watcher.log" 2>&1 &
WATCHER=$!
trap 'kill "$WATCHER" 2>/dev/null || true' EXIT
for _ in $(seq 50); do grep -q "watcher ready" "$LOG/watcher.log" && break; sleep 0.1; done
"$BIN" server 20 > "$LOG/show.log" 2>&1 &
SHOW=$!
sleep 2.5
status=0
python3 "$HERE/probe.py" "Connected · " " Hz" "Client: desk (10.0.0.2)" || status=$?
for _ in $(seq 50); do kill -0 "$SHOW" 2>/dev/null || break; sleep 0.1; done
if kill -0 "$SHOW" 2>/dev/null; then
  echo "run.sh: Quit did not end the example" >&2
  kill "$SHOW"
  status=1
fi
wait "$SHOW" || status=$?
cat "$LOG/show.log"
grep -q "quit requested" "$LOG/show.log" || status=1
rm -f "$LOG/watcher.log" "$LOG/show.log"
rmdir "$LOG"
echo "run.sh: exit $status"
exit "$status"
