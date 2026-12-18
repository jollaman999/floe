#!/bin/bash
# Records the README demo GIF in a throwaway Ubuntu 26.04 GNOME container.
# usage: record.sh FLOE FAKE_SERVER GIF
#   FLOE         the floe binary for Linux x86_64 (glibc <= 2.43)
#   FAKE_SERVER  client/examples/fake_server built for the same target
#   GIF          where to write the GIF
# The raw take, the marks, the client log and frames to check go to OUT_DIR
# (default: a new folder from mktemp, printed at the end).
# DEMO_LANG (en, ko, ja or zh-CN; default en) is the language of the desktop and
# the captions. Each run has a container and OUT_DIR of its own, so takes in
# several languages can run at once.
# Environment: SCREEN (default 1280x720; layout.py matches it), GIF_WIDTH,
# GIF_FPS, GIF_COLORS, GIF_STATS, GIF_DITHER (post.py), REBUILD=1 to rebuild
# the image (it is also built when the Dockerfile changed: the tag is the
# Dockerfile's hash).
set -euo pipefail
BIN=$(realpath "${1:?usage: record.sh FLOE FAKE_SERVER GIF}")
FAKE=$(realpath "${2:?usage: record.sh FLOE FAKE_SERVER GIF}")
GIF=$(realpath -m "${3:?usage: record.sh FLOE FAKE_SERVER GIF}")
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=$(realpath -m "${OUT_DIR:-$(mktemp -d -t floe-demo-gif.XXXXXX)}")
IMAGE=floe-u2604-gif:$(sha256sum "$HERE/Dockerfile" | cut -c1-12)
NAME=floe-u2604-gif-$$
ASSETS=$(realpath "$HERE/../../assets")
DEMO_LANG=${DEMO_LANG:-en}
case "$DEMO_LANG" in en|ko|ja|zh-CN) ;; *) echo "record.sh: DEMO_LANG must be en, ko, ja or zh-CN" >&2; exit 2 ;; esac
mkdir -p "$OUT"
# The session runs as uid 1000 (the image's user) and writes here.
chmod a+rwx "$OUT"
if [ -n "${REBUILD:-}" ] || ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
  docker build -t "$IMAGE" "$HERE"
fi
docker run -d --rm --name "$NAME" --hostname demo --network none --shm-size 1g -u 1000:1000 \
  -e PYTHONDONTWRITEBYTECODE=1 -e SCREEN="${SCREEN:-1280x720}" -e DEMO_LANG="$DEMO_LANG" \
  -v "$HERE":/v:ro -v "$BIN":/opt/floe:ro -v "$FAKE":/opt/fake_server:ro -v "$ASSETS":/assets:ro -v "$OUT":/out "$IMAGE" /v/start.sh >/dev/null
trap 'docker stop -t 2 "$NAME" >/dev/null 2>&1 || true' EXIT
for _ in $(seq 60); do docker exec "$NAME" test -s /tmp/bus && break; sleep 0.5; done
docker exec "$NAME" test -s /tmp/bus || { echo "record.sh: the session did not start" >&2; exit 1; }
# GNOME Shell loads its extensions and the dock after the socket is up.
sleep 8
docker exec -d "$NAME" bash -c '. /v/env.sh; exec python3 /v/desk.py serve > /tmp/desk.log 2>&1'
for _ in $(seq 40); do docker exec "$NAME" test -S /tmp/desk.sock && break; sleep 0.5; done
docker exec "$NAME" test -S /tmp/desk.sock || { docker exec "$NAME" cat /tmp/desk.log >&2; exit 1; }

pass=()
for v in GIF_WIDTH GIF_FPS GIF_COLORS GIF_STATS GIF_DITHER; do
  [ -n "${!v:-}" ] && pass+=(-e "$v")
done
docker exec "$NAME" /v/setup.sh
status=0
docker exec "${pass[@]}" "$NAME" bash -c '. /v/env.sh; python3 /v/scene.py /out' || status=$?
docker exec "$NAME" cat /tmp/client.err > "$OUT/client.log"; docker exec "$NAME" cat /tmp/fs.log > "$OUT/server.log"
docker exec "$NAME" /v/reset.sh
[ "$status" = 0 ] || { echo "record.sh: scene failed, see $OUT/marks.txt" >&2; exit "$status"; }
docker exec "${pass[@]}" "$NAME" python3 /v/post.py /out /out/demo.gif /out/frames
mkdir -p "$(dirname "$GIF")"
cp "$OUT/demo.gif" "$GIF"
echo "wrote $GIF; take, marks, client log and frames to check in $OUT"
