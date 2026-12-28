#!/bin/bash
# Records the README's hero GIF: a Windows computer running the Floe server
# and two computers running the client: an Ubuntu 26.04 GNOME computer right
# of the Windows one, and a Mac (macOS 26) right of that; then Ubuntu gets a
# second monitor and is split around the server, its first monitor left of
# Windows and its second right of it (kvm/plan.py).
# usage: [DEMO_LANG=en|ko|ja|zh-CN] record_kvm.sh FLOE_EXE INPUT_EXE FLOE_LINUX GIF
#   FLOE_EXE    floe.exe (x86_64-pc-windows-gnu) to upload to the VM's shared folder,
#               or - when it is there already
#   INPUT_EXE   demo_input.exe (server's example, x86_64-pc-windows-gnu) that plays the
#               input in the guest, likewise
#   FLOE_LINUX  the floe binary for Linux x86_64 (glibc <= 2.43), for the Ubuntu side
#   GIF         where to write the GIF
# The Windows side is a dockur/windows VM (Windows 11 Enterprise Evaluation);
# kvm/vm.md sets it up. Run this on the PC that hosts the VM (KVM_SSH=local):
# the client containers then reach the VM over Docker's network and the
# firewalls in between do not matter. The Mac is a dockur/macos VM on another
# PC (mac/README.md), reached over ssh: its client connects back through an
# ssh tunnel this script opens (mac/relay.py). Environment:
#   KVM_SSH        user@host of the PC with the VM, or "local" to run this script on
#                  that PC (required)
#   KVM_HOST       the address the client connects to (default: the VM container's)
#   KVM_CONTAINER  the VM's container name (default floe-kvm-win)
#   KVM_SHARED     the VM's shared folder on that PC (default ~/floe-kvm/shared)
#   KVM_PORT       the server's port (default 24931)
#   KVM_NETWORK    the Docker network for the client containers (default: Docker's default)
#   MAC_SSH        user@host of the PC with the macOS VM, or "local" (required)
#   MAC_DIRECT     1: the Mac reaches the Windows VM's address itself (the same Docker
#                  network), so no ssh tunnel and relay (mac/relay.py)
#   MAC_GATEWAY    the address the Mac reaches the relay on (default: Docker's bridge gateway)
#   MAC_CONTAINER  the macOS VM's container there (default floe-macos)
#   MAC_PASSWORD   the file there with the Mac user's password, for ssh (sshpass), or
#   MAC_SSH_KEY    the key there that the Mac user takes
#   MAC_USER       the Mac user (default floe)
#   MAC_LOCK       a lock file there to hold (flock) while the Mac is used, if any
#   MAC_KEEP       1: leave the Mac in the take's language (for the next take); by
#                  default it is put back as it was
#   GIF_TAG        a word for this take's files on the macOS VM's PC, when several run at once
#   FLOE_ASSETS    the repo's assets folder (default: ../../assets from here)
#   MIN_FREE_GB    the space a take needs free at OUT_DIR, in GB (default 60), and
#   STOP_FREE_GB   the space under which it stops on the way (default 120)
#   NO_COMPOSE     1: stop with the takes in OUT_DIR, for compose.py later
#   UBUNTU_IMAGE   the Ubuntu image to use (default: built from ./Dockerfile when missing)
#   MAC_REC_IMAGE  the image mac/rec.sh turns the Mac's frames into a take with (default:
#                  floe-gif-ffmpeg, built there when missing)
#   OUT_DIR, SCREEN (1920x1080, as the Windows VM and the Mac), GIF_FPS, GIF_COLORS as for record.sh,
#   GIF_MOVE, GIF_WAIT, GIF_THEME (light or dark) (kvm/compose.py)
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
EXE=${1:?usage: record_kvm.sh FLOE_EXE INPUT_EXE FLOE_LINUX GIF}
INPUT=${2:?usage: record_kvm.sh FLOE_EXE INPUT_EXE FLOE_LINUX GIF}
BIN=$(realpath "${3:?usage: record_kvm.sh FLOE_EXE INPUT_EXE FLOE_LINUX GIF}")
GIF=$(realpath -m "${4:?usage: record_kvm.sh FLOE_EXE INPUT_EXE FLOE_LINUX GIF}")
SSH=${KVM_SSH:?KVM_SSH is user@host of the PC with the Windows VM}
VM=${KVM_CONTAINER:-floe-kvm-win}
SHARED=${KVM_SHARED:-'$HOME/floe-kvm/shared'}
PORT=${KVM_PORT:-24931}
DEMO_LANG=${DEMO_LANG:-en}
case "$DEMO_LANG" in en|ko|ja|zh-CN) ;; *) echo "record_kvm.sh: DEMO_LANG must be en, ko, ja or zh-CN" >&2; exit 2 ;; esac
export DEMO_LANG SCREEN=${SCREEN:-1920x1080}
SECRET=abcde-fghjk-mnpqr-stuvw-xyz23-45678
OUT=$(realpath -m "${OUT_DIR:-$(mktemp -d -t floe-kvm-gif.XXXXXX)}")
IMAGE=${UBUNTU_IMAGE:-floe-u2604-gif:$(sha256sum "$HERE/Dockerfile" | cut -c1-12)}
MSSH=${MAC_SSH:?MAC_SSH is user@host of the PC with the macOS VM}
MVM=${MAC_CONTAINER:-floe-macos}
MPW=${MAC_PASSWORD:-}
[ -n "$MPW" ] || [ -n "${MAC_SSH_KEY:-}" ] || { echo "record_kvm.sh: MAC_PASSWORD or MAC_SSH_KEY is needed" >&2; exit 2; }
MUSER=${MAC_USER:-floe}
RELAY_PORT=24932
# GIF_TAG: a word in the names of this script's files on the macOS VM's PC,
# for takes running there side by side
TAG=${GIF_TAG:+-$GIF_TAG}
# ends the relay this script started on the macOS VM's PC
STOP_RELAY="p=\$(cat ~/floe-gif$TAG-relay.pid 2>/dev/null); [ -n \"\$p\" ] && kill \"\$p\" 2>/dev/null; rm -f ~/floe-gif$TAG-relay.pid"

