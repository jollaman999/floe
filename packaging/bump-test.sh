#!/usr/bin/env bash
# Usage: packaging/bump-test.sh
# Runs bump.sh on a copy of the manifests with a made-up release, signed with
# a key made here, and a curl that reads it from a folder: nothing is
# downloaded, and the manifests here stay as they are. Then runs publish.sh
# there with a PATH that has stand-ins for git, gh and ssh and not the real
# ones: they only write down how they were called.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT
mkdir -p "$tmp/repo/app/src" "$tmp/release" "$tmp/bin" "$tmp/old"
cp -R "$root/packaging" "$tmp/repo/packaging"
rel="$tmp/release"

openssl genpkey -algorithm ed25519 -out "$tmp/key.pem"
key="$(openssl pkey -in "$tmp/key.pem" -pubout -outform DER | tail -c 32 | od -An -v -tx1 | tr -s ' \n' ' ' | sed -E 's/ ([0-9a-f]{2})/ 0x\1,/g')"
printf 'pub const RELEASE_KEY: [u8; 32] = [\n%s\n];\n' "$key" > "$tmp/repo/app/src/release_sums.rs"

cat > "$tmp/bin/curl" <<'CURL'
#!/usr/bin/env bash
# curl -fsSL -o FILE URL
cp "$RELEASE/${4##*/}" "$3" 2>/dev/null || { echo "curl: (22) 404" >&2; exit 22; }
CURL
printf '#!/bin/sh\necho "unknown option" >&2\nexit 1\n' > "$tmp/old/openssl"
chmod +x "$tmp/bin/curl" "$tmp/old/openssl"

hash_of() { printf '%s' "$1" | sha256sum | cut -d' ' -f1; }
release() { # VERSION: a release signed as VERSION
    rm -f -- "$rel/SHA256SUMS" "$rel/SHA256SUMS.sig"
    echo MIT > "$rel/LICENSE"
    echo "# floe v$1" > "$rel/SHA256SUMS"
    for f in floe-windows-x86_64.exe floe-windows-aarch64.exe floe-linux-x86_64 \
        floe-linux-aarch64 floe-macos-x86_64 floe-macos-aarch64; do
        echo "$(hash_of "$f")  $f" >> "$rel/SHA256SUMS"
    done
    openssl pkeyutl -sign -inkey "$tmp/key.pem" -rawin -in "$rel/SHA256SUMS" -out "$rel/SHA256SUMS.sig"
}
state() { find "$tmp/repo/packaging" -type f -exec sha256sum {} + | sort; }
bump() { RELEASE="$rel" PATH="${1:-}$tmp/bin:$PATH" bash "$tmp/repo/packaging/bump.sh" 99.1.2 > "$tmp/out" 2>&1; }
fail() { echo "FAILED: $1" >&2; cat "$tmp/out" >&2; exit 1; }
refused() { # WHAT WORDS [PATH]: bump.sh fails saying WORDS, the manifests as before
    local before
    before="$(state)"
    if bump "${3:-}"; then fail "$1: taken"; fi
    grep -qF -- "$2" "$tmp/out" || fail "$1: another reason"
    [ "$before" = "$(state)" ] || fail "$1: a manifest was changed"
    echo "ok: $1 is refused: $(tail -n 1 "$tmp/out")"
}

release 99.1.2
sed -i "s/$(hash_of floe-linux-x86_64)/$(hash_of other)/" "$rel/SHA256SUMS"
refused "a changed SHA256SUMS" "not signed by the release key"

release 99.1.2
rm -f -- "$rel/SHA256SUMS.sig"
refused "a release without a signature" "cannot download SHA256SUMS.sig"

release 98.0.0
refused "an older release under this tag" 'signed as "# floe v98.0.0"'

release 99.1.2
refused "an openssl that cannot check it" "OpenSSL 3 is needed" "$tmp/old:"

bump || fail "a signed release"
p="$tmp/repo/packaging"
grep -qx "PackageVersion: 99.1.2" "$p/winget/jollaman999.Floe.installer.yaml" || fail "winget version"
grep -q "$(hash_of floe-windows-x86_64.exe | tr a-f A-F)" "$p/winget/jollaman999.Floe.installer.yaml" || fail "winget hash"
grep -q "$(hash_of floe-windows-aarch64.exe)" "$p/scoop/floe.json" || fail "Scoop hash"
grep -q "$(hash_of floe-linux-x86_64)" "$p/aur/floe-kvm-bin/PKGBUILD" || fail "AUR hash"
grep -q "$(hash_of floe-macos-aarch64)" "$p/homebrew/floe.rb" || fail "Homebrew hash"
echo "ok: a signed release is taken"

