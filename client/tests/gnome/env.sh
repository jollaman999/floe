# shellcheck shell=bash
# Environment of the test session inside the container.
export HOME=/home/user XDG_RUNTIME_DIR=/tmp/run
export XDG_CURRENT_DESKTOP=ubuntu:GNOME XDG_SESSION_DESKTOP=ubuntu XDG_SESSION_TYPE=wayland
export GNOME_SHELL_SESSION_MODE=ubuntu DESKTOP_SESSION=ubuntu
export XDG_DATA_DIRS=/usr/share/ubuntu:/usr/local/share:/usr/share
export XDG_CONFIG_DIRS=/etc/xdg/xdg-ubuntu:/etc/xdg
export LIBGL_ALWAYS_SOFTWARE=1 NO_AT_BRIDGE=1
export WAYLAND_DISPLAY=wayland-0
export XCURSOR_THEME=Yaru XCURSOR_SIZE=24
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=/tmp/sysbus
export SCREEN=${SCREEN:-1024x768}
if [ -s /tmp/bus ]; then
    DBUS_SESSION_BUS_ADDRESS=$(cat /tmp/bus)
    export DBUS_SESSION_BUS_ADDRESS
fi
true