NAME=floe-u2604-kvm-$$
NET=()
[ -z "${KVM_NETWORK:-}" ] || NET=(--network "$KVM_NETWORK")
mkdir -p "$OUT"
chmod a+rwx "$OUT"
# the frames of a take come to tens of GB (1920x1080 PPMs, both VMs): not
# without MIN_FREE_GB (default 60) free where they go
free=$(df -BG --output=avail "$OUT" | tail -n 1 | tr -dc 0-9)
[ "$free" -ge "${MIN_FREE_GB:-60}" ] || { echo "record_kvm.sh: only ${free}G free at $OUT" >&2; exit 1; }
rm -f "$OUT/ready"

# Commands for the PC with the VM: over ssh, or in this shell when KVM_SSH=local
# (this script then runs on that PC, where the Ubuntu container can reach the VM).
pc() {
  if [ "$SSH" = local ]; then timeout "${PC_TIMEOUT:-90}" bash -c "$1" < /dev/null
  else timeout "${PC_TIMEOUT:-90}" ssh -n -o BatchMode=yes "$SSH" "$1"; fi
}
pcin() { # like pc, with this script's stdin
  if [ "$SSH" = local ]; then timeout 60 bash -c "$1"
  else timeout 60 ssh -o BatchMode=yes "$SSH" "$1"; fi
}
# Drops a PowerShell file into the VM agent's queue (written under another name first).
drop() { # NAME FILE
  pcin "cat > $SHARED/q/$1.tmp && mv $SHARED/q/$1.tmp $SHARED/q/$1" < "$2"
}
# Commands for the PC with the macOS VM, and for the Mac itself (through it).
# MAC_SSH=local: the macOS VM runs on this PC too, on a Docker network the
# Windows VM's container is on (MAC_DIRECT=1 then needs no tunnel and relay)
mpc() {
  if [ "$MSSH" = local ]; then timeout "${PC_TIMEOUT:-90}" bash -c "$1" < /dev/null
  else timeout "${PC_TIMEOUT:-90}" ssh -n -o BatchMode=yes "$MSSH" "$1"; fi
}
mpcin() { # like mpc, with this script's stdin
  if [ "$MSSH" = local ]; then timeout 60 bash -c "$1"
  else timeout 60 ssh -o BatchMode=yes "$MSSH" "$1"; fi
}
if [ -n "${MAC_SSH_KEY:-}" ]; then
  MREMOTE='mip=$(docker inspect -f "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}" '"$MVM"' | cut -d" " -f1); ssh -i '"$MAC_SSH_KEY"' -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o HostKeyAlias='"$MVM"' '"$MUSER"'@$mip'
