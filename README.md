<p align="center">
  <img src="assets/floe-512.png" alt="The Floe icon: a cursor hopping from one ice floe to another" width="200" />
</p>

<h1 align="center">Floe</h1>

<p align="center">Low-latency, pixel-precise KVM built for high polling rate mice.</p>

<p align="center">English | <a href="README.ko.md">한국어</a> | <a href="README.ja.md">日本語</a> | <a href="README.zh-CN.md">简体中文</a></p>

<p align="center">
  <a href="https://github.com/jollaman999/floe/releases/latest"><img src="https://img.shields.io/github/v/release/jollaman999/floe?color=0969da" alt="Latest release" /></a>
  <a href="https://github.com/jollaman999/homebrew-floe"><img src="https://img.shields.io/badge/Homebrew-jollaman999%2Ffloe-2da44e?logo=homebrew&logoColor=white" alt="Homebrew tap" /></a>
  <a href="https://github.com/jollaman999/scoop-floe"><img src="https://img.shields.io/scoop/v/floe?bucket=https%3A%2F%2Fgithub.com%2Fjollaman999%2Fscoop-floe&label=Scoop&color=0284c7" alt="Scoop bucket" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/jollaman999/floe?color=1a7f37" alt="License" /></a>
</p>

<p align="center">
  <img src="docs/kvm.gif" alt="One mouse and keyboard on a Windows computer carry on across an Ubuntu computer: the screens are laid out in the settings window, the cursor crosses an offset edge, and text, an image and files are copied, pasted and dragged across" width="900" />
</p>

**Floe shares one mouse and keyboard between multiple computers.** The
computer the mouse and keyboard are plugged into runs the server; each of the
others runs a client. Move the cursor past the edge of the server's screen and it
carries on across the screen of the computer placed there, with the keyboard
following it; move it back and it returns. Text, HTML, images and files copied on
one computer can be pasted on another, and files can be dragged across.

It is made for mice that report a thousand times a second or more: every move
the server's mouse makes is passed on as it happens, and nothing between the
computers holds moves back to send them later in a batch.

The server and the client each run on:

- Windows 10 and 11.
- Linux on Wayland with GNOME 46 or newer (Ubuntu 24.04 and later) or KDE
  Plasma 6.1 or newer (the clipboard from Plasma 6.6 on a client and 6.7 on a
  server). GNOME 45 works if you untick "Remember this selection" in its
  permission dialog. Older GNOME, such as Ubuntu 22.04, lacks the desktop
  portals Floe needs: log in to an X11 session there ("Ubuntu on Xorg").
- Linux on wlroots desktops (Sway, Hyprland and others) through their own
  Wayland protocols, nothing to set up. Tried on Sway, and the client on Hyprland.
- Linux X11 sessions (Xfce, Cinnamon, MATE and others): text, HTML, images and
  copied files go through the clipboard. Tried on virtual X displays.
- macOS: built and unit tested in CI, not yet tried on a real Mac.

A server takes several clients at once. Floe has its own protocol and does
not work with Synergy, Deskflow or Input Leap.

## The name

A floe is a flat sheet of ice drifting on the sea. Each computer is a floe, and
the cursor hops from one to the next and glides on as if the ice went on, with
nothing in between to slow it: that is what the icon shows. The name is short,
easy to type as a command, and says the one thing Floe is about: the cursor
moving freely and smoothly across machines.

## How it differs

