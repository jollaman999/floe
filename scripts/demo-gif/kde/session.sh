#!/bin/bash
# Inside dbus-run-session: what a fresh login would also have, then Plasma.
# shellcheck source=/dev/null
. /v/kde/env.sh
echo "$DBUS_SESSION_BUS_ADDRESS" > /tmp/bus.tmp
k() { kwriteconfig6 --file "$1" --group "$2" --key "$3" "$4"; }
k startkderc General systemdBoot false          # no systemd user manager in a container
k kscreenlockerrc Daemon Autolock false
k kscreenlockerrc Daemon LockOnResume false
k plasma-welcomerc General LastSeenVersion 99.0  # no welcome window
k ksplashrc KSplash Theme None
k kdeglobals KDE AnimationDurationFactor 0
startplasma-x11 > /tmp/plasma.log 2>&1 &
for _ in $(seq 200); do pgrep -x plasmashell > /dev/null && break; sleep 0.2; done
sleep 3
mv /tmp/bus.tmp /tmp/bus
sleep infinity
