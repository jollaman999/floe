#!/bin/bash
# On the PC with the macOS VM (a dockur/macos container): films the Mac's
# screen with the QEMU monitor's screendump (kvm/cap.py, which draws the
# cursor in as the Mac does), each frame through a FIFO into an encoder
# (kvm/pipeenc.py, 960x540, 25 a second), so no frame is kept on the disk.
#   rec.sh start CONTAINER CAP_PY PIPEENC_PY   starts filming; prints the unix
#                                              time of the first frame
#   rec.sh stop CONTAINER OUT                  stops, and writes OUT/take.mkv
#                                              and OUT/t0.txt
# The encoder runs in the image floe-gif-ffmpeg (ffmpeg and python3), built
# when missing, or the image REC_IMAGE names (one with ffmpeg and python3, on
# a PC without internet), in a container called floe-gif-rec-CONTAINER.
set -euo pipefail
cmd=${1:?usage: rec.sh start CONTAINER CAP_PY PIPEENC_PY | rec.sh stop CONTAINER OUT}
vm=${2:?container}
frames=/storage/floe-gif-frames
host=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/storage"}}{{.Source}}{{end}}{{end}}' "$vm")/floe-gif-frames
enc=floe-gif-rec-$vm
img=${REC_IMAGE:-floe-gif-ffmpeg}
case "$cmd" in
start)
  if [ "$img" = floe-gif-ffmpeg ] && ! docker image inspect floe-gif-ffmpeg >/dev/null 2>&1; then
    d=$(mktemp -d)
    printf 'FROM debian:trixie-slim\nRUN apt-get update && apt-get install -y --no-install-recommends ffmpeg python3 && rm -rf /var/lib/apt/lists/*\n' > "$d/Dockerfile"
    docker build -q -t floe-gif-ffmpeg "$d" >/dev/null
    rm -f -- "$d/Dockerfile"
    rmdir "$d"
  fi
  docker cp "${3:?cap.py}" "$vm":/tmp/floe-gif-cap.py
  docker exec "$vm" sh -c "rm -rf $frames; mkdir -p $frames; chmod 777 $frames; mkfifo -m 666 $frames/fifo"
  docker rm -f "$enc" >/dev/null 2>&1 || true
  docker run -d --rm --name "$enc" -v "$host":/f -v "$(realpath "${4:?pipeenc.py}")":/pipeenc.py:ro "$img" \
    python3 /pipeenc.py /f 960x540 >/dev/null
  docker exec -d "$vm" python3 /tmp/floe-gif-cap.py "$frames" fifo
  for _ in $(seq 40); do docker exec "$vm" test -f "$frames/t0.txt" && break; sleep 0.25; done
  docker exec "$vm" cat "$frames/t0.txt"
  ;;
stop)
  out=${3:?out}
  mkdir -p "$out"
  touch "$host/stop" 2>/dev/null || docker exec "$vm" touch "$frames/stop"
  sleep 1
  # an open with nothing written tells the encoder it is over
  # (opened without O_CREAT: fs.protected_fifos refuses a create-open of another user's FIFO)
  timeout 10 python3 -c "import os, sys; os.close(os.open(sys.argv[1], os.O_WRONLY))" "$host/fifo" \
    || timeout 10 docker exec "$vm" python3 -c "import os, sys; os.close(os.open(sys.argv[1], os.O_WRONLY))" "$frames/fifo" || true
  timeout 120 docker wait "$enc" >/dev/null 2>&1 || docker rm -f "$enc" >/dev/null 2>&1 || true
  cp "$host/t0.txt" "$out/t0.txt"
  cp "$host/take.mkv" "$out/take.mkv"
  docker exec "$vm" rm -rf "$frames"
  echo "take $(du -h "$out/take.mkv" | cut -f1)"
  ;;
esac