| | Deskflow (and Synergy, built on it) | Lan Mouse | Floe |
|---|---|---|---|
| Cursor moves | TCP, in order: every move is sent as the new position, and one late packet holds up every move behind it | UDP (DTLS): every move is sent as its own packet, as a step from the last position | UDP: every move is sent as the new position, so a late or lost packet holds nothing up and the next one simply replaces it |
| A busy desktop | When more input has already arrived, the client jumps to the newest position; moves held up on the network still wait for the late packet | Every move is replayed in order, none merged; a lost packet's step is lost | The client hands the desktop only the newest position when it falls behind; nothing waits behind a lost packet |
| Keys, buttons | TCP, on the same connection as the moves | UDP, on the same channel as the moves, with no resend | TCP, in order, on a connection of their own beside the UDP moves, so no key is lost or repeated |
| Encryption | TLS, on by default, checking the other computer's certificate fingerprint | DTLS, always on; the receiving computer accepts only fingerprints you authorized, but the sending side does not check the receiver's certificate | Always on: only computers holding the same pairing secret connect (CPace, so a recorded connection gives nothing to guess it with), and the server proves itself with a key of its own, so another computer holding the secret cannot pass for it; each connection makes its own key, and keys (TCP) and cursor moves (UDP) are both encrypted with ChaCha20-Poly1305 |
| Clipboard | Text, HTML and images; on Wayland text and images only, and only when the desktop portal allows clipboard access | None (still an open item in its README) | Text, HTML and images, both ways (a server on GNOME up to 50 cannot share its own clipboard: its input capture portal gives none) |
| Files | Not in Deskflow (the old Synergy file-transfer messages are still defined but do nothing); Synergy 4 (early access, paid tiers) adds file transfer | None | Copy and paste, or drag across the edge, between file managers; checked with SHA-256 |
| Linux on Wayland | GNOME 46+ and KDE Plasma 6.1+ through the InputCapture and RemoteDesktop portals (clipboard only from GNOME 50 and Plasma 6.7.1); no server on wlroots desktops | GNOME 45+, KDE Plasma 6.1+, Sway, Hyprland and other wlroots desktops | GNOME 45+, KDE Plasma 6.1+, and wlroots desktops such as Sway and Hyprland, server and client |
| Linux on X11 | Server and client | Receiving side only | Server and client |
| Screen layout | Screens around each other | Each client left, right, above or below | Dragged in the settings window as the monitors really sit, offset or of different sizes; clients can sit beside clients |
| License | GPL-2.0 (Synergy: commercial) | GPL-3.0 | Apache-2.0 |

Deskflow and Lan Mouse cells were checked against their source code (Deskflow v1.27.0, Lan Mouse v0.11.0) in December 2026; the desktop versions come from their READMEs and maintainers' posts. Synergy is the commercial build of Deskflow; the older forks Input Leap (archived in 2026) and Barrier (no longer maintained) are left out.

### Cursor latency

<p align="center"><img src="docs/latency-windows.svg" alt="Cursor latency of Floe, Deskflow and Lan Mouse from a Windows 11 server to an Ubuntu 26.04 GNOME client at 1000 Hz and 125 Hz, on a clean network and with 1% loss and 2 ms jitter" width="860" /></p>

Measured between two computers: a Windows 11 server and an Ubuntu 26.04 GNOME
(Wayland) client on the same 2.5 Gbit wired LAN, both screens at 3840x2160 (Floe
scales a move by the size of the client screen over the server screen's, so with
equal sizes one pixel on the server is one on the client), with each tool's own
builds. With a 1000 Hz mouse on a clean network the three medians are within
0.2 ms, and Floe and Lan Mouse (0.40 and 0.42 ms) are within the clock-sync
error of each other. With a 125 Hz mouse Floe has the lowest median (0.60 ms,
against 0.70 ms for Lan Mouse and 1.76 ms for Deskflow): while the cursor moves
on it, a Floe client wakes every millisecond, so the processor does not sink
into a deep sleep in the 8 ms between moves. With 1% loss and 2 ms jitter Floe
is lowest at both rates, at the median and at the 99th percentile.

## Features

- Cross at the screen edge: move the cursor past the edge you set and it carries
  on to the computer beside it; move it back across that edge and it returns.
  While it is on a client, the server's cursor stays where it was and all mouse
  and keyboard input goes to the client.
- Screens as they really sit: in the settings window, drag each screen to
  where it is on your desk: a little higher or lower, a different size, or
  half off to the side. The cursor crosses at the point that lines up with
  where it left, so going from a tall monitor to a short one, or between
  monitors set off from each other, feels like one continuous desk.