else
  MREMOTE='mip=$(docker inspect -f "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}" '"$MVM"' | cut -d" " -f1); sshpass -f '"$MPW"' ssh -o PubkeyAuthentication=no -o StrictHostKeyChecking=accept-new -o HostKeyAlias='"$MVM"' '"$MUSER"'@$mip'
fi
mac() { # COMMAND [stdin]
  if [ "$MSSH" = local ]; then timeout "${PC_TIMEOUT:-120}" bash -c "$MREMOTE $(printf '%q' "$1")"
  else timeout "${PC_TIMEOUT:-120}" ssh -o BatchMode=yes "$MSSH" "$MREMOTE $(printf '%q' "$1")"; fi
}
mpcin_long() { # COMMAND: like mpcin, for as long as the lock is held
  if [ "$MSSH" = local ]; then timeout 3600 bash -c "$1"
  else timeout 3600 ssh -o BatchMode=yes "$MSSH" "$1"; fi
}
macput() { # LOCAL REMOTE
  mac "cat > $2" < "$1"
}
PIDS=()
cleanup() {
  docker stop -t 2 "$NAME-1" "floe-gif-enc-$$" >/dev/null 2>&1 || true
  pc "docker exec $VM bash -c 'touch ${FRAMES:-/tmp/frames}/stop' 2>/dev/null; true" >/dev/null 2>&1 || true
  mpc "cat ~/floe-gif$TAG-relay.log 2>/dev/null" > "$OUT/u2/relay-far.log" 2>/dev/null || true
  mpc "docker exec $MVM touch /storage/floe-gif-frames/stop 2>/dev/null; $STOP_RELAY; rm -f ~/floe-gif$TAG-relay.py ~/floe-gif$TAG-relay.log ~/floe-gif$TAG-rec.sh ~/floe-gif$TAG-cap.py; true" >/dev/null 2>&1 || true
  if [ -n "${MAC_PREPPED:-}" ]; then
    if [ "${MAC_KEEP:-}" != 1 ]; then mac "python3 ~/floe-gif/scene.py restore" < /dev/null || true
    else mac "pkill -f FloeGif.app/Contents/MacOS/floe; true" < /dev/null || true; fi
  fi
  mac "pkill -f '[t]ail -n 0 -F .*floe-gif/client.err'; true" < /dev/null || true
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  release_mac
}
# lets the macOS VM go: closes the lock's pipe, and ends its flock if it still waits
release_mac() {
  [ -z "${LOCK_FD:-}" ] && return 0
  exec {LOCK_FD}>&-
  LOCK_FD=
  mpc 'p=$(cat ~/.floe-gif-lockpid 2>/dev/null); [ -n "$p" ] && ps -o args= -p "$p" | grep -q "^flock" && kill "$p"; rm -f ~/.floe-gif-lockpid; true' || true
}
trap cleanup EXIT
# and stops if it drops under STOP_FREE_GB (default 120) on the way, looked at each minute
( while sleep 60; do
    kill -0 $$ 2>/dev/null || break
    f=$(df -BG --output=avail "$OUT" | tail -n 1 | tr -dc 0-9)
    if [ "$f" -lt "${STOP_FREE_GB:-120}" ]; then echo "record_kvm.sh: only ${f}G free, stopping" >&2; kill -TERM $$; break; fi
  done ) &
