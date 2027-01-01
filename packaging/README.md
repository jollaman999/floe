# Package-manager manifests

Manifests for installing Floe from a package manager. They describe the release
assets of https://github.com/jollaman999/floe/releases (`floe-windows-x86_64.exe`,
`floe-windows-aarch64.exe`, `floe-linux-x86_64`, `floe-linux-aarch64`,
`floe-macos-aarch64`, `floe-macos-x86_64`, `SHA256SUMS`). The release also
carries a `.deb` and an `.rpm` for each Linux architecture (see Linux packages
below).
Nothing here is submitted automatically: each target below is a separate,
manual step done by a maintainer.

| Directory | Package manager | Where it goes |
|-----------|-----------------|---------------|
| `winget/` | Windows Package Manager | pull request to `microsoft/winget-pkgs` |
| `scoop/floe.json` | Scoop | a Scoop bucket repository |
| `aur/floe-kvm-bin/` | Arch User Repository | `ssh://aur@aur.archlinux.org/floe-kvm-bin.git` |
| `homebrew/floe.rb` | Homebrew (macOS, Linux x86_64 and ARM64) | a tap repository, `homebrew-floe` |
| `linux/build.sh` | apt, dnf, zypper | the `.deb` and `.rpm` on the release itself |

The release binaries are single executables, not installers. Windows and Linux
run as is; the macOS binaries are not yet tried on a real Mac (see the main
README), so test the Homebrew formula on a Mac before publishing the tap.

## Publishing a release

`make release` ends with `make packages`, which runs `packaging/publish.sh
X.Y.Z` on this machine once the release is up. It rewrites the manifests with
`bump.sh` and commits them here, pushes the formula to the Homebrew tap and the
manifest to the Scoop bucket (their workflows install them on macOS and
Windows), opens the winget pull request (and answers its CLA bot with the
agreement) or puts the new version into the one still open, and pushes the AUR
package when the AUR takes this machine's SSH key. When `bump.sh` fails, as for
a `SHA256SUMS` without the release key's signature, it stops there and nothing
is pushed or submitted. Otherwise a step already done is skipped, and a failed
step does not stop the others: run `make packages` again to retry. The winget
pull request still needs a reviewer to merge it, and those take the oldest
first: keep one open, the oldest.

## Linux packages

`make release` runs `packaging/linux/build.sh X.Y.Z dist/floe-linux-ARCH dist ARCH`
after building the Linux programs, once for x86_64 and once for aarch64. It
wraps each program, unchanged, into `floe_X.Y.Z_amd64.deb` and
`floe-X.Y.Z-1.x86_64.rpm`, or `floe_X.Y.Z_arm64.deb` and
`floe-X.Y.Z-1.aarch64.rpm`, with `/usr/bin/floe`, a menu entry and the icons,
and the release attaches all four and lists them in `SHA256SUMS`. It needs `dpkg-deb` and `rpmbuild` on the machine that runs
`make release` (`release-check` stops early without them). Users install with
`sudo apt install ./floe_X.Y.Z_amd64.deb` or `sudo dnf install ./floe-X.Y.Z-1.x86_64.rpm`
(openSUSE: `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.x86_64.rpm`,
as the package is not signed), on ARM64 the `arm64` and `aarch64` ones, and update by installing the next release's
package the same way. There is no apt or dnf repository.

Besides glibc, both packages depend on the libraries Floe opens as it runs
rather than links, so the settings and info windows open on a minimal desktop
too: libX11, libX11-xcb, libXcursor, libXi, libxkbcommon and libxkbcommon-x11
for X11, libwayland-client and libwayland-egl for Wayland, and libGL and libEGL
for OpenGL. The `.rpm` names them by library file (`libX11.so.6()(64bit)`),
which Fedora, RHEL and openSUSE all resolve, as their package names differ. The
libxkbcommon the program carries itself (`scripts/xkb`) is for where it runs
without a package; both packages have its licenses, `THIRD-PARTY-LICENSES`.

## Bumping to a new version

After the release `vX.Y.Z` is published with its `SHA256SUMS`:

```sh
packaging/bump.sh X.Y.Z
git diff -- packaging
```

