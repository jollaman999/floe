#!/usr/bin/env bash
# Usage: packaging/linux/build.sh VERSION BINARY OUTDIR [x86_64|aarch64]
# Wraps the Linux release binary of the architecture (x86_64 when not given)
# into floe_VERSION_amd64.deb and floe-VERSION-1.x86_64.rpm, or for aarch64
# floe_VERSION_arm64.deb and floe-VERSION-1.aarch64.rpm, in OUTDIR: the
# program as /usr/bin/floe, a menu entry, the icons and the AppStream entry.
# The binary goes in unchanged. Needs dpkg-deb and rpmbuild. make release
# runs it for each architecture.
set -euo pipefail

ver="${1:?usage: build.sh VERSION BINARY OUTDIR}"
ver="${ver#v}"
bin="${2:?usage: build.sh VERSION BINARY OUTDIR}"
out="${3:?usage: build.sh VERSION BINARY OUTDIR}"
arch="${4:-x86_64}"
# The architecture as Debian names it; RPM names it as Linux does.
case "$arch" in
    x86_64) debarch=amd64 ;;
    aarch64) debarch=arm64 ;;
    *) echo "bad architecture: $arch (x86_64 or aarch64)" >&2; exit 1 ;;
esac
[[ "$ver" =~ ^[0-9]+(\.[0-9]+)*$ ]] || { echo "bad version: $ver" >&2; exit 1; }
for t in dpkg-deb rpmbuild; do
    command -v "$t" >/dev/null || { echo "$t is needed to build the Linux packages" >&2; exit 1; }
done

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# The one line summary is the app's Cargo description.
summary="$(sed -n 's/^description = "\(.*\)"$/\1/p' "$root/app/Cargo.toml")"
[[ -n "$summary" ]] || { echo "no description in app/Cargo.toml" >&2; exit 1; }
description="Floe shares one mouse and keyboard between computers: move the cursor past
the edge of one screen and it carries on across the next. Text, HTML, images
and files copied on one computer can be pasted on another."
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT

# The files both packages install.
stage="$tmp/stage"
install -Dm755 "$bin" "$stage/usr/bin/floe"
install -Dm644 /dev/stdin "$stage/usr/share/applications/floe.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=Floe
Comment=Share one mouse and keyboard between computers
Exec=floe
Icon=floe
Terminal=false
Categories=Utility;
StartupWMClass=floe
EOF
# The AppStream entry, with the packages' summary and description and this
# release: the version and the date of the commit built (today when there is
# no .git).
xml() { printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'; }
date="$(git -C "$root" log -1 --format=%cs 2>/dev/null || date -u +%F)"
metainfo="$(<"$root/packaging/linux/io.github.jollaman999.floe.metainfo.xml")"
metainfo="${metainfo//@SUMMARY@/"$(xml "$summary")"}"
metainfo="${metainfo//@DESCRIPTION@/"$(xml "$description")"}"
metainfo="${metainfo//@VERSION@/"$ver"}"
metainfo="${metainfo//@DATE@/"$date"}"
install -Dm644 /dev/stdin "$stage/usr/share/metainfo/io.github.jollaman999.floe.metainfo.xml" \
    <<<"$metainfo"
for s in 16 24 32 48 64 128 256 512; do
    install -Dm644 "$root/assets/floe-$s.png" "$stage/usr/share/icons/hicolor/${s}x${s}/apps/floe.png"
done

# The libraries Floe opens as it runs rather than links: the settings and
# info windows through X11 (libX11, libX11-xcb, libXcursor, libXi,
# libxkbcommon, libxkbcommon-x11) or Wayland (libwayland-client,
# libwayland-egl, libxkbcommon), and the OpenGL they draw with through GLX
# (libGL) or EGL (libEGL). The libxkbcommon the program carries itself is for
# where it runs without a package; the licenses of that go along with it.

# Debian and Ubuntu
deb="$tmp/deb"
mkdir -p "$deb/DEBIAN"
cp -a "$stage/." "$deb/"
install -Dm644 "$root/LICENSE" "$deb/usr/share/doc/floe/copyright"
install -Dm644 "$root/THIRD-PARTY-LICENSES" "$deb/usr/share/doc/floe/THIRD-PARTY-LICENSES"
size="$(du -sk --exclude=DEBIAN "$deb" | cut -f1)"
cat > "$deb/DEBIAN/control" <<EOF
Package: floe
Version: $ver
Architecture: $debarch
Maintainer: jollaman999 <7971489+jollaman999@users.noreply.github.com>
Installed-Size: $size
Depends: libc6 (>= 2.31), libgcc-s1, libx11-6, libx11-xcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, libwayland-client0, libwayland-egl1, libgl1, libegl1
Section: utils
Priority: optional
Homepage: https://github.com/jollaman999/floe
Description: $summary
$(printf '%s\n' "$description" | sed 's/^/ /')
EOF
mkdir -p "$out"
dpkg-deb --root-owner-group -Zxz --build "$deb" "$out/floe_${ver}_${debarch}.deb" >/dev/null

# RHEL, Rocky Linux, Fedora, openSUSE and other RPM systems
cat > "$tmp/floe.spec" <<EOF
Name: floe
Version: $ver
Release: 1
Summary: $summary
License: Apache-2.0 AND MIT AND ISC AND HPND AND HPND-sell-variant AND MIT-open-group AND X11
URL: https://github.com/jollaman999/floe
Requires: glibc >= 2.31
Requires: libX11.so.6()(64bit), libX11-xcb.so.1()(64bit), libXcursor.so.1()(64bit), libXi.so.6()(64bit)
Requires: libxkbcommon.so.0()(64bit), libxkbcommon-x11.so.0()(64bit)
Requires: libwayland-client.so.0()(64bit), libwayland-egl.so.1()(64bit)
Requires: libGL.so.1()(64bit), libEGL.so.1()(64bit)
%global debug_package %{nil}
%global __os_install_post %{nil}
%define _buildhost floe-release

%description
$description

%install
cp -a "$stage/." %{buildroot}/
install -Dm644 "$root/LICENSE" %{buildroot}/usr/share/licenses/floe/LICENSE
install -Dm644 "$root/THIRD-PARTY-LICENSES" %{buildroot}/usr/share/licenses/floe/THIRD-PARTY-LICENSES

%files
/usr/bin/floe
/usr/share/applications/floe.desktop
/usr/share/metainfo/io.github.jollaman999.floe.metainfo.xml
/usr/share/icons/hicolor/*/apps/floe.png
%dir /usr/share/licenses/floe
%license /usr/share/licenses/floe/LICENSE
%license /usr/share/licenses/floe/THIRD-PARTY-LICENSES
EOF
# The architecture is given as the target: rpmbuild refuses a BuildArch this
# computer cannot build for, as an ARM64 package on x86_64.
rpmbuild -bb --quiet --target "$arch" --define "_topdir $tmp/rpm" "$tmp/floe.spec" >/dev/null
cp "$tmp/rpm/RPMS/$arch/floe-$ver-1.$arch.rpm" "$out/"
echo "$out/floe_${ver}_${debarch}.deb"
echo "$out/floe-$ver-1.$arch.rpm"
