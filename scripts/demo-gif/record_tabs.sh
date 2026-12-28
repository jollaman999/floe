#!/bin/bash
# Records the GIFs of the settings window's tabs, settings-TAB-VERSION
# [.LANG][-dark].gif: a real `floe settings` in the Windows VM of kvm/vm.md,
# next to a server that an Ubuntu container is connected to. kvm/tabs.py has
# the films; this script runs them. Run it on the PC that hosts the VM.
# usage: record_tabs.sh FLOE_EXE INPUT_EXE FLOE_LINUX OUT_DIR [LANG:THEME ...]
#   FLOE_EXE    floe.exe (x86_64-pc-windows-gnu), or - when it is in the VM's
#               shared folder already
#   INPUT_EXE   demo_input.exe (server's example, x86_64-pc-windows-gnu), likewise
#   FLOE_LINUX  the floe binary for Linux x86_64 (glibc <= 2.43), for the client
#   OUT_DIR     where the GIFs go, six for each LANG:THEME
#   LANG:THEME  the takes: en, ko, ja or zh-CN, and light or dark, such as
#               ko:dark (default: all eight)
# Environment:
#   KVM_CONTAINER  the VM's container name (default floe-kvm-win)
#   KVM_SHARED     the VM's shared folder (default ~/floe-kvm/shared)
#   KVM_HOST       the address the client connects to (default: the VM container's)
#   KVM_PORT       the server's port (default 24900)
#   KVM_NETWORK    the Docker network for the client's container (default: Docker's default)
#   UBUNTU_IMAGE   the Ubuntu image to use (default: built from ./Dockerfile when missing)
#   MIN_FREE_GB    the space a take needs free in the shared folder, in GB (default 30)
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
USAGE="usage: record_tabs.sh FLOE_EXE INPUT_EXE FLOE_LINUX OUT_DIR [LANG:THEME ...]"
EXE=${1:?$USAGE}
INPUT=${2:?$USAGE}
BIN=$(realpath "${3:?$USAGE}")
OUT=$(realpath -m "${4:?$USAGE}")
shift 4
TAKES=("$@")
[ $# -gt 0 ] || TAKES=({en,ko,ja,zh-CN}:{light,dark})
for t in "${TAKES[@]}"; do
  case "$t" in en:light|en:dark|ko:light|ko:dark|ja:light|ja:dark|zh-CN:light|zh-CN:dark) ;;
    *) echo "record_tabs.sh: no such take: $t" >&2; exit 2 ;; esac
done
VM=${KVM_CONTAINER:-floe-kvm-win}
SHARED=${KVM_SHARED:-$HOME/floe-kvm/shared}
PORT=${KVM_PORT:-24900}
IMAGE=${UBUNTU_IMAGE:-floe-u2604-gif:$(sha256sum "$HERE/Dockerfile" | cut -c1-12)}
SECRET=abcde-fghjk-mnpqr-stuvw-xyz23-45678          # tabs.py's
NAME=floe-u2604-tabs-$$
FRAMES=tabs-frames                                  # in the shared folder
NET=()
[ -z "${KVM_NETWORK:-}" ] || NET=(--network "$KVM_NETWORK")
export PYTHONDONTWRITEBYTECODE=1

fail() { echo "record_tabs.sh: $*" >&2; exit 1; }
clear_frames() { # as root, whose files they are
  docker exec "$VM" sh -c 'rm -f /shared/tabs-frames/*.ppm /shared/tabs-frames/*.txt /shared/tabs-frames/stop'
}
cleanup() {
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  # ends a cap.py that still runs, before its frames go
  if [ -d "$SHARED/$FRAMES" ]; then touch "$SHARED/$FRAMES/stop" || true; sleep 1; fi
  clear_frames 2>/dev/null || true
  rmdir "${SHARED:?}/${FRAMES:?}" 2>/dev/null || true
}
trap cleanup EXIT

# Runs the PowerShell on stdin in the guest, through its agent's queue, and
# prints what it wrote.
win() { # NAME SECONDS
  rm -f "${SHARED:?}/${1:?}.out" "${SHARED:?}/agent.err"
  # shellcheck disable=SC2016
  { echo '$demoOut = & {'
    cat
    echo '} 2>&1 | Out-String -Width 300'
    echo "Invoke-WebRequest -UseBasicParsing -Method Put -Uri http://host.lan:8077/put/$1.out -Body ([Text.Encoding]::UTF8.GetBytes(\"\$demoOut\")) | Out-Null"
  } > "$SHARED/q/$1.tmp"
  mv "$SHARED/q/$1.tmp" "$SHARED/q/50-$1.ps1"
  for _ in $(seq $(($2 * 2))); do
    if [ -f "$SHARED/$1.out" ]; then sleep 0.2; cat "$SHARED/$1.out"; return 0; fi
    if [ -f "$SHARED/agent.err" ]; then sleep 0.2; cat "$SHARED/agent.err" >&2; return 1; fi
    sleep 0.5
  done
  rm -f "${SHARED:?}/q/50-${1:?}.ps1"
  echo "record_tabs.sh: the guest did not finish $1 in $2 s" >&2
  return 1
}