`bump.sh` downloads `SHA256SUMS` from the release and `LICENSE` from the tag,
then rewrites the versions, URLs and hashes in all four manifests. It does not
commit or submit anything. It first checks `SHA256SUMS.sig`, the release key's
signature over `SHA256SUMS`, and that the first line of `SHA256SUMS` names this
version; without both it stops with an error and changes no manifest. That needs
OpenSSL 3 (macOS' own `openssl` is LibreSSL: `brew install openssl@3`).
`packaging/bump-test.sh` tries it, and `publish.sh` after it, with a made-up
release and key and stand-ins for `curl`, `git`, `gh` and `ssh`.
It also stops if a file is missing from `SHA256SUMS`,
but for the macOS programs, without which the Homebrew formula is left as it
is, and the ARM64 programs, without which the ARM64 parts are left as they are.
The AUR `pkgrel` is reset to 1. Run it again, then redo the submission step of
each target below with the new files. If the release adds or renames an asset,
edit the manifests by hand first.

## winget

The three files in `winget/` are a manifest set (schema 1.28.0): version,
installer and default locale. The installer is `portable` (a bare `.exe`), with
the command alias `floe`, one installer for x64 and one for arm64.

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

Each hash in `InstallerSha256` is the one from `SHA256SUMS`, written in upper
case as winget does.

## Scoop

`scoop/floe.json` has `checkver: github` and an `autoupdate` block that reads the
hashes from the release's `SHA256SUMS`, for `64bit` and `arm64`. The exe is stored as `floe.exe` through the
`#/floe.exe` URL suffix.

1. The bucket is `jollaman999/scoop-floe`: copy the file to `bucket/floe.json`
   there and push.
2. Users install with `scoop bucket add floe https://github.com/jollaman999/scoop-floe`
   then `scoop install floe`.
3. After that the bucket's `Excavator` workflow or `bin/checkver.ps1 -App floe -Update`
   keeps the file current, so `bump.sh` is only needed for the copy in this repo.

`shortcuts` puts Floe in the Start menu under `Scoop Apps`, as Scoop does for
every program; Floe then makes no entry of its own. `post_install` starts Floe
once it is installed or updated, through Explorer: run from Scoop's own shell,
Floe would write its log to that console, end with it, and run as
administrator when the shell does.

Test before pushing: `scoop install ./floe.json` on Windows.

## AUR

`floe-kvm-bin` installs the prebuilt Linux binary (x86_64 or aarch64) to `/usr/bin/floe` and the license
to `/usr/share/licenses/floe-kvm-bin/`. It depends on `glibc` and `gcc-libs`, and
on the libraries the windows open as they run (`libx11`, `libxcursor`, `libxi`,
`libxkbcommon`, `libxkbcommon-x11`, `wayland`, `libglvnd`, as for the `.deb`
above); the binary needs glibc 2.31 or newer, which Arch always has. The `.SRCINFO` is kept
by hand in step with the `PKGBUILD` (`bump.sh` rewrites both).

The name `floe-bin` is taken on the AUR by another program called floe (a file
transfer tool) that also installs `/usr/bin/floe`, so this package is
`floe-kvm-bin` and conflicts with `floe`.

First submission:

```sh
git clone ssh://aur@aur.archlinux.org/floe-kvm-bin.git
cp packaging/aur/floe-kvm-bin/PKGBUILD packaging/aur/floe-kvm-bin/.SRCINFO floe-kvm-bin/
cd floe-kvm-bin
makepkg --printsrcinfo | diff - .SRCINFO    # must print nothing
makepkg -si                                 # test build and install
git add PKGBUILD .SRCINFO
git commit -m "Initial import: floe-kvm-bin 0.1.2"
git push
```

This needs an AUR account with an SSH key added. Fill in the `Maintainer:` line
of the `PKGBUILD` first. For a new version, run `bump.sh`, copy the two files
over, check the `diff` above, commit (`Update to X.Y.Z`) and push. If you change
the `PKGBUILD` without a new version, raise `pkgrel` by hand in both files.

## Homebrew

`homebrew/floe.rb` is a formula that downloads the matching macOS or Linux
binary (`on_arm`, `on_intel`) and installs it as `floe`. The
test runs `floe --version`.

1. The tap is `jollaman999/homebrew-floe`: copy the file to `Formula/floe.rb`
   there and push. Its workflow installs the formula on macOS and Linux runners, runs
   `brew test`, `floe --version` and `brew audit --strict --online`.
2. Users install with `brew install jollaman999/floe/floe`.

A formula in the main `homebrew-core` repository needs a source build and some
notability, so a tap is the route for now.
