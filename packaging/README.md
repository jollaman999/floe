# Package-manager manifests

Manifests for installing Floe from a package manager. They describe the release
assets of https://github.com/jollaman999/floe/releases (`floe-windows-x86_64.exe`,
`floe-linux-x86_64`, `floe-macos-aarch64`, `floe-macos-x86_64`, `SHA256SUMS`).
Nothing here is submitted automatically: each target below is a separate,
manual step done by a maintainer.

| Directory | Package manager | Where it goes |
|-----------|-----------------|---------------|
| `winget/` | Windows Package Manager | pull request to `microsoft/winget-pkgs` |
| `scoop/floe.json` | Scoop | a Scoop bucket repository |
| `aur/floe-bin/` | Arch User Repository | `ssh://aur@aur.archlinux.org/floe-bin.git` |
| `homebrew/floe.rb` | Homebrew (macOS) | a tap repository, `homebrew-floe` |

The release binaries are single executables, not installers. Windows and Linux
run as is; the macOS binaries are not yet tried on a real Mac (see the main
README), so test the Homebrew formula on a Mac before publishing the tap.

## Bumping to a new version

After the release `vX.Y.Z` is published with its `SHA256SUMS`:

```sh
packaging/bump.sh X.Y.Z
git diff -- packaging
```

`bump.sh` downloads `SHA256SUMS` from the release and `LICENSE` from the tag,
then rewrites the versions, URLs and hashes in all four manifests. It does not
commit or submit anything. It stops if a file is missing from `SHA256SUMS`.
The AUR `pkgrel` is reset to 1. Run it again, then redo the submission step of
each target below with the new files. If the release adds or renames an asset,
edit the manifests by hand first.

## winget

The three files in `winget/` are a manifest set (schema 1.6.0): version,
installer and default locale. The installer is `portable` (a bare `.exe`), with
the command alias `floe`.

1. Fork `microsoft/winget-pkgs`.
2. Copy the three files to
   `manifests/j/jollaman999/Floe/X.Y.Z/` in the fork.
3. Validate: `winget validate --manifest <that folder>`, and optionally
   `winget install --manifest <that folder>` on a Windows machine
   (needs `winget settings --enable LocalManifestFiles`).
4. Open a pull request. Its checks download the installer and compare the hash.
   `wingetcreate` can do steps 1 to 4 for later versions:
   `wingetcreate update jollaman999.Floe --version X.Y.Z --urls <exe url> --submit`
   (this makes its own manifests; keep `winget/` in step by running `bump.sh`).

The hash in `InstallerSha256` is the one from `SHA256SUMS`, written in upper
case as winget does.

## Scoop

`scoop/floe.json` has `checkver: github` and an `autoupdate` block that reads the
hash from the release's `SHA256SUMS`. The exe is stored as `floe.exe` through the
`#/floe.exe` URL suffix.

1. Create a bucket repository (for example `jollaman999/scoop-floe`) and put
   the file at `bucket/floe.json`.
2. Users install with `scoop bucket add floe https://github.com/jollaman999/scoop-floe`
   then `scoop install floe`.
3. After that the bucket's `Excavator` workflow or `bin/checkver.ps1 -App floe -Update`
   keeps the file current, so `bump.sh` is only needed for the copy in this repo.

Test before pushing: `scoop install ./floe.json` on Windows.

## AUR

`floe-bin` installs the prebuilt Linux binary to `/usr/bin/floe` and the license
to `/usr/share/licenses/floe-bin/`. It depends on `glibc` and `gcc-libs`; the
binary needs glibc 2.35 or newer, which Arch always has. The `.SRCINFO` is kept
by hand in step with the `PKGBUILD` (`bump.sh` rewrites both).

First submission:

```sh
git clone ssh://aur@aur.archlinux.org/floe-bin.git
cp packaging/aur/floe-bin/PKGBUILD packaging/aur/floe-bin/.SRCINFO floe-bin/
cd floe-bin
makepkg --printsrcinfo | diff - .SRCINFO    # must print nothing
makepkg -si                                 # test build and install
git add PKGBUILD .SRCINFO
git commit -m "Initial import: floe-bin 0.1.1"
git push
```

This needs an AUR account with an SSH key added. Fill in the `Maintainer:` line
of the `PKGBUILD` first. For a new version, run `bump.sh`, copy the two files
over, check the `diff` above, commit (`Update to X.Y.Z`) and push. If you change
the `PKGBUILD` without a new version, raise `pkgrel` by hand in both files.

## Homebrew

`homebrew/floe.rb` is a formula with `on_arm` and `on_intel` blocks that
download the matching macOS binary and install it as `floe`. The test runs
`floe --version`.

1. Create a tap repository named `homebrew-floe` (for example
   `jollaman999/homebrew-floe`) and put the file at `Formula/floe.rb`.
2. Check it on a Mac: `brew install --build-from-source ./floe.rb`,
   `brew test floe`, `brew audit --strict --new --online floe`.
3. Users install with `brew install jollaman999/floe/floe`.

A formula in the main `homebrew-core` repository needs a source build and some
notability, so a tap is the route for now.
