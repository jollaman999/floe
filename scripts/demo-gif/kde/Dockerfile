# Stock Kubuntu 26.04 pieces, run on a virtual X server for recording: a KDE
# Plasma X11 session (Kubuntu's settings and wallpaper), Dolphin to drop
# files in and LibreOffice Writer to paste an image into, with the Korean,
# Japanese and Chinese translations and fonts for the takes in those
# languages. Floe comes from its .deb (floe.deb in the build folder), put in
# with apt so that the package's dependencies are resolved as on a real
# install.
FROM ubuntu:26.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      plasma-desktop plasma-session-x11 kwin-x11 plasma-workspace kubuntu-settings-desktop \
      kubuntu-wallpapers breeze breeze-icon-theme breeze-cursor-theme fonts-noto fonts-noto-cjk \
      dolphin libreoffice-writer libreoffice-qt6 libreoffice-l10n-ko libreoffice-l10n-ja libreoffice-l10n-zh-cn \
      xvfb xauth x11-xserver-utils xdotool ffmpeg dbus dbus-x11 python3 procps \
      locales language-pack-kde-ko language-pack-kde-ja language-pack-kde-zh-hans \
      language-pack-ko language-pack-ja language-pack-zh-hans \
 && locale-gen en_US.UTF-8 ko_KR.UTF-8 ja_JP.UTF-8 zh_CN.UTF-8 \
 && rm -rf /var/lib/apt/lists/*
RUN id ubuntu >/dev/null 2>&1 && (usermod -l user -d /home/user -m ubuntu && groupmod -n user ubuntu) || useradd -m -u 1000 -s /bin/bash user
COPY floe.deb /tmp/floe.deb
RUN apt-get update && apt-get install -y --no-install-recommends /tmp/floe.deb \
 && rm -rf /var/lib/apt/lists/* /tmp/floe.deb
