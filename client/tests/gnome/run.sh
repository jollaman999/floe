#!/bin/bash
# Runs the client against a fake server in a throwaway Ubuntu 26.04 GNOME
# container and checks what reached GNOME (cursor position, typed text,
# released modifiers, restore token).
# usage: run.sh IMAGE EXAMPLES_DIR OUT_DIR
#   IMAGE         an Ubuntu 26.04 image with gnome-shell, xdg-desktop-portal-gnome,
#                 pipewire, gstreamer, python3-dbus, python3-gi and GTK 4 typelibs
#   EXAMPLES_DIR  folder with the built `connect` and `fake_server` examples
#   OUT_DIR       where results.txt, logs and screenshots go
# Environment: SCREEN (default 1024x768), SCREEN2 (a second virtual monitor).
set -euo pipefail
IMAGE=${1:?usage: run.sh IMAGE EXAMPLES_DIR OUT_DIR}
BIN=$(realpath "${2:?usage: run.sh IMAGE EXAMPLES_DIR OUT_DIR}")
OUT=$(realpath -m "${3:?usage: run.sh IMAGE EXAMPLES_DIR OUT_DIR}")
HERE=$(cd "$(dirname "$0")" && pwd)
NAME=kvm-client-test-$$
mkdir -p "$OUT"
chmod a+rwx "$OUT"
docker run -d --rm --name "$NAME" --hostname kvmtest --network none --shm-size 1g -u 1000:1000 \
  -e PYTHONDONTWRITEBYTECODE=1 -e SCREEN="${SCREEN:-1024x768}" -e SCREEN2="${SCREEN2:-}" \
  -v "$HERE":/v:ro -v "$BIN/connect":/opt/connect:ro -v "$BIN/fake_server":/opt/fake_server:ro \
  -v "$OUT":/out "$IMAGE" /v/start.sh >/dev/null
trap 'docker stop -t 2 "$NAME" >/dev/null 2>&1 || true' EXIT
for _ in $(seq 60); do docker exec "$NAME" test -s /tmp/bus && break; sleep 0.5; done
docker exec "$NAME" test -s /tmp/bus || { echo "run.sh: the session did not start" >&2; exit 1; }
sleep 8
docker exec -d "$NAME" bash -c '. /v/env.sh; exec python3 /v/desk.py serve > /tmp/desk.log 2>&1'
for _ in $(seq 40); do docker exec "$NAME" test -S /tmp/desk.sock && break; sleep 0.5; done
docker exec "$NAME" test -S /tmp/desk.sock || { docker exec "$NAME" cat /tmp/desk.log >&2; exit 1; }
status=0
docker exec "$NAME" bash -c '. /v/env.sh; python3 /v/scene.py /out' || status=$?
docker exec "$NAME" cat /tmp/shell.log > "$OUT/shell.log" || true
echo "results in $OUT/results.txt"
exit "$status"
