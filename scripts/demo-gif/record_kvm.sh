#!/bin/bash
# Records the README's hero GIF: a Windows computer running the Floe server
# and two computers running the client, side by side: an Ubuntu 26.04 GNOME
# screen right of the Windows one, and a Kubuntu 26.04 (KDE Plasma, X11)
# screen right of that.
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
# firewalls in between do not matter. Environment:
#   KVM_SSH        user@host of the PC with the VM, or "local" to run this script on
#                  that PC (required)
#   KVM_HOST       the address the client connects to (default: the VM container's)
#   KVM_CONTAINER  the VM's container name (default floe-kvm-win)
#   KVM_SHARED     the VM's shared folder on that PC (default ~/floe-kvm/shared)
#   KVM_PORT       the server's port (default 24931)
#   KVM_NETWORK    the Docker network for the client containers (default: Docker's default)
#   FLOE_DEB       the floe .deb of the same build (packaging/linux/build.sh), which the
#                  Kubuntu image installs with apt (required)
#   OUT_DIR, SCREEN (1280x800), GIF_FPS, GIF_COLORS as for record.sh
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
export SCREEN=${SCREEN:-1280x800}
SECRET=abcde-fghjk-mnpqr-stuvw-xyz23-45678
OUT=$(realpath -m "${OUT_DIR:-$(mktemp -d -t floe-kvm-gif.XXXXXX)}")
IMAGE=floe-u2604-gif:$(sha256sum "$HERE/Dockerfile" | cut -c1-12)
DEB=$(realpath "${FLOE_DEB:?FLOE_DEB is the floe .deb for the Kubuntu side}")
KIMAGE=floe-k2604-gif:$(cat "$HERE/kde/Dockerfile" "$DEB" | sha256sum | cut -c1-12)
NAME=floe-u2604-kvm-$$
NET=()
[ -z "${KVM_NETWORK:-}" ] || NET=(--network "$KVM_NETWORK")
mkdir -p "$OUT"
chmod a+rwx "$OUT"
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
cleanup() {
  docker stop -t 2 "$NAME-1" "$NAME-2" >/dev/null 2>&1 || true
  [ -z "${KCTX:-}" ] || rm -f "$KCTX/Dockerfile" "$KCTX/floe.deb"
  [ -z "${KCTX:-}" ] || rmdir "$KCTX"
  pc "docker exec $VM bash -c 'touch /tmp/frames/stop' 2>/dev/null; true" >/dev/null 2>&1 || true
}
trap cleanup EXIT

HOST=${KVM_HOST:-$(pc "docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' $VM")}
# 0. the VM's helpers: the queue server and the screen recorder, and the exes
for f in srv.py agent.ps1 cap.py; do pcin "cat > $SHARED/$f" < "$HERE/kvm/$f"; done
pcin "cat > $SHARED/floe-256.png" < "$HERE/../../assets/floe-256.png"
pcin "cat > $SHARED/floe-128.png" < "$HERE/../../assets/floe-128.png"
# FLOE_EXE is a local file to upload, or "-" when floe.exe is already in the shared folder
[ "$EXE" = - ] || pcin "cat > $SHARED/floe.exe" < "$EXE"
[ "$INPUT" = - ] || pcin "cat > $SHARED/demo_input.exe" < "$INPUT"
pc "docker exec $VM bash -c 'pkill -f [s]rv.py; true'; docker exec -d $VM python3 /shared/srv.py 8077; mkdir -p $SHARED/q"

# 1. the guest: the server, Notepad in place
python3 "$HERE/kvm/guest.py" prep "$SECRET" "$PORT" "$DEMO_LANG" > "$OUT/prep.ps1"
python3 "$HERE/kvm/guest.py" arm "$OUT/plan.json" > "$OUT/arm.ps1"
python3 "$HERE/kvm/guest.py" go > "$OUT/go.ps1"
pc "rm -f $SHARED/prep.done $SHARED/arm.done $SHARED/play.done $SHARED/agent.err"
drop 10-prep.ps1 "$OUT/prep.ps1"
for _ in $(seq 300); do pc "test -f $SHARED/prep.done" && break; sleep 1; done
pc "test -f $SHARED/prep.done" || { echo "record_kvm.sh: the VM agent did not prepare the guest" >&2; exit 1; }
# the clients must reach the server through the LAN
if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then docker build -t "$IMAGE" "$HERE"; fi
if ! docker image inspect "$KIMAGE" >/dev/null 2>&1; then
  KCTX=$(mktemp -d)
  cp "$HERE/kde/Dockerfile" "$KCTX/Dockerfile"
  cp "$DEB" "$KCTX/floe.deb"
  docker build -t "$KIMAGE" "$KCTX"
fi
docker run --rm "${NET[@]}" "$IMAGE" bash -c "timeout 5 bash -c '</dev/tcp/$HOST/$PORT'" || { echo "record_kvm.sh: $HOST:$PORT is not reachable from a container" >&2; exit 1; }

# 2. the client containers, up to the moment they wait for the cursor:
# "ubuntu" right of Windows (u1/), "kubuntu" right of it (u2/), as the
# server's settings have it (guest.py)
SCENES=()
for n in 1 2; do
  mkdir -p "$OUT/u$n"
  chmod a+rwx "$OUT/u$n"
  rm -f "$OUT/u$n/ready" "$OUT/u$n/done"