PIDS+=($!)

HOST=${KVM_HOST:-$(pc "docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' $VM")}
# 0. the VM's helpers: the queue server and the screen recorder, and the exes
for f in srv.py agent.ps1 cap.py; do pcin "cat > $SHARED/$f" < "$HERE/kvm/$f"; done
pcin "cat > $SHARED/floe-256.png" < "${FLOE_ASSETS:-$HERE/../../assets}/floe-256.png"
pcin "cat > $SHARED/floe-128.png" < "${FLOE_ASSETS:-$HERE/../../assets}/floe-128.png"
# FLOE_EXE is a local file to upload, or "-" when floe.exe is already in the shared folder
[ "$EXE" = - ] || pcin "cat > $SHARED/floe.exe" < "$EXE"
[ "$INPUT" = - ] || pcin "cat > $SHARED/demo_input.exe" < "$INPUT"
pc "docker exec $VM bash -c 'pkill -f [s]rv.py; true'; docker exec -d $VM python3 /shared/srv.py 8077; mkdir -p $SHARED/q"

# 1. the guest: the server, Notepad in place
python3 "$HERE/kvm/guest.py" prep "$SECRET" "$PORT" "$DEMO_LANG" "${GIF_THEME:-light}" > "$OUT/prep.ps1"
python3 "$HERE/kvm/guest.py" arm "$OUT/plan.json" > "$OUT/arm.ps1"
python3 "$HERE/kvm/guest.py" go > "$OUT/go.ps1"
pc "rm -f $SHARED/prep.done $SHARED/arm.done $SHARED/play.done $SHARED/agent.err"
drop 10-prep.ps1 "$OUT/prep.ps1"
for _ in $(seq 300); do pc "test -f $SHARED/prep.done" && break; sleep 1; done
pc "test -f $SHARED/prep.done" || { echo "record_kvm.sh: the VM agent did not prepare the guest" >&2; exit 1; }
# the clients must reach the server through the LAN
if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then docker build -t "$IMAGE" "$HERE"; fi
docker run --rm "${NET[@]}" "$IMAGE" bash -c "timeout 5 bash -c '</dev/tcp/$HOST/$PORT'" || { echo "record_kvm.sh: $HOST:$PORT is not reachable from a container" >&2; exit 1; }

# 2. the clients, up to the moment they wait for the cursor: "ubuntu" right
# of Windows with one monitor, and a second one during the play (u1/),
# "macos" right of it (u2/), as the server's settings have it (guest.py)
SCENES=()
for n in 1 2; do
  mkdir -p "$OUT/u$n"
  chmod a+rwx "$OUT/u$n"
  rm -f "$OUT/u$n/ready" "$OUT/u$n/done" "$OUT/u$n/go"
done
cp "$OUT/plan.json" "$OUT/u1/plan.json"     # the Ubuntu side switches its second monitor on at mon_add
docker run -d --rm --name "$NAME-1" --hostname ubuntu "${NET[@]}" --shm-size 1g -u 1000:1000 \
  -e PYTHONDONTWRITEBYTECODE=1 -e SCREEN="$SCREEN" -e HOTPLUG=1 -e DEMO_LANG="$DEMO_LANG" \
  -v "$HERE":/v:ro -v "$BIN":/opt/floe:ro -v "$OUT/u1":/out "$IMAGE" /v/start.sh >/dev/null
