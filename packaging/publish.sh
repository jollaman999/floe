#!/usr/bin/env bash
# Usage: packaging/publish.sh VERSION      (VERSION without the leading v, e.g. 0.1.3)
# Run after the release vVERSION is published (make release runs it). It
#  1. rewrites the manifests with bump.sh, commits them here and pushes,
#  2. pushes the formula to the Homebrew tap (its CI installs it on macOS),
#  3. pushes the manifest to the Scoop bucket (its CI installs it on Windows),
#  4. puts the winget manifests into this account's oldest open pull request for
#     Floe on microsoft/winget-pkgs, or opens one when there is none,
#  5. pushes the AUR package when the AUR takes this machine's SSH key.
# A step that is already done (same files, or a pull request with them) is skipped.
# When bump.sh fails (SHA256SUMS not signed by the release key, say) nothing
# else is done: the manifests are not those of this release. Any other failed
# step does not stop the others; the script exits 1 when any failed.
set -uo pipefail

ver="${1:?usage: publish.sh VERSION}"
ver="${ver#v}"
[[ "$ver" =~ ^[0-9]+(\.[0-9]+)*([-.][0-9A-Za-z.]+)?$ ]] || { echo "bad version: $ver" >&2; exit 1; }

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/.." && pwd)"
owner=jollaman999
pkg=jollaman999.Floe
GH_TOKEN="$(gh auth token -u "${GH_USER:-$owner}")" || { echo "no gh login for ${GH_USER:-$owner}" >&2; exit 1; }
export GH_TOKEN
name="$(git -C "$root" config user.name)"
email="$(git -C "$root" config user.email)"
# The SSH host of this repository's remote, so the tap and the bucket are
# pushed with the same key (an alias such as github.com-jolla included).
origin="$(git -C "$root" remote get-url origin)"
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT
failed=()
skipped=()

step() { printf '\n== %s\n' "$1"; }
fail() { echo "FAILED: $1" >&2; failed+=("$1"); }
commit_as() { git -c user.name="$name" -c user.email="$email" "$@"; }

step "manifests in this repository"
if "$here/bump.sh" "$ver"; then
    manifests=(packaging/winget packaging/scoop packaging/aur packaging/homebrew)
    if [ -n "$(git -C "$root" status --porcelain -- "${manifests[@]}")" ]; then
        git -C "$root" add -- "${manifests[@]}" &&
            commit_as -C "$root" commit -q -m "build: update the winget, Scoop, AUR and Homebrew manifests to v$ver" -- "${manifests[@]}" &&
            git -C "$root" push -q origin HEAD &&
            echo "committed and pushed" || fail "manifest commit"
    elif [ -n "$(git -C "$root" log --format=%h "origin/$(git -C "$root" rev-parse --abbrev-ref HEAD)..HEAD" -- "${manifests[@]}")" ]; then
        # Committed by a run before this one, whose push failed.
        git -C "$root" push -q origin HEAD && echo "pushed the commit made before" || fail "manifest commit"
    else
        echo "already at $ver"
    fi
else
    echo "FAILED: bump.sh, for the reason above: nothing was committed, pushed or submitted" >&2
    exit 1
fi

# push_copy REPO SRC DEST: copies SRC to DEST in REPO and pushes it if it changed.
push_copy() {
    local repo="$1" src="$2" dest="$3" dir="$tmp/$1"
    local url="${origin%/*}/$repo.git"
    git clone -q --depth 1 "$url" "$dir" || return 1
    mkdir -p "$(dirname "$dir/$dest")" && cp "$src" "$dir/$dest" || return 1
    if [ -z "$(git -C "$dir" status --porcelain)" ]; then
        echo "already at $ver"
        return 0
    fi
    git -C "$dir" add -- "$dest" &&
        commit_as -C "$dir" commit -q -m "feat: update Floe to $ver" &&
        git -C "$dir" push -q origin HEAD &&
        echo "pushed; its CI installs it: https://github.com/$owner/$repo/actions"
}

