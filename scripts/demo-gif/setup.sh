#!/bin/bash
# Inside the container: the stand-in server (commands through the FIFO
# /tmp/cmd, what it prints in /tmp/fs.log) and the Floe client. PIDs go to
# /tmp/*.pid.
# shellcheck source=/dev/null
. /v/env.sh
SECRET=abcde-fghjk-mnpqr-stuvw-xyz23-45678
PORT=24801
rm -f /tmp/cmd /tmp/fs.log
mkfifo /tmp/cmd
cd "$HOME" || exit 1
# The writer end is held open so the server never sees the FIFO's end.
sleep infinity > /tmp/cmd &
echo $! > /tmp/hold.pid
"$HOME"/bin/fake_server --listen 127.0.0.1:$PORT --secret $SECRET < /tmp/cmd > /tmp/fs.log 2>&1 &
echo $! > /tmp/fs.pid
for _ in $(seq 50); do grep -q "^listening" /tmp/fs.log 2>/dev/null && break; sleep 0.2; done
# Without WAYLAND_DISPLAY the portal dialog still comes from GNOME; the
# client itself needs only the session bus.
mkdir -p "$HOME"/.config/floe
(umask 077 && printf 'secret = %s\n' "$SECRET" > "$HOME"/.config/floe/floe.conf)
"$HOME"/bin/floe client --server 127.0.0.1:$PORT --name laptop > /tmp/client.out 2> /tmp/client.err &
echo $! > /tmp/client.pid
