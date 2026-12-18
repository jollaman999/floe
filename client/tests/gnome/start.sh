#!/bin/bash
# PID 1 of the container: a stand-in system bus, then a session bus with
# pipewire, wireplumber and a headless GNOME Shell on a virtual monitor.
# shellcheck source=/dev/null
. /v/env.sh
mkdir -p "$XDG_RUNTIME_DIR" "$HOME"/.local/share/gnome-shell/extensions
chmod 700 "$XDG_RUNTIME_DIR"
cp -r /v/ext/kvm-test@local "$HOME"/.local/share/gnome-shell/extensions/
dbus-daemon --config-file=/v/sysbus.conf --fork --nopidfile
exec dbus-run-session -- bash /v/session.sh