for _ in $(seq 120); do docker exec "$NAME-1" test -s /tmp/bus && break; sleep 0.5; done
docker exec "$NAME-1" test -s /tmp/bus || { echo "record_kvm.sh: the Ubuntu session did not start" >&2; exit 1; }
sleep 8
docker exec -d "$NAME-1" bash -c '. /v/env.sh; exec python3 /v/desk.py serve > /tmp/desk.log 2>&1'
for _ in $(seq 40); do docker exec "$NAME-1" test -S /tmp/desk.sock && break; sleep 0.5; done
printf '%s\n' "$SECRET" | docker exec -i "$NAME-1" /v/kvm/setup_kvm.sh "$HOST:$PORT" ubuntu
# the Ubuntu side waits for the cursor as long as the Mac's turn may take
docker exec -e SCENE_WAIT=3900 "$NAME-1" bash -c '. /v/env.sh; python3 /v/kvm/scene_kvm.py /out' > "$OUT/u1/scene.log" 2>&1 &
SCENES+=($!)
# the Mac: its turn at the VM (MAC_LOCK), the tunnel its client connects
# back through, then its windows and client (mac/scene.py)
if [ -n "${MAC_LOCK:-}" ]; then
  mpc "rm -f ~/.floe-gif-locked"
  # held while this script keeps the pipe open; ~/.floe-gif-lockpid is the waiting flock
  exec {LOCK_FD}> >(mpcin_long "echo \$\$ > ~/.floe-gif-lockpid; exec flock -w 3600 $MAC_LOCK sh -c 'touch ~/.floe-gif-locked; cat > /dev/null; rm -f ~/.floe-gif-locked'")
  for _ in $(seq 720); do mpc "test -f ~/.floe-gif-locked" && break; sleep 5; done
  mpc "test -f ~/.floe-gif-locked" || { echo "record_kvm.sh: $MAC_LOCK stayed taken" >&2; exit 1; }
fi
mpcin "cat > ~/floe-gif$TAG-rec.sh" < "$HERE/mac/rec.sh"
mpcin "cat > ~/floe-gif$TAG-cap.py" < "$HERE/kvm/cap.py"
mpcin "cat > ~/floe-gif$TAG-pipeenc.py" < "$HERE/kvm/pipeenc.py"
if [ "${MAC_DIRECT:-}" = 1 ]; then
  MSERVER=$HOST:$PORT
  # the Mac's container reaches the server (a Windows VM just restarted can
  # take a while to be reachable from it): up to 60 s
  for _ in $(seq 30); do
    mpc "docker exec $MAC_CONTAINER timeout 2 bash -c '</dev/tcp/$HOST/$PORT'" 2>/dev/null && break
    sleep 2
  done
  mpc "docker exec $MAC_CONTAINER timeout 2 bash -c '</dev/tcp/$HOST/$PORT'" \
    || { echo "record_kvm.sh: the Mac's container does not reach $HOST:$PORT" >&2; exit 1; }
else
  GW=${MAC_GATEWAY:-$(mpc "docker network inspect bridge -f '{{range .IPAM.Config}}{{.Gateway}}{{end}}'")}
  MSERVER=$GW:$PORT
  mpcin "cat > ~/floe-gif$TAG-relay.py" < "$HERE/mac/relay.py"
  python3 "$HERE/mac/relay.py" near "127.0.0.1:$RELAY_PORT" "$HOST:$PORT" > "$OUT/u2/relay-near.log" 2>&1 &
  PIDS+=($!)
  timeout 7200 ssh -n -N -o BatchMode=yes -o ExitOnForwardFailure=yes -R "127.0.0.1:$PORT:$HOST:$PORT" \
    -R "127.0.0.1:$RELAY_PORT:127.0.0.1:$RELAY_PORT" "$MSSH" &
  PIDS+=($!)
  sleep 2
  mpc "$STOP_RELAY; nohup python3 ~/floe-gif$TAG-relay.py far $GW $PORT 127.0.0.1:$PORT 127.0.0.1:$RELAY_PORT > ~/floe-gif$TAG-relay.log 2>&1 < /dev/null & echo \$! > ~/floe-gif$TAG-relay.pid; sleep 1; cat ~/floe-gif$TAG-relay.log"
fi
mac "mkdir -p ~/floe-gif" < /dev/null
macput "$HERE/mac/scene.py" "~/floe-gif/scene.py"
MAC_PREPPED=1
printf '%s\n' "$SECRET" | PC_TIMEOUT=180 mac "python3 ~/floe-gif/scene.py prep $DEMO_LANG $MSERVER" > "$OUT/u2/scene.log" 2>&1 \
  || { echo "record_kvm.sh: the Mac did not get ready, see $OUT/u2/scene.log" >&2; exit 1; }
