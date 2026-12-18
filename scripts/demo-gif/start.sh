#!/bin/bash
# PID 1 of the container: a stand-in system bus, then a session bus with
# pipewire, wireplumber and a headless GNOME Shell (Ubuntu session mode)
# on a virtual monitor.
# shellcheck source=/dev/null
. /v/env.sh
mkdir -p "$HOME"/Desktop "$XDG_RUNTIME_DIR" "$HOME"/.config/floe \
  "$HOME"/.local/share/gnome-shell/extensions "$HOME"/.local/share/applications \
  "$HOME"/.local/state "$HOME"/Documents "$HOME"/.config/libreoffice/4/user
cp /v/writer.xcu "$HOME"/.config/libreoffice/4/user/registrymodifications.xcu
chmod 700 "$XDG_RUNTIME_DIR"
cp -r /v/ext/floe-demo@local "$HOME"/.local/share/gnome-shell/extensions/
mkdir -p "$HOME"/bin
cp /opt/floe "$HOME"/bin/floe
[ -f /opt/fake_server ] && cp /opt/fake_server "$HOME"/bin/fake_server
# Launchers for the stock dock favorites whose icons Yaru ships (Firefox,
# Thunderbird and the App Center are snaps and cannot run here). They are
# never started; they only put the stock icons in the dock.
dock() {
  printf '[Desktop Entry]\nType=Application\nName=%s\nIcon=%s\nExec=true\n' "$2" "$3" \
    > "$HOME/.local/share/applications/$1"
}
dock org.gnome.Rhythmbox3.desktop Rhythmbox org.gnome.Rhythmbox3
dock snap-store_snap-store.desktop "App Center" app-center
dock org.gnome.Yelp.desktop Help org.gnome.Yelp
dbus-daemon --config-file=/v/sysbus.conf --fork --nopidfile
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=/tmp/sysbus
exec dbus-run-session -- bash /v/session.sh
