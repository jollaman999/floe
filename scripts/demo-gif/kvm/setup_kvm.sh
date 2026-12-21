#!/bin/bash
# Inside the container: the Floe client, connecting to the Windows server.
# usage: setup_kvm.sh HOST:PORT NAME, with the pairing secret on stdin
# shellcheck source=/dev/null
. /v/env.sh
cd "$HOME" || exit 1
mkdir -p "$HOME"/.config/floe
(umask 077 && sed 's/^/secret = /' > "$HOME"/.config/floe/floe.conf)
"$HOME"/bin/floe client --server "$1" --name "${2:-ubuntu}" > /tmp/client.out 2> /tmp/client.err &
echo $! > /tmp/client.pid