for _ in $(seq 240); do [ -f "$OUT/u1/ready" ] && break; kill -0 "${SCENES[0]}" 2>/dev/null || break; sleep 0.5; done
[ -f "$OUT/u1/ready" ] || { echo "record_kvm.sh: the Ubuntu client did not get ready, see $OUT/u1/scene.log" >&2; exit 1; }

# 3. record Windows, then play the input there
drop 20-arm.ps1 "$OUT/arm.ps1"
for _ in $(seq 60); do pc "test -f $SHARED/arm.done" && break; sleep 1; done
pc "test -f $SHARED/arm.done" || { echo "record_kvm.sh: the guest did not load the events" >&2; exit 1; }
pcin "cat > $SHARED/go.ready" < "$OUT/go.ps1"
# When this script runs where the VM is, each frame goes through a FIFO in the
# VM's storage folder into an encoder (kvm/pipeenc.py), so none is kept on the
# disk; else the frames are kept in the container and fetched at the end. (Not
# in the shared folder: the guest sees that one over SMB, and a FIFO there was
# found replaced by a regular file of root's mid-take.)
if [ "$SSH" = local ]; then
  FRAMES=/storage/floe-gif-cap-$$
  CAPDIR=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/storage"}}{{.Source}}{{end}}{{end}}' "$VM")/floe-gif-cap-$$
  mkdir -p "$CAPDIR"; chmod 777 "$CAPDIR"; mkfifo -m 666 "$CAPDIR/fifo"
  docker run -d --rm --name "floe-gif-enc-$$" -v "$CAPDIR":/f -v "$HERE":/v:ro "$IMAGE" python3 /v/kvm/pipeenc.py /f >/dev/null
  pc "docker exec -d $VM python3 /shared/cap.py $FRAMES fifo"
else
  FRAMES=/tmp/frames
  pc "docker exec $VM rm -rf $FRAMES; docker exec -d $VM python3 /shared/cap.py $FRAMES"
fi
MT0=$(mpc "REC_IMAGE=${MAC_REC_IMAGE:-} bash ~/floe-gif$TAG-rec.sh start $MVM ~/floe-gif$TAG-cap.py ~/floe-gif$TAG-pipeenc.py" | tail -n 1)
# when the cursor first enters the Mac, in that PC's time
WATCH="$MREMOTE 'tail -n 0 -F ~/floe-gif/client.err' < /dev/null | while read -r l; do case \$l in *'enter at'*) date +%s.%N;; esac; done"
if [ "$MSSH" = local ]; then timeout 600 bash -c "$WATCH" > "$OUT/u2/enter.txt" 2>/dev/null < /dev/null &
else timeout 600 ssh -o BatchMode=yes "$MSSH" "$WATCH" > "$OUT/u2/enter.txt" 2>/dev/null < /dev/null &
fi
PIDS+=($!)
for _ in $(seq 40); do pc "docker exec $VM test -f $FRAMES/t0.txt" && break; sleep 0.25; done
T0=$(pc "docker exec $VM cat $FRAMES/t0.txt")
sleep 1
GO=$(pc "date +%s.%N; mv $SHARED/go.ready $SHARED/q/50-go.ps1" | head -n 1)
python3 -c "import json,sys; json.dump({'go': float(sys.argv[1]) - float(sys.argv[2])}, open(sys.argv[3], 'w'))" "$GO" "$T0" "$OUT/win.json"
date +%s.%N > "$OUT/u1/go.tmp" && mv "$OUT/u1/go.tmp" "$OUT/u1/go"   # when the play started, for the Ubuntu side's timing

