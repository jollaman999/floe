#!/bin/bash
# Inside the container: the Floe client, connecting to the Windows server.
# usage: setup_kvm.sh HOST:PORT SECRET
# shellcheck source=/dev/null
. /v/env.sh
cd "$HOME" || exit 1
"$HOME"/bin/floe client --server "$1" --secret "$2" --name ubuntu > /tmp/client.out 2> /tmp/client.err &
echo $! > /tmp/client.pid
