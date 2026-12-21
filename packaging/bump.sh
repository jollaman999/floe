#!/usr/bin/env bash
# Usage: packaging/bump.sh VERSION      (VERSION without the leading v, e.g. 0.1.2)
# Downloads SHA256SUMS of the release and the LICENSE at the tag, then rewrites
# the version and hashes in every manifest under packaging/. Nothing is
# committed, pushed or submitted.
set -euo pipefail

ver="${1:?usage: bump.sh VERSION}"
ver="${ver#v}"
[[ "$ver" =~ ^[0-9]+(\.[0-9]+)*([-.][0-9A-Za-z.]+)?$ ]] || { echo "bad version: $ver" >&2; exit 1; }

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo=jollaman999/floe
base="https://github.com/$repo/releases/download/v$ver"
tmp="$(mktemp -d)"
trap 'rm -f -- "$tmp/SHA256SUMS" "$tmp/LICENSE"; rmdir "$tmp"' EXIT

curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS"
curl -fsSL -o "$tmp/LICENSE" "https://raw.githubusercontent.com/$repo/v$ver/LICENSE"

sum() {
    local h
    h="$(awk -v f="$1" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")"
    [[ "$h" =~ ^[0-9a-f]{64}$ ]] || { echo "no sha256 for $1 in SHA256SUMS" >&2; exit 1; }
    printf '%s' "$h"
}
win="$(sum floe-windows-x86_64.exe)"
lin="$(sum floe-linux-x86_64)"
# The macOS programs may come to the release after the rest (its runners can
# keep a release waiting): without them the Homebrew formula stays as it is.
arm="" x86=""
if grep -q ' floe-macos-aarch64$' "$tmp/SHA256SUMS" && grep -q ' floe-macos-x86_64$' "$tmp/SHA256SUMS"; then
    arm="$(sum floe-macos-aarch64)"
    x86="$(sum floe-macos-x86_64)"
fi
lic="$(sha256sum "$tmp/LICENSE" | awk '{ print $1 }')"
winu="$(printf '%s' "$win" | tr 'a-f' 'A-F')"

dl='/download/v[0-9][^/]*/'
newdl="/download/v$ver/"

# winget: three files, all carry PackageVersion; winget writes the hash upper case
for f in "$here"/winget/*.yaml; do
    sed -E -i "s|^PackageVersion: .*|PackageVersion: $ver|" "$f"
done
sed -E -i \
    -e "s|$dl|$newdl|" \
    -e "s|^( *InstallerSha256: ).*|\1$winu|" \
    "$here/winget/jollaman999.Floe.installer.yaml"

# Scoop: the literal url and hash only; the autoupdate block keeps \$version
sed -E -i \
    -e "s|^( *\"version\": \")[^\"]*|\1$ver|" \
    -e "/\"url\": \"[^\"]*floe-windows/{s|$dl|$newdl|;}" \
    -e "s|(\"hash\": \")[0-9a-f]{64}\"|\1$win\"|" \
    "$here/scoop/floe.json"

# AUR: pkgver, pkgrel back to 1, the two sums (binary first, LICENSE second)
sed -E -i \
    -e "s|^pkgver=.*|pkgver=$ver|" \
    -e "s|^pkgrel=.*|pkgrel=1|" \
    -e "s|^(sha256sums_x86_64=\(')[0-9a-f]{64}'|\1$lin'|" \
    -e "s|^( +')[0-9a-f]{64}'\)|\1$lic')|" \
    "$here/aur/floe-kvm-bin/PKGBUILD"
awk -v ver="$ver" -v lin="$lin" -v lic="$lic" '
    /^\tpkgver = /   { print "\tpkgver = " ver; next }
    /^\tpkgrel = /   { print "\tpkgrel = 1"; next }
    /^\tprovides = / { print "\tprovides = floe-kvm=" ver; next }
    /^\tsource_x86_64 = floe-kvm-bin-/ {
        print "\tsource_x86_64 = floe-kvm-bin-" ver "-linux-x86_64::https://github.com/jollaman999/floe/releases/download/v" ver "/floe-linux-x86_64"; next }
    /^\tsource_x86_64 = LICENSE-/ {
        print "\tsource_x86_64 = LICENSE-" ver "::https://raw.githubusercontent.com/jollaman999/floe/v" ver "/LICENSE"; next }
    /^\tsha256sums_x86_64 = / { n++; print "\tsha256sums_x86_64 = " (n == 1 ? lin : lic); next }
    { print }
' "$here/aur/floe-kvm-bin/.SRCINFO" > "$tmp/SRCINFO.new"
cat "$tmp/SRCINFO.new" > "$here/aur/floe-kvm-bin/.SRCINFO"
rm -f -- "$tmp/SRCINFO.new"

# Homebrew: urls, and the sha256 line right after each url (Homebrew reads the
# version from the url; a version line fails brew audit as redundant)
[ -z "$arm" ] && echo "no macOS programs in the release yet: the Homebrew formula is left as it is"
[ -n "$arm" ] && sed -E -i \
    -e "s|$dl|$newdl|" \
    -e "/floe-macos-aarch64\"/{n;s|(sha256 \")[0-9a-f]{64}|\1$arm|;}" \
    -e "/floe-macos-x86_64\"/{n;s|(sha256 \")[0-9a-f]{64}|\1$x86|;}" \
    -e "/floe-linux-x86_64\"/{n;s|(sha256 \")[0-9a-f]{64}|\1$lin|;}" \
    "$here/homebrew/floe.rb"

echo "bumped to $ver"
echo "  windows $win"
echo "  linux   $lin"
echo "  macos-a ${arm:-not in the release yet}"
echo "  macos-x ${x86:-not in the release yet}"
echo "  LICENSE $lic"
echo "review with: git -C \"$here\" diff -- ."
