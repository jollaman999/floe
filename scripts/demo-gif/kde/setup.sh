#!/bin/bash
# Inside the KDE container: the Floe client from the .deb, connecting to the
# Windows server.
# usage: setup.sh HOST:PORT NAME, with the pairing secret on stdin
# shellcheck source=/dev/null
. /v/kde/env.sh
cd "$HOME" || exit 1
mkdir -p "$HOME"/.config/floe
(umask 077 && sed 's/^/secret = /' > "$HOME"/.config/floe/floe.conf)
floe client --server "$1" --name "$2" > /tmp/client.out 2> /tmp/client.err &
echo $! > /tmp/client.pid