step "Homebrew tap"
if grep -q "/download/v$ver/" "$here/homebrew/floe.rb"; then
    push_copy homebrew-floe "$here/homebrew/floe.rb" Formula/floe.rb || fail "Homebrew tap"
else
    echo "skipped: the macOS programs are not in the release yet; run this again once they are"
    skipped+=("Homebrew tap")
fi

step "Scoop bucket"
push_copy scoop-floe "$here/scoop/floe.json" bucket/floe.json || fail "Scoop bucket"

winget() {
    local up=microsoft/winget-pkgs fork="$owner/winget-pkgs" dir="manifests/j/jollaman999/Floe"
    local branch="$pkg-$ver" open="" branch_open="" was="" title parent basetree tree commit
    if gh api "repos/$up/contents/$dir/$ver" --silent 2>/dev/null; then
        echo "winget-pkgs already has $ver"
        return 0
    fi
    # Reviewers take the oldest pull requests first, and a new package waits
    # for weeks: a release takes over the one that waits, where a new one
    # would start at the end of the line.
    gh pr list -R "$up" --state open --author "$owner" --search "$pkg in:title sort:created-asc" \
        --limit 1 --json url,title,headRefName,files > "$tmp/open.json" || return 1
    { read -r open; read -r branch_open; read -r was; } < <(python3 -I -c '
import json, sys
for pr in json.load(open(sys.argv[1], encoding="utf-8")):
    print(pr["url"], pr["headRefName"], pr["title"], sep="\n")' "$tmp/open.json")
    if [ -n "$open" ] && [ "${was%" $ver"}" != "$was" ]; then
        echo "already open: $open"
        return 0
    fi
    gh repo view "$fork" --json name --jq .name >/dev/null 2>&1 ||
        gh repo fork "$up" --clone=false --default-branch-only >/dev/null || return 1
    if gh api "repos/$up/contents/$dir" --silent 2>/dev/null; then
        title="Update: $pkg to $ver"
    else
        title="New package: $pkg version $ver"
    fi
    # A new branch starts from the fork's own master, however old: the pull
    # request only adds files, and bringing the fork up to date needs a token
    # with the workflow scope whenever upstream changed one of its workflows.
    if [ -n "$open" ]; then branch="$branch_open"; fi
    parent="$(gh api "repos/$fork/git/ref/heads/$([ -n "$open" ] && echo "$branch" || echo master)" --jq .object.sha)" || return 1
    basetree="$(gh api "repos/$fork/git/commits/$parent" --jq .tree.sha)" || return 1
    # The files of the version the pull request had go: it takes one version.
    python3 -I - "$here/winget" "$dir/$ver" "$basetree" "$tmp/open.json" > "$tmp/tree.json" <<'EOF' || return 1
import json, os, sys
src, dest, base, open_pr = sys.argv[1:5]
tree = [{"path": f"{dest}/{f}", "mode": "100644", "type": "blob",
         "content": open(os.path.join(src, f), encoding="utf-8").read()}
        for f in sorted(os.listdir(src)) if f.endswith(".yaml")]
new = {t["path"] for t in tree}
for pr in json.load(open(open_pr, encoding="utf-8")):
    tree += [{"path": f["path"], "mode": "100644", "type": "blob", "sha": None}
             for f in pr["files"] if f["path"] not in new]
print(json.dumps({"base_tree": base, "tree": tree}))
EOF
    tree="$(gh api "repos/$fork/git/trees" --input "$tmp/tree.json" --jq .sha)" || return 1
    commit="$(gh api "repos/$fork/git/commits" -f message="$title" -f tree="$tree" -f "parents[]=$parent" --jq .sha)" || return 1
    cat > "$tmp/body.md" <<EOF
## 📖 Description
$title.

Floe shares one mouse and keyboard between Windows, macOS and Linux computers on the same network. Move the cursor past the edge of one screen and it carries on across the next computer's. The clipboard is shared too, and files can be dragged across. It is open source (Apache-2.0).

The package is the single exe from the GitHub release, for x64 and arm64: https://github.com/$owner/floe/releases/tag/v$ver
There is no separate installer, so the manifest type is portable. Once started, Floe sets itself up from its own window: the input helper, after a UAC prompt, and starting at login.

## ✅ Checklist

- [ ] Signed the [Contributor License Agreement](https://cla.opensource.microsoft.com)
- [ ] Linked to an issue (if applicable)

## 📦 Manifest Checklist

- [x] Checked that there aren't other open [pull requests](https://github.com/microsoft/winget-pkgs/pulls) for the same manifest update/change
- [x] This PR only modifies one (1) manifest
- [ ] Validated manifest locally with \`winget validate --manifest <path>\` ([validation guide](https://github.com/microsoft/winget-pkgs/blob/master/doc/ValidationFailureGuide.md))
- [ ] Tested manifest locally with \`winget install --manifest <path>\`
- [ ] Manifest conforms to the [1.28 schema](https://github.com/microsoft/winget-pkgs/tree/master/doc/manifest/schema/1.28.0)
EOF
    if [ -n "$open" ]; then
        # The title last: it says the pull request is at this version.
        gh api -X PATCH "repos/$fork/git/refs/heads/$branch" -f sha="$commit" --silent &&
            gh api -X PATCH "repos/$up/pulls/${open##*/}" -f title="$title" -F body=@"$tmp/body.md" --silent || return 1
        echo "$open now has $ver, in place of: $was"
        return 0
    fi
    if gh api "repos/$fork/git/ref/heads/$branch" --silent 2>/dev/null; then
        gh api -X PATCH "repos/$fork/git/refs/heads/$branch" -f sha="$commit" -F force=true --silent || return 1
    else
        gh api "repos/$fork/git/refs" -f ref="refs/heads/$branch" -f sha="$commit" --silent || return 1
    fi
    local url
    url="$(gh pr create -R "$up" --head "$owner:$branch" --base master --title "$title" --body-file "$tmp/body.md")" || return 1
    echo "$url"
    # The CLA bot asks on every pull request, even after an earlier agreement.
    gh pr comment "$url" --body "@microsoft-github-policy-service agree" >/dev/null || return 1
    echo "agreed to the Microsoft CLA on it"
}

step "winget"
winget || fail "winget"

aur() {
    local dir="$tmp/aur" msg
    if ! timeout 20 ssh -n -o BatchMode=yes -o ConnectTimeout=10 aur@aur.archlinux.org help >/dev/null 2>"$tmp/aur.err"; then
        skipped+=("AUR")
        if grep -q "Permission denied" "$tmp/aur.err"; then
            echo "skipped: the AUR does not take this machine's SSH key (add it to an AUR account)"
        else
            echo "skipped: the AUR does not answer; run this again once it does: $(tail -n 1 "$tmp/aur.err")"
        fi
        return 0
    fi
    git clone -q ssh://aur@aur.archlinux.org/floe-kvm-bin.git "$dir" || return 1
    if git -C "$dir" rev-parse -q --verify HEAD >/dev/null; then msg="Update to $ver"; else msg="Initial import: floe-kvm-bin $ver"; fi
    cp "$here/aur/floe-kvm-bin/PKGBUILD" "$here/aur/floe-kvm-bin/.SRCINFO" "$dir/" || return 1
    if [ -z "$(git -C "$dir" status --porcelain)" ]; then
        echo "already at $ver"
        return 0
    fi
    git -C "$dir" add PKGBUILD .SRCINFO &&
        commit_as -C "$dir" commit -q -m "$msg" &&
        git -C "$dir" push -q origin HEAD &&
        echo "pushed floe-kvm-bin $ver"
}

step "AUR"
aur || fail "AUR"

if [ ${#failed[@]} -gt 0 ]; then
    printf '\nfailed: %s\nrun packaging/publish.sh %s again after fixing them\n' "${failed[*]}" "$ver" >&2
    exit 1
fi
if [ ${#skipped[@]} -gt 0 ]; then
    (IFS=,; printf '\nskipped, for the reasons above: %s\nthe others are at %s\n' "${skipped[*]}" "$ver")
    exit 0
fi
printf '\nall package managers are at %s\n' "$ver"