# Only these programs are on the PATH of publish.sh.
only="$tmp/only"
mkdir -p "$only" "$tmp/home"
for t in awk bash cat cp cut dirname grep head mkdir mktemp openssl python3 rm rmdir sed sha256sum tail timeout tr; do
    ln -s "$(command -v "$t")" "$only/$t"
done
cp "$tmp/bin/curl" "$only/curl"
cat > "$only/git" <<'GIT'
#!/usr/bin/env bash
echo "git $*" >> "$CALLS"
case " $* " in
    *" config user."*) echo tester ;;
    *" remote get-url "*) echo git@host.invalid:owner/floe.git ;;
    *" status --porcelain "*) [ -n "${COMMITTED:-}" ] || echo " M file" ;;
    *" rev-parse --abbrev-ref "*) echo main ;;
    *" log "*) echo "${COMMITTED:-}" ;;
    *" clone "*) mkdir -p "${@: -1}" ;;
esac
GIT
cat > "$only/gh" <<'GH'
#!/usr/bin/env bash
echo "gh $*" >> "$CALLS"
case "$*" in
    "auth token"*) echo token ;;
    *"/contents/"* | *"/git/ref/heads/jollaman999"*) exit 1 ;;
    "pr list"*) echo "[]" ;;
    "pr create"*) echo https://host.invalid/pr/1 ;;
    *) echo made-up ;;
esac
GH
cat > "$only/ssh" <<'SSH'
#!/usr/bin/env bash
echo "ssh $*" >> "$CALLS"
[ -z "${SSH_SAYS:-}" ] || { echo "$SSH_SAYS" >&2; exit 255; }
SSH
chmod +x "$only/git" "$only/gh" "$only/ssh"
for t in git gh ssh curl; do
    [ "$(PATH="$only" command -v "$t")" = "$only/$t" ] || fail "the stand-in for $t is not the one found"
done
publish() {
    : > "$tmp/calls"
    env -i "$@" PATH="$only" HOME="$tmp/home" RELEASE="$rel" CALLS="$tmp/calls" \
        "$only/bash" "$tmp/repo/packaging/publish.sh" 99.1.2 > "$tmp/out" 2>&1
}

rm -f -- "$rel/SHA256SUMS.sig"
code=0; publish || code=$?
[ "$code" -eq 1 ] || fail "publish.sh without a signature ended $code"
grep -q "^FAILED: bump.sh" "$tmp/out" || fail "publish.sh does not say why it stopped"
if grep -vE '^(gh auth token|git -C [^ ]+ (config user\.|remote get-url ))' "$tmp/calls" >> "$tmp/out"; then
    fail "publish.sh went on after bump.sh failed"
fi
echo "ok: publish.sh stops when bump.sh fails: 0 commits, pushes, pull requests"

release 99.1.2
publish || fail "publish.sh of a signed release"
for call in "git -C $tmp/repo push " "/homebrew-floe push " "/scoop-floe push " "gh pr create " "/aur push "; do
    grep -qF -- "$call" "$tmp/calls" || fail "publish.sh made no call \"$call\""
done
echo "ok: publish.sh goes on to every package manager after bump.sh"
grep -qE "^git .* commit .* -- packaging/" "$tmp/calls" || fail "publish.sh commits what else is staged"
grep -q "^all package managers are at 99.1.2" "$tmp/out" || fail "publish.sh does not say it is done"

publish COMMITTED=abc1234 || fail "publish.sh after a push that failed"
grep -qF -- "git -C $tmp/repo push " "$tmp/calls" || fail "the manifests committed before were not pushed"
echo "ok: publish.sh pushes the commit whose push failed before"

for says in "Permission denied (publickey)." "ssh: connect to host aur: Connection timed out"; do
    publish SSH_SAYS="$says" || fail "publish.sh without the AUR"
    grep -q "^skipped, for the reasons above: AUR$" "$tmp/out" || fail "publish.sh does not say the AUR was skipped"
    case "$says" in
        Permission*) grep -q "does not take this machine's SSH key" "$tmp/out" ;;
        *) grep -qF "does not answer; run this again once it does: $says" "$tmp/out" ;;
    esac || fail "publish.sh gives another reason: $says"
done
echo "ok: publish.sh says which package managers it skipped, and why"
