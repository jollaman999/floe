# shellcheck shell=bash
# Environment of the KDE Plasma session inside the container.
export HOME=/home/user XDG_RUNTIME_DIR=/tmp/run DISPLAY=:0
export XDG_CURRENT_DESKTOP=KDE XDG_SESSION_DESKTOP=KDE XDG_SESSION_TYPE=x11 KDE_FULL_SESSION=true
export LIBGL_ALWAYS_SOFTWARE=1 NO_AT_BRIDGE=1
export SCREEN=${SCREEN:-1280x800}
export DEMO_LANG=${DEMO_LANG:-en}
case "$DEMO_LANG" in
    ko) export LANG=ko_KR.UTF-8 LANGUAGE=ko ;;
    ja) export LANG=ja_JP.UTF-8 LANGUAGE=ja ;;
    zh-CN) export LANG=zh_CN.UTF-8 LANGUAGE=zh_CN:zh ;;
    *) export LANG=en_US.UTF-8 ;;
esac
if [ -s /tmp/bus ]; then
    DBUS_SESSION_BUS_ADDRESS=$(cat /tmp/bus)
    export DBUS_SESSION_BUS_ADDRESS
fi
true
