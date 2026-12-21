#!/bin/bash
# PID 1 of the KDE container: a virtual X screen, then a session bus with a
# KDE Plasma X11 session on it.
# shellcheck source=/dev/null
. /v/kde/env.sh
mkdir -p "$XDG_RUNTIME_DIR" "$HOME"/Documents "$HOME"/.config
chmod 700 "$XDG_RUNTIME_DIR"
Xvfb :0 -screen 0 "${SCREEN}x24" -nolisten tcp +extension GLX > /tmp/xvfb.log 2>&1 &
for _ in $(seq 100); do [ -S /tmp/.X11-unix/X0 ] && break; sleep 0.1; done
exec dbus-run-session -- bash /v/kde/session.sh