done
docker run -d --rm --name "$NAME-1" --hostname ubuntu "${NET[@]}" --shm-size 1g -u 1000:1000 \
  -e PYTHONDONTWRITEBYTECODE=1 -e SCREEN="$SCREEN" -e DEMO_LANG="$DEMO_LANG" \
  -v "$HERE":/v:ro -v "$BIN":/opt/floe:ro -v "$OUT/u1":/out "$IMAGE" /v/start.sh >/dev/null
docker run -d --rm --name "$NAME-2" --hostname kubuntu "${NET[@]}" --shm-size 1g -u 1000:1000 \
  -e PYTHONDONTWRITEBYTECODE=1 -e SCREEN="$SCREEN" -e DEMO_LANG="$DEMO_LANG" \
  -v "$HERE":/v:ro -v "$OUT/u2":/out "$KIMAGE" /v/kde/start.sh >/dev/null
for n in 1 2; do
  for _ in $(seq 120); do docker exec "$NAME-$n" test -s /tmp/bus && break; sleep 0.5; done
  docker exec "$NAME-$n" test -s /tmp/bus || { echo "record_kvm.sh: the session of client $n did not start" >&2; exit 1; }
done
sleep 8
docker exec -d "$NAME-1" bash -c '. /v/env.sh; exec python3 /v/desk.py serve > /tmp/desk.log 2>&1'
for _ in $(seq 40); do docker exec "$NAME-1" test -S /tmp/desk.sock && break; sleep 0.5; done
printf '%s\n' "$SECRET" | docker exec -i "$NAME-1" /v/kvm/setup_kvm.sh "$HOST:$PORT" ubuntu
docker exec "$NAME-1" bash -c '. /v/env.sh; python3 /v/kvm/scene_kvm.py /out' > "$OUT/u1/scene.log" 2>&1 &
SCENES+=($!)
printf '%s\n' "$SECRET" | docker exec -i "$NAME-2" /v/kde/setup.sh "$HOST:$PORT" kubuntu
docker exec "$NAME-2" bash -c '. /v/kde/env.sh; python3 /v/kde/scene.py /out' > "$OUT/u2/scene.log" 2>&1 &
SCENES+=($!)
for n in 1 2; do
  for _ in $(seq 240); do [ -f "$OUT/u$n/ready" ] && break; kill -0 "${SCENES[$((n - 1))]}" 2>/dev/null || break; sleep 0.5; done
  [ -f "$OUT/u$n/ready" ] || { echo "record_kvm.sh: client $n did not get ready, see $OUT/u$n/scene.log" >&2; exit 1; }
done

# 3. record Windows, then play the input there
drop 20-arm.ps1 "$OUT/arm.ps1"
for _ in $(seq 60); do pc "test -f $SHARED/arm.done" && break; sleep 1; done
pc "test -f $SHARED/arm.done" || { echo "record_kvm.sh: the guest did not load the events" >&2; exit 1; }
pcin "cat > $SHARED/go.ready" < "$OUT/go.ps1"
pc "docker exec $VM rm -rf /tmp/frames; docker exec -d $VM python3 /shared/cap.py /tmp/frames"
for _ in $(seq 40); do pc "docker exec $VM test -f /tmp/frames/t0.txt" && break; sleep 0.25; done
T0=$(pc "docker exec $VM cat /tmp/frames/t0.txt")
sleep 1
GO=$(pc "date +%s.%N; mv $SHARED/go.ready $SHARED/q/50-go.ps1" | head -n 1)
python3 -c "import json,sys; json.dump({'go': float(sys.argv[1]) - float(sys.argv[2])}, open(sys.argv[3], 'w'))" "$GO" "$T0" "$OUT/win.json"

# 4. the Ubuntu sides end when the play is over
for _ in $(seq 180); do pc "test -f $SHARED/play.done" && break; sleep 1; done
sleep 1
touch "$OUT/u1/done" "$OUT/u2/done"
status=0
for s in "${SCENES[@]}"; do wait "$s" || status=$?; done
pc "docker exec $VM touch /tmp/frames/stop"
sleep 2
[ "$status" = 0 ] || { echo "record_kvm.sh: a scene failed, see $OUT/u1/scene.log and $OUT/u2/scene.log" >&2; exit "$status"; }
for n in 1 2; do docker exec "$NAME-$n" cat /tmp/client.err > "$OUT/u$n/client.log"; done
rm -rf "$OUT/win"; mkdir -p "$OUT/win"
PC_TIMEOUT=900 pc "docker exec $VM tar -C /tmp/frames -cf - . | gzip -1" | tar -xzf - -C "$OUT/win"
pc "docker exec $VM rm -rf /tmp/frames"

# 5. side by side
docker run --rm -u 1000:1000 -e DEMO_LANG="$DEMO_LANG" -e GIF_FPS -e GIF_COLORS -v "$HERE":/v:ro -v "$OUT":/out "$IMAGE" \
  python3 /v/kvm/compose.py /out /out/kvm.gif
mkdir -p "$(dirname "$GIF")"
cp "$OUT/kvm.gif" "$GIF"
echo "wrote $GIF; takes, marks and logs in $OUT"
