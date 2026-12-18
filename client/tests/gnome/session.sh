#!/bin/bash
# Inside dbus-run-session: settings, pipewire (for screenshots), gnome-shell;
# then waits.
# shellcheck source=/dev/null
. /v/env.sh
echo "$DBUS_SESSION_BUS_ADDRESS" > /tmp/bus.tmp
gsettings set org.gnome.shell enabled-extensions "['kvm-test@local']"
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.desktop.interface color-scheme prefer-light
gsettings set org.gnome.desktop.session idle-delay 0
gsettings set org.gnome.desktop.screensaver lock-enabled false
pipewire > /tmp/pipewire.log 2>&1 &
sleep 0.5
wireplumber > /tmp/wireplumber.log 2>&1 &
sleep 0.5
monitors=(--virtual-monitor "$SCREEN")
[ -n "${SCREEN2:-}" ] && monitors+=(--virtual-monitor "$SCREEN2")
gnome-shell --wayland --headless "${monitors[@]}" --mode=ubuntu > /tmp/shell.log 2>&1 &
for _ in $(seq 100); do [ -S "$XDG_RUNTIME_DIR"/wayland-0 ] && break; sleep 0.2; done
mv /tmp/bus.tmp /tmp/bus
sleep infinity
