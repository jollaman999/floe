#!/bin/bash
# On the Mac: puts the floe built in TARGET (cargo's target folder, release)
# into an app bundle of its own, DIR/FloeGif.app, with an identifier of its
# own (io.github.jollaman999.floe.gif), signed ad hoc. macOS keeps the
# Accessibility permission the client needs by identifier, so the film's
# Floe does not take over, or lose, that of a Floe.app installed on the same
# Mac. Allow FloeGif under System Settings > Privacy & Security >
# Accessibility once after the first bundle; building it again keeps the
# permission only while the program is the same.
# usage: bundle.sh TARGET DIR
set -euo pipefail
target=${1:?usage: bundle.sh TARGET DIR}
dir=${2:?usage: bundle.sh TARGET DIR}
id=io.github.jollaman999.floe.gif
out=$(dirname "$(ls -t "$target"/release/build/floe*/out/Info.plist "$target"/release/build/floe/*/out/Info.plist 2>/dev/null | head -n 1)")
app=$dir/FloeGif.app
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$out/Info.plist" "$app/Contents/Info.plist"
cp "$out/floe.icns" "$app/Contents/Resources/floe.icns"
cp "$target/release/floe" "$app/Contents/MacOS/floe"
plutil -replace CFBundleIdentifier -string "$id" "$app/Contents/Info.plist"
plutil -replace CFBundleName -string FloeGif "$app/Contents/Info.plist"
plutil -replace CFBundleDisplayName -string FloeGif "$app/Contents/Info.plist" 2>/dev/null \
  || plutil -insert CFBundleDisplayName -string FloeGif "$app/Contents/Info.plist"
codesign --force --sign - --identifier "$id" "$app"
codesign -dv "$app" 2>&1 | grep -E '^(Identifier|Signature)'