# 4. the Ubuntu sides end when the play is over
for _ in $(seq 180); do pc "test -f $SHARED/play.done" && break; sleep 1; done
sleep 1
touch "$OUT/u1/done"
sleep 1
MEND=$(mpc "date +%s.%N")
PC_TIMEOUT=900 mpc "REC_IMAGE=${MAC_REC_IMAGE:-} bash ~/floe-gif$TAG-rec.sh stop $MVM ~/floe-gif$TAG-take" > "$OUT/u2/rec.log"
PC_TIMEOUT=300 mpc "cat ~/floe-gif$TAG-take/take.mkv" > "$OUT/u2/take.mkv"
MT0=$(mpc "cat ~/floe-gif$TAG-take/t0.txt; rm -f ~/floe-gif$TAG-take/take.mkv ~/floe-gif$TAG-take/t0.txt; rmdir ~/floe-gif$TAG-take")
MENTER=$(head -n 1 "$OUT/u2/enter.txt")
[ -n "$MENTER" ] || { echo "record_kvm.sh: the cursor never entered the Mac" >&2; exit 1; }
python3 -c "import sys; t0, e, z = map(float, sys.argv[1:4]); print(f'enter {e - t0:.3f}'); print(f'end {z - t0:.3f}')" "$MT0" "$MENTER" "$MEND" > "$OUT/u2/marks.txt"
mac "cat ~/floe-gif/client.err" < /dev/null > "$OUT/u2/client.log" || true
# the Mac's part is over: put it back and let the VM go before the slow part
if [ "${MAC_KEEP:-}" != 1 ]; then mac "python3 ~/floe-gif/scene.py restore" < /dev/null || true
else mac "pkill -f FloeGif.app/Contents/MacOS/floe; true" < /dev/null || true; fi
MAC_PREPPED=
mac "pkill -f '[t]ail -n 0 -F .*floe-gif/client.err'; true" < /dev/null || true
mpc "$STOP_RELAY; true" || true
for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
PIDS=()
release_mac
status=0
for s in "${SCENES[@]}"; do wait "$s" || status=$?; done
pc "docker exec $VM touch $FRAMES/stop"
sleep 2
[ "$status" = 0 ] || { echo "record_kvm.sh: the Ubuntu scene failed, see $OUT/u1/scene.log" >&2; exit "$status"; }
# (scene_kvm.py copies it too, before it lets the second monitor go)
docker exec "$NAME-1" cat /tmp/client.err > "$OUT/u1/client.log.tmp" && mv "$OUT/u1/client.log.tmp" "$OUT/u1/client.log" \
  || rm -f "$OUT/u1/client.log.tmp"
rm -rf "$OUT/win"
if [ "$SSH" = local ]; then
  # tells the encoder it is over (opened without O_CREAT: fs.protected_fifos refuses a
  # create-open of another user's FIFO)
  timeout 10 python3 -c "import os, sys; os.close(os.open(sys.argv[1], os.O_WRONLY))" "$CAPDIR/fifo" \
    || timeout 10 docker exec "$VM" python3 -c "import os, sys; os.close(os.open(sys.argv[1], os.O_WRONLY))" "$FRAMES/fifo" || true
  timeout 300 docker wait "floe-gif-enc-$$" >/dev/null 2>&1 || true
  rm -f "$CAPDIR/fifo"
  mv "$CAPDIR" "$OUT/win"
else
  mkdir -p "$OUT/win"
  PC_TIMEOUT=900 pc "docker exec $VM tar -C $FRAMES -cf - . | gzip -1" | tar -xzf - -C "$OUT/win"
  pc "docker exec $VM rm -rf $FRAMES"
fi

# 5. side by side (NO_COMPOSE=1: left for later, the same command on OUT_DIR)
if [ "${NO_COMPOSE:-}" = 1 ]; then echo "takes in $OUT"; exit 0; fi
docker run --rm -u 1000:1000 -e DEMO_LANG="$DEMO_LANG" -e GIF_THEME -e GIF_FPS -e GIF_COLORS -e GIF_MOVE -e GIF_WAIT -v "$HERE":/v:ro -v "$OUT":/out "$IMAGE" \
  python3 /v/kvm/compose.py /out /out/kvm.gif
mkdir -p "$(dirname "$GIF")"
cp "$OUT/kvm.gif" "$GIF"
echo "wrote $GIF; takes, marks and logs in $OUT"