mkdir -p "$OUT" "$SHARED/q" "$SHARED/$FRAMES"
free=$(df -BG --output=avail "$SHARED" | tail -n 1 | tr -dc 0-9)
[ "$free" -ge "${MIN_FREE_GB:-30}" ] || fail "only ${free}G free at $SHARED"

# 0. the VM's helpers: the queue server and the screen recorder, and the exes
for f in srv.py agent.ps1 cap.py; do cat "$HERE/kvm/$f" > "$SHARED/$f"; done
[ "$EXE" = - ] || cat "$EXE" > "$SHARED/floe.exe"
[ "$INPUT" = - ] || cat "$INPUT" > "$SHARED/demo_input.exe"
for f in floe.exe demo_input.exe opengl32.dll libgallium_wgl.dll; do
  [ -f "$SHARED/$f" ] || fail "$f is not in $SHARED (kvm/vm.md)"
done
docker exec "$VM" bash -c 'pkill -f [s]rv.py; true'
docker exec -d "$VM" python3 /shared/srv.py 8077

# 1. the server, and the Floe input helper from the same floe.exe: the Program
# tab shows it "On and running"
python3 "$HERE/kvm/tabs.py" prep "${TAKES[0]%:*}" "${TAKES[0]#*:}" "$PORT" | win prep 150 || fail "the guest did not get ready"
helper=$(python3 "$HERE/kvm/tabs.py" helper | win helper 90) || fail "the input helper was not installed (does the guest ask for approval? kvm/vm.md)"
[[ $helper == *"helper installed"* ]] || fail "the input helper was not installed: $helper"

# 2. the client, "ubuntu", allowed in GNOME's dialog
docker image inspect "$IMAGE" >/dev/null 2>&1 || docker build -t "$IMAGE" "$HERE"
HOST=${KVM_HOST:-$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$VM")}
docker run -d --name "$NAME" --hostname ubuntu "${NET[@]}" --shm-size 1g -u 1000:1000 \
  -e PYTHONDONTWRITEBYTECODE=1 -e SCREEN=1920x1080 -v "$HERE":/v:ro -v "$BIN":/opt/floe:ro "$IMAGE" /v/start.sh >/dev/null
for _ in $(seq 120); do docker exec "$NAME" test -s /tmp/bus && break; sleep 0.5; done
docker exec "$NAME" test -s /tmp/bus || fail "the Ubuntu session did not start"
docker exec "$NAME" timeout 5 bash -c "</dev/tcp/$HOST/$PORT" || fail "$HOST:$PORT is not reachable from a container"
sleep 8
docker exec -d "$NAME" bash -c '. /v/env.sh; exec python3 /v/desk.py serve > /tmp/desk.log 2>&1'
for _ in $(seq 40); do docker exec "$NAME" test -S /tmp/desk.sock && break; sleep 0.5; done
printf '%s\n' "$SECRET" | docker exec -i "$NAME" /v/kvm/setup_kvm.sh "$HOST:$PORT" ubuntu
docker exec "$NAME" bash -c '. /v/env.sh; exec python3 /v/kvm/allow.py' || fail "the client was not allowed in"

# 3. the takes: one play of the six films each, cut into the six GIFs
for t in "${TAKES[@]}"; do
  lang=${t%:*} theme=${t#*:}
  echo "$lang $theme"
  clear_frames
  python3 "$HERE/kvm/tabs.py" prep "$lang" "$theme" "$PORT" | win prep 150 || fail "the guest did not get ready"
  title=
  for _ in $(seq 40); do
    title=$(echo 'Get-Process floe | % MainWindowTitle' | win title 20) || fail "the guest does not answer"
    [[ $title == *ubuntu* ]] && break
    sleep 1
  done
  [[ $title == *ubuntu* ]] || fail "ubuntu did not connect: ${title:-no settings window}"
  docker exec "$VM" python3 /shared/cap.py "/shared/$FRAMES" &
  cap=$!
  sleep 1
  python3 "$HERE/kvm/tabs.py" play "$lang" "$theme" | win play 200 || fail "the guest did not play the films"
  sleep 1
  touch "$SHARED/$FRAMES/stop"
  wait "$cap"
  docker run --rm -u "$(id -u):$(id -g)" -e PYTHONDONTWRITEBYTECODE=1 -v "$HERE":/v:ro -v "$SHARED/$FRAMES":/f -v "$OUT":/out "$IMAGE" \
    python3 /v/kvm/tabs.py cut "$lang" "$theme" /f /out
done
echo "wrote the GIFs to $OUT"