- Several clients: use several at once, as in Synergy. Place each beside the
  server or beside another client. Keys, buttons and the wheel go only to the
  client the cursor is on; when the cursor moves to another client, whatever
  was held down on the one it left is released.
- Keyboard: physical keys are sent as they are, so each computer types with its
  own keyboard layout. The Korean Han/Yeong and Hanja keys are sent too.
- Clipboard: text, HTML and images, both ways, from the moment the two connect.
  What one client copies can be pasted on the server and on every other client.
  A password a password manager copies is not shared when the manager marks it
  secret (KeePassXC, the Bitwarden desktop app and the password managers built
  into Chrome and Firefox do). What is copied in a Chrome or Firefox private
  window is marked the same way by the browser and is not shared either (Chrome
  on macOS excepted). Until something else is copied, the same text is not
  shared either, even when copied again without the mark. What one side
  copied and then emptied (a password manager clearing it after a while) goes
  off the other side's clipboard too, unless something else was copied there
  since. KDE's Klipper puts an emptied clipboard back at once, so on KDE
  what was emptied stays there. GNOME does the same when Floe empties its
  clipboard, so a copy emptied on the other side stays on GNOME (emptied on
  GNOME, it goes off the other side).
- Files and folders: copy them in one file manager and paste them in the
  other. Sending starts as soon as you copy, over a separate connection so keys
  are never held up, as large as the receiver has free disk space for, checked
  with SHA-256 on arrival.
  On Linux with FUSE a copy is on the clipboard while it still comes in, so a
  terminal can take it too: `wl-paste -t text/uri-list` (Wayland) or
  `xclip -selection clipboard -o -t text/uri-list` (X11) prints
  `file:///run/user/<uid>/floe/stream/paste/<id>/<name>`, and `cp` from that
  path copies the file as it comes in. Stopping `cp` after it read 1 MiB or
  more calls the copy off 3 seconds later. The folder goes once its files were
  read and the clipboard holds something else.
- Back at once: press Scroll Lock on the server to bring the cursor straight
  back. A Mac sees a PC keyboard's Scroll Lock as F14, so press F14 there.
- When the connection drops: every key and button held on the client is
  released, the server takes its mouse back, and the client keeps reconnecting.
  A client also notices within a few seconds when the server stops answering.
- Permission once: on GNOME and KDE Plasma the client asks once for permission
  to control the desktop and remembers the answer.
- Settings window and tray icon: in eight languages; changes apply at once,
  without restarting. Updates come from "About Floe" in the tray menu.

## Quick start

