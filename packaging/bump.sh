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
# The ARM64 programs came with 0.2.1: for a release without them, the ARM64
# parts of the manifests are left as they are.
wina="" lina=""
if grep -q ' floe-windows-aarch64\.exe$' "$tmp/SHA256SUMS"; then
    wina="$(sum floe-windows-aarch64.exe)"
fi
if grep -q ' floe-linux-aarch64$' "$tmp/SHA256SUMS"; then
    lina="$(sum floe-linux-aarch64)"
fi
lic="$(sha256sum "$tmp/LICENSE" | awk '{ print $1 }')"
winu="$(printf '%s' "$win" | tr 'a-f' 'A-F')"
winau="$(printf '%s' "$wina" | tr 'a-f' 'A-F')"

dl='/download/v[0-9][^/]*/'
newdl="/download/v$ver/"

# winget: three files, all carry PackageVersion; winget writes the hash upper
# case. Each installer's url, and the hash on the line after it.
for f in "$here"/winget/*.yaml; do
    sed -E -i "s|^PackageVersion: .*|PackageVersion: $ver|" "$f"
done
winget=(-e "/floe-windows-x86_64\.exe\$/{s|$dl|$newdl|;n;s|^( *InstallerSha256: ).*|\1$winu|;}")
[ -n "$wina" ] && winget+=(-e "/floe-windows-aarch64\.exe\$/{s|$dl|$newdl|;n;s|^( *InstallerSha256: ).*|\1$winau|;}")
sed -E -i "${winget[@]}" "$here/winget/jollaman999.Floe.installer.yaml"

# Scoop: the literal urls and the hash on the line after each; the
# autoupdate block keeps \$version
scoop=(
    -e "s|^( *\"version\": \")[^\"]*|\1$ver|"
    -e "/\"url\": \"[^\"]*floe-windows-x86_64/{s|$dl|$newdl|;n;s|(\"hash\": \")[0-9a-f]{64}\"|\1$win\"|;}"
)
[ -n "$wina" ] && scoop+=(-e "/\"url\": \"[^\"]*floe-windows-aarch64/{s|$dl|$newdl|;n;s|(\"hash\": \")[0-9a-f]{64}\"|\1$wina\"|;}")
sed -E -i "${scoop[@]}" "$here/scoop/floe.json"

# AUR: pkgver, pkgrel back to 1, the two sums of each architecture (binary
# first, LICENSE second). The sources follow pkgver, so without an ARM64
# program in the release the aarch64 package keeps its old sum and fails its
# check rather than install another file.
aur=(
    -e "s|^pkgver=.*|pkgver=$ver|"
    -e "s|^pkgrel=.*|pkgrel=1|"
    -e "s|^(sha256sums_x86_64=\(')[0-9a-f]{64}'|\1$lin'|"
    -e "s|^( +')[0-9a-f]{64}'\)|\1$lic')|"
)
[ -n "$lina" ] && aur+=(-e "s|^(sha256sums_aarch64=\(')[0-9a-f]{64}'|\1$lina'|")
sed -E -i "${aur[@]}" "$here/aur/floe-kvm-bin/PKGBUILD"
awk -v ver="$ver" -v lin="$lin" -v lina="$lina" -v lic="$lic" '
    /^\tpkgver = /   { print "\tpkgver = " ver; next }
    /^\tpkgrel = /   { print "\tpkgrel = 1"; next }
    /^\tprovides = / { print "\tprovides = floe-kvm=" ver; next }
    /^\tsource_(x86_64|aarch64) = floe-kvm-bin-/ {
        a = substr($1, 8)
        print "\tsource_" a " = floe-kvm-bin-" ver "-linux-" a "::https://github.com/jollaman999/floe/releases/download/v" ver "/floe-linux-" a; next }
    /^\tsource_(x86_64|aarch64) = LICENSE-/ {
        print "\t" $1 " = LICENSE-" ver "::https://raw.githubusercontent.com/jollaman999/floe/v" ver "/LICENSE"; next }
    /^\tsha256sums_x86_64 = / { n++; print "\tsha256sums_x86_64 = " (n == 1 ? lin : lic); next }
    /^\tsha256sums_aarch64 = / { m++; print "\tsha256sums_aarch64 = " (m == 1 ? (lina == "" ? $3 : lina) : lic); next }
    { print }
' "$here/aur/floe-kvm-bin/.SRCINFO" > "$tmp/SRCINFO.new"
cat "$tmp/SRCINFO.new" > "$here/aur/floe-kvm-bin/.SRCINFO"
rm -f -- "$tmp/SRCINFO.new"

# Homebrew: urls, and the sha256 line right after each url (Homebrew reads the
# version from the url; a version line fails brew audit as redundant)
[ -z "$arm" ] && echo "no macOS programs in the release yet: the Homebrew formula is left as it is"
brew=(
    -e "/floe-linux-aarch64\"/!s|$dl|$newdl|"
    -e "/floe-macos-aarch64\"/{n;s|(sha256 \")[0-9a-f]{64}|\1$arm|;}"
    -e "/floe-macos-x86_64\"/{n;s|(sha256 \")[0-9a-f]{64}|\1$x86|;}"
    -e "/floe-linux-x86_64\"/{n;s|(sha256 \")[0-9a-f]{64}|\1$lin|;}"
)
[ -n "$lina" ] && brew+=(-e "/floe-linux-aarch64\"/{s|$dl|$newdl|;n;s|(sha256 \")[0-9a-f]{64}|\1$lina|;}")
[ -n "$arm" ] && sed -E -i "${brew[@]}" "$here/homebrew/floe.rb"

echo "bumped to $ver"
echo "  windows $win"
echo "  win-arm ${wina:-not in the release}"
echo "  linux   $lin"
echo "  lin-arm ${lina:-not in the release}"
echo "  macos-a ${arm:-not in the release yet}"
echo "  macos-x ${x86:-not in the release yet}"
echo "  LICENSE $lic"
echo "review with: git -C \"$here\" diff -- ."
