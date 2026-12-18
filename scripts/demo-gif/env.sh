# shellcheck shell=bash
# Environment of the demo session inside the container.
export HOME=/home/user XDG_RUNTIME_DIR=/tmp/run
export XDG_CURRENT_DESKTOP=ubuntu:GNOME XDG_SESSION_DESKTOP=ubuntu XDG_SESSION_TYPE=wayland
export GNOME_SHELL_SESSION_MODE=ubuntu DESKTOP_SESSION=ubuntu
export XDG_DATA_DIRS=/usr/share/ubuntu:/usr/local/share:/usr/share
export XDG_CONFIG_DIRS=/etc/xdg/xdg-ubuntu:/etc/xdg
export LIBGL_ALWAYS_SOFTWARE=1 NO_AT_BRIDGE=1
export WAYLAND_DISPLAY=wayland-0 DISPLAY=:0
export XCURSOR_THEME=Yaru XCURSOR_SIZE=24
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=/tmp/sysbus
export SCREEN=${SCREEN:-1280x720}
# The language of the take: en keeps the image's default locale, the others
# run the whole session in that language.
export DEMO_LANG=${DEMO_LANG:-en}
case "$DEMO_LANG" in
    ko) export LANG=ko_KR.UTF-8 LANGUAGE=ko ;;
    ja) export LANG=ja_JP.UTF-8 LANGUAGE=ja ;;
    zh-CN) export LANG=zh_CN.UTF-8 LANGUAGE=zh_CN:zh ;;
esac
if [ -s /tmp/bus ]; then
    DBUS_SESSION_BUS_ADDRESS=$(cat /tmp/bus)
    export DBUS_SESSION_BUS_ADDRESS
fi
true
# Xwayland's cookie, in case a window runs as an X11 client.
for f in "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.*; do [ -f "$f" ] && export XAUTHORITY="$f"; done
true