1. Download the program for each computer from the
   [latest release](https://github.com/jollaman999/floe/releases/latest):

   | System | File |
   |---|---|
   | Windows 10 and 11 (x86_64) | `floe-windows-x86_64.exe` |
   | Linux x86_64 (glibc 2.31 or newer) | `floe-linux-x86_64` |
   | macOS on Apple silicon | `floe-macos-aarch64.app.zip` (Floe.app) |
   | macOS on Intel | `floe-macos-x86_64.app.zip` (Floe.app) |
   | Ubuntu, Debian (x86_64) | `floe_X.Y.Z_amd64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora, openSUSE (x86_64) | `floe-X.Y.Z-1.x86_64.rpm` |

   `SHA256SUMS` in the release lists their checksums. Use the same Floe
   version on every computer: different versions may not connect.

   Or install it with a package manager, which puts `floe` on the path:

   | System | Command |
   |---|---|
   | macOS, Linux x86_64 ([Homebrew](https://brew.sh)) | `brew install jollaman999/floe/floe` |
   | Windows ([Scoop](https://scoop.sh)) | `scoop bucket add floe https://github.com/jollaman999/scoop-floe`, then `scoop install floe` |
   | Ubuntu, Debian (the `.deb` above) | `sudo apt install ./floe_X.Y.Z_amd64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora (the `.rpm` above) | `sudo dnf install ./floe-X.Y.Z-1.x86_64.rpm` |
   | openSUSE (the `.rpm` above) | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.x86_64.rpm` |

   Installed that way, run `floe` in place of the file names below. A `.deb`
   or `.rpm` install is updated by downloading the new release's package and
   installing it the same way.

2. Run it:

   - Windows: double-click the `.exe`.
   - Linux: make it executable and run it:

     ```sh
     chmod +x floe-linux-x86_64
     ./floe-linux-x86_64
     ```

     Double-clicking it in a file manager may not run programs.
   - macOS: unpack Floe.app, take away the quarantine mark a browser puts on
     a download (macOS refuses to start a program that carries it and is not
     notarized by Apple), and run it from a terminal:

     ```sh
     ditto -x -k floe-macos-aarch64.app.zip .
     xattr -dr com.apple.quarantine Floe.app
     ./Floe.app/Contents/MacOS/floe
     ```

     On an Intel Mac the file is `floe-macos-x86_64.app.zip`. Safari may have
     unpacked it already: then start at the `xattr` line. A file fetched with
     `curl` carries no such mark, and `xattr` then says `No such xattr`,
     which can be ignored. The program alone is still in the release too
     (`floe-macos-aarch64`, `floe-macos-x86_64`): `chmod +x` it, take the mark
     away with `xattr -d com.apple.quarantine` and run it the same way.
     Installed, it is put into Floe.app: the release's Floe.app of the same
     version, downloaded and checked as an update is, when it is that
     release's program (its checksum in `SHA256SUMS`); else, built from
     source say, a Floe.app made around it, which macOS does not count as
     sealed.

3. The settings window opens:

   - Under **This computer**, choose **Server** on the computer with the mouse
     and **Client** on each of the others.
   - **Pairing**: on the server press **New** and **Copy**, and paste it on
     each client. Made on the server, the pairing string also carries the
     fingerprint of the server's key.
   - On the server, **Screen layout**: drag each client's box next to the edge
     of the screen the cursor leaves through.
   - On a client, **Connection**: the server's address, and the name the server
     places its screen by (the host name when left empty).

   Changes are saved on their own and apply at once. As soon as they are
   enough to run (the pairing secret, and on a server a client's place, on a
   client the server's address), Floe starts with a tray icon. The downloaded
   file run again later starts the same way, the settings window beside it.

4. Under **Install**, press **Install**. Floe is copied to its place and starts
   right away with a tray icon, and at every login from then on (**Start at
   login** turns that off and on). On a Windows server, install asks once
   through UAC to let Floe through the firewall: TCP and UDP on the server's
   port (24900 unless the settings say otherwise), on private, domain and
   public networks alike. After changing the port, press **Install again**.
   On macOS, Floe goes to `~/Applications/Floe.app` and starts at login
   through a launch agent (`~/Library/LaunchAgents/io.github.jollaman999.floe.plist`);
   it no longer runs inside the terminal, so allow Floe itself under System
   Settings > Privacy & Security > Accessibility, and on a server Input
   Monitoring too, when macOS asks. Floe.app also asks once to show
   notifications: allowed, a copy coming in shows a Cancel button. macOS has
   no tray icon yet: open the settings window with
   `~/Applications/Floe.app/Contents/MacOS/floe settings`, and uninstall with
   `~/Applications/Floe.app/Contents/MacOS/floe uninstall`. Floe 0.1.x put
   the program at `~/.local/bin/floe`: a newer Floe moves that install into
   Floe.app when it is installed or first starts after the update, and macOS
   may then ask once more for Accessibility and notifications (the old
   `floe` entry in the Accessibility list can be removed).

   Until it is allowed, Floe waits rather than ending: a notification says
   where to allow it, and once it is allowed Floe starts again by itself.
   The macOS programs of the releases after 0.1.3 are signed with Floe's own
   certificate. From Floe.app (0.2.0 and later) an update replaces the whole
   bundle, signed the same way, so macOS keeps the permission; moving from
   the program alone of 0.1.x into Floe.app it may ask once more, as said
   above. 0.1.3 and earlier were not signed: on the first update from one of
   them macOS no longer counts the old entry, so remove `floe` from the
   Accessibility list (the − button) and allow it again.

   From a terminal the same is `floe install server` or `floe install client`
   (with the downloaded file's name for `floe`; on macOS
   `./Floe.app/Contents/MacOS/floe install client`).

   Later, click the tray icon (on GNOME: double-click, or the middle button) to
   open the settings window again.

The desktop asks to allow input capture on a server and remote interaction on
a client; allow it. On GNOME 46 the server is asked each time it starts and
does not share its own clipboard, as its input capture portal offers neither;
on KDE Plasma tick "without asking next time" in that dialog. A KDE Plasma
server also asks once for remote control: it presses Escape after a file drag
to a client, so the drag ends on the server too. In an X11 session nothing
asks: Floe uses the XInput 2 and XTEST extensions of the X server. The tray
menu's About Floe shows the version, the live state and rate, and offers
updates.

## Settings

`floe settings`, or running `floe` without arguments, opens a settings window:
the pairing secret, the address, and the client screens laid out around the
server's monitors by dragging them, Synergy style. Open it from the tray menu;
what is saved applies at once to the running server or client. The server and
the client both use TCP and UDP on the port: allow incoming on the server, and
outgoing on the client.

## How it works

<p align="center"><img src="assets/how-it-works.en.svg" alt="How Floe works: the server catches the mouse and keyboard and sends the cursor over UDP, and keys, clipboard and files over TCP, to the client" width="860" /></p>

The client connects to the server over TCP on port 24900. Both prove they hold
the same pairing secret without sending it, and derive keys for this connection
only. The server then signs the connection with a key of its own, made the
first time it runs and kept beside the settings (`server.key`), and a client
takes only the server whose key its pairing string names: another computer
holding the secret, another client say, cannot answer in the server's place.
A pairing string of the secret alone (made on a client, or by an earlier
Floe) takes the first server that holds the secret, and only that one from
then on (noted in `known_servers` beside the settings). If the server's key
changes, as when it is set up again with its settings removed, the client
stops connecting and says the server's identity changed: copy the pairing
string from the server's settings window to each client again. While the
cursor is on a client, the server sends its position over UDP
to the same port number; the client keeps only the newest one it has and puts
the cursor there through its system's own input API. Keys, buttons, the wheel
and the clipboard go over the TCP connection, and copied files over a second
one beside it.

## Building

Floe is a Rust workspace (Rust 2024 edition).

```sh
make                 # build for this system: target/release/floe
make test            # run the tests
make update          # update the dependencies
make release         # build, sign and publish the release (see below)
```

`make release` publishes the release of the version in `Cargo.toml` once its
tag `vX.Y.Z` is on HEAD and pushed. It builds the Windows program in a Debian 12
container and the Linux one in a Debian 11 container, so the Linux program runs
on glibc 2.31 and newer, takes
the macOS programs CI builds for the tag, and signs `SHA256SUMS` (first line
`# floe vX.Y.Z`) into `SHA256SUMS.sig` with the release key
(`RELEASE_SIGNING_KEY`, by default `~/floe/floe-jolla.key`). It needs Docker,
`gh` and the notes as `RELEASE_NOTES=<file>`. Updates from the info window
install only a release whose signature and version line check out; `make`
makes a development build, whose updates skip the signature.

On a Mac the same commands work once the Xcode command line tools are installed
(`xcode-select --install`).

The Windows program is built with the GNU toolchain, natively or from Linux:

```sh
rustup target add x86_64-pc-windows-gnu    # and mingw-w64 for the linker
cargo build --release --target x86_64-pc-windows-gnu -p floe
```

## License

Apache License 2.0. See [LICENSE](LICENSE).
