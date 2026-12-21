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
  <img src="docs/kvm-0.2.0.gif" alt="One mouse and keyboard on a Windows computer carry on across an Ubuntu (GNOME) computer and a Kubuntu (KDE Plasma) computer chained after it: Kubuntu is added in the settings window and dragged next to Ubuntu, a layout profile is picked and put back, the cursor runs from Windows through Ubuntu to Kubuntu, a line of text is pasted on Ubuntu and an image on Kubuntu, and files are dragged from Windows across Ubuntu onto Kubuntu" width="900" />
</p>

**Floe shares one mouse and keyboard between multiple computers.** The
computer the mouse and keyboard are plugged into runs the server, and each of
the others runs a client. Move the cursor past the edge of the server's screen
and it carries on onto the screen of the computer placed there, with the
keyboard following it. Move it back and it returns. Text, HTML, images and
files copied on one computer can be pasted on another, and files can also be
dragged across.

It is made for mice that report a thousand times a second or more. Every move
of the server's mouse is passed on as it happens. Nothing between the
computers holds moves back to send them later in a batch.

The server and the client each run on:

- Windows 10 and 11.
- Linux on Wayland with GNOME 46 or newer (Ubuntu 24.04 and later) or KDE
  Plasma 6.1 or newer (the clipboard needs Plasma 6.6 on a client and 6.7 on a
  server). GNOME 45 works if you untick "Remember this selection" in its
  permission dialog. Older GNOME, such as Ubuntu 22.04, lacks the desktop
  portals Floe needs, so log in to an X11 session there ("Ubuntu on Xorg").
- Linux on wlroots desktops (Sway, Hyprland and others) through their own
  Wayland protocols, with nothing to set up. Tried on Sway, and the client on
  Hyprland.
- Linux X11 sessions (Xfce, Cinnamon, MATE and others): text, HTML, images and
  copied files go through the clipboard. Tried on virtual X displays.
- macOS: built and unit tested in CI, not yet tried on a real Mac.

A server can take several clients at once. Floe has its own protocol and does
not work with Synergy, Deskflow or Input Leap.

## The name

A floe is a flat sheet of ice drifting on the sea. Each computer is a floe.
The cursor hops from one to the next and glides on as if the ice continued,
with nothing in between to slow it down. That is what the icon shows. The name
is short, easy to type as a command, and names the one thing Floe is about:
the cursor moving freely and smoothly between machines.

## How it differs

| | Deskflow (and Synergy, built on it) | Lan Mouse | Floe |
|---|---|---|---|
| Cursor moves | TCP, in order: every move is sent as the new position, and one late packet holds up every move behind it | UDP (DTLS): every move is sent as its own packet, as a step from the last position | UDP: every move is sent as the new position, so a late or lost packet holds nothing up and the next one simply replaces it |
| A busy desktop | When more input has already arrived, the client jumps to the newest position; moves held up on the network still wait for the late packet | Every move is replayed in order, none merged; a lost packet's step is lost | When the client falls behind, it hands the desktop only the newest position (with a button held, also the positions that came with it, as many as hold the newest up by half a millisecond at most, so a stroke keeps its shape); nothing waits behind a lost packet |
| Keys, buttons | TCP, on the same connection as the moves | UDP, on the same channel as the moves, with no resend | TCP, in order, on a connection of their own beside the UDP moves, so no key is lost or repeated |
| Encryption | TLS, on by default, checking the other computer's certificate fingerprint | DTLS, always on; the receiving computer accepts only fingerprints you authorized, but the sending side does not check the receiver's certificate | Always on: only computers holding the same pairing secret connect (CPace, so a recorded connection gives nothing to guess the secret with), and the server proves itself with a key of its own, so another computer holding the secret cannot pass for it; each connection makes its own key, and keys (TCP) and cursor moves (UDP) are both encrypted with ChaCha20-Poly1305 |
| Clipboard | Text, HTML and images; on Wayland text and images only, and only when the desktop portal allows clipboard access | None (still an open item in its README) | Text, HTML and images, both ways (a server on GNOME up to 50 or KDE Plasma before 6.7 has no clipboard, as its input capture portal gives none: it cannot share its own, and what a client copies cannot be pasted on it, but still goes on to the other clients) |
| Copied passwords | Not handled (it reads none of the marks password managers and private browser windows put on a copy) | None (it shares no clipboard) | A copy a password manager marks secret, or one made in a Chrome or Firefox private window, is not sent (Chrome on macOS excepted); when the side that copied it empties its clipboard, the other side's is emptied too (KDE and GNOME may put it back, see Features) |
| Files | Not in Deskflow (the old Synergy file-transfer messages are still defined but do nothing); Synergy 4 (early access, paid tiers) adds file transfer | None | Copy and paste, or drag across the edge, between file managers; checked with SHA-256 (files dragged from a client cannot be dropped on a server on a wlroots desktop) |
| Linux on Wayland | GNOME 46+ and KDE Plasma 6.1+ through the InputCapture and RemoteDesktop portals (clipboard only from GNOME 50 and Plasma 6.7.1); no server on wlroots desktops | GNOME 45+, KDE Plasma 6.1+, Sway, Hyprland and other wlroots desktops | GNOME 45+, KDE Plasma 6.1+, and wlroots desktops such as Sway and Hyprland, server and client |
| Linux on X11 | Server and client | Receiving side only | Server and client |
| Screen layout | Screens around each other | Each client left, right, above or below | Dragged in the settings window to match how the monitors really sit, offset or of different sizes; clients can sit beside clients |
| License | GPL-2.0 (Synergy: commercial) | GPL-3.0 | Apache-2.0 |

Deskflow and Lan Mouse cells were checked against their source code (Deskflow v1.27.0, Lan Mouse v0.11.0) in December 2026; the desktop versions come from their READMEs and maintainers' posts. Synergy is the commercial build of Deskflow. The older forks Input Leap (archived in 2026) and Barrier (no longer maintained) are left out.

### Cursor latency

<p align="center"><img src="docs/latency-windows.svg" alt="Cursor latency of Floe, Deskflow and Lan Mouse from a Windows 11 server to an Ubuntu 26.04 GNOME client at 1000 Hz and 125 Hz, on a clean network and with 1% loss and 2 ms jitter" width="860" /></p>

Measured between two computers: a Windows 11 server and an Ubuntu 26.04 GNOME
(Wayland) client on the same 2.5 Gbit wired LAN, each tool with its own
builds. Both screens were 3840x2160. Floe scales a move by the ratio of the
client screen's size to the server screen's, so with equal sizes one pixel on
the server is one pixel on the client. With a 1000 Hz mouse on a clean network
the three medians are within 0.3 ms of each other, and the gap between Floe
and Lan Mouse (0.35 and 0.42 ms) is about the size of the clock-sync error.
With a 125 Hz mouse Floe has the lowest median: 0.61 ms, against 0.72 ms for
Lan Mouse and 1.81 ms for Deskflow. While the cursor moves on a Floe client,
the client wakes every millisecond, so the processor does not sink into a deep
sleep in the 8 ms between moves. On a clean network Floe also has the lowest
99th percentile at both rates (1.20 ms at 1000 Hz, 1.42 ms at 125 Hz). With 1%
loss and 2 ms jitter Floe is lowest at both rates, at the median and at the
99th percentile.

A program that hooks every mouse move of the whole system, such as
Volumouse, slows the cursor on both sides: Windows hands each move, read on the
server or put in on a client, to that hook first. On a Windows client with such
a program, a stroke drawn with a button held can lag and cut corners; closing it
brings the cursor back to speed.

## Features

- Cross at the screen edge: move the cursor past the edge you set and it
  carries on to the computer beside it. Move it back across that edge and it
  returns. While the cursor is on a client, the server's cursor stays where it
  was and all mouse and keyboard input goes to the client. A Windows client
  hides its own cursor while the cursor is on another screen.
- Screens as they really sit: in the settings window, drag each screen to
  where it sits on your desk, whether a little higher or lower, a different
  size, or half off to the side. The cursor crosses at the point that lines up
  with where it left. Going from a tall monitor to a short one, or between
  offset monitors, feels like one continuous desk.
- Several clients: use several at once, as in Synergy. Place each one beside
  the server or beside another client. Keys, buttons and the wheel go only to
  the client the cursor is on. When the cursor moves to another client,
  anything held down on the one it left is released.
- Keyboard: physical keys are sent as they are, so each computer types with
  its own keyboard layout. The Korean Han/Yeong and Hanja keys are sent too.
- Clipboard: text, HTML and images, both ways, from the moment the two
  connect. A client that connects gets what was copied last on the server or
  another client, if the server's clipboard still holds it, and can paste it
  at once (not copied files, nor a password marked secret); its own clipboard
  stays until something is copied there. What one client copies can be
  pasted on the server and on every other client. A password copied from a password manager is not shared when
  the manager marks it secret (KeePassXC, the Bitwarden desktop app and the
  password managers built into Chrome and Firefox do). Chrome and Firefox mark
  what is copied in a private window the same way, so that is not shared
  either (Chrome on macOS excepted). Until something else is copied, the same
  text is not shared even if it is copied again without the mark. If one side
  copies something and then empties the clipboard (as a password manager does
  after a while), it goes off the other side's clipboard too, unless something
  else was copied there in the meantime. KDE's Klipper puts an emptied
  clipboard back at once, so on KDE the emptied copy stays. GNOME does the
  same when Floe empties its clipboard, so a copy emptied on the other side
  stays on GNOME (one emptied on GNOME goes off the other side).
- Files and folders: copy them in one file manager and paste them in the
  other. Sending starts as soon as you copy. Files go over a separate
  connection so keys are never held up, can be as large as the receiver's free
  disk space, and are checked with SHA-256 on arrival. While the cursor is on
  a client, the server sends files at three quarters of the speed it measured
  the link at, so that the cursor and keys do not wait behind them; when the
  receiver slows down for a moment the files slow down too, then pick up
  again. With the cursor on the server they go at full speed.
  Files copied on a client go on to the other clients too, through the server
  as they reach it, so another client can paste them while they still come in.
  On Linux with FUSE a copy is on the clipboard while it is still coming in,
  so a terminal can take it too: `wl-paste -t text/uri-list` (Wayland) or
  `xclip -selection clipboard -o -t text/uri-list` (X11) prints
  `file:///run/user/<uid>/floe/stream/paste/<id>/<name>`, and `cp` from that
  path copies the file as it arrives. If `cp` stops after reading 1 MiB or
  more, the copy is called off 3 seconds later. The folder goes away once its
  files have been read and the clipboard holds something else, so Floe keeps
  that path out of KDE's clipboard history (Klipper).
- Dragging files: drag files from a file manager across the edge and drop
  them on the other screen, from the server to a client, from a client to
  the server, or from one client to another. The drag follows the cursor:
  across the server's screen to a client on its far side, or from a client
  on to the server or the next client.
- Back at once: press Scroll Lock on the server to bring the cursor straight
  back. A Mac sees a PC keyboard's Scroll Lock as F14, so press F14 there.
- Locked server: while the server is locked, or another user's session has
  its screen, the cursor comes back to the server and does not go over, so
  no one at the locked server works a client. On Windows it comes back as
  the server locks; on Linux (GNOME and KDE Plasma, which tell logind) and
  macOS at the next move or key there. A client's own lock screen still
  takes the server's mouse and keyboard.
- Remote sessions: while the computer is used through a remote session,
  Floe passes no mouse and keyboard to or from the other computers and says
  so once in a notification. It goes on by itself when the remote session
  ends. It sees Windows Remote Desktop; xrdp, an X display forwarded over
  SSH and other remote logins on Linux; and Screen Sharing or Remote
  Management on macOS. On Linux it does not see a desktop shared as it is
  (GNOME Remote Desktop, KRdp, KRFB), so input still passes while such a
  desktop is shared.
- When the connection drops: every key and button held on the client is
  released, the server takes its mouse back, and the client keeps
  reconnecting. A client also notices within a few seconds when the server
  stops answering.
- Permission once: on GNOME and KDE Plasma the client asks once for permission
  to control the desktop and remembers the answer.
- Settings window and tray icon: in eight languages, light or dark. Changes
  apply at once, without restarting. New releases are told of and installed
  from there too (see Updating below).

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

   The `.deb` and `.rpm` also install the X11 and Wayland libraries the
   settings and info windows open through. With `floe-linux-x86_64` on a
   minimal desktop, install them yourself if a window does not open, for
   example `sudo apt install libxkbcommon-x11-0` on Ubuntu.

   `SHA256SUMS` in the release lists their checksums. Use the same Floe
   version on every computer, as different versions may not connect.

   Or install it with a package manager, which puts `floe` on the path:

   | System | Command |
   |---|---|
   | macOS, Linux x86_64 ([Homebrew](https://brew.sh)) | `brew install jollaman999/floe/floe` |
   | Windows ([Scoop](https://scoop.sh)) | `scoop bucket add floe https://github.com/jollaman999/scoop-floe`, then `scoop install floe` |
   | Ubuntu, Debian (the `.deb` above) | `sudo apt install ./floe_X.Y.Z_amd64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora (the `.rpm` above) | `sudo dnf install ./floe-X.Y.Z-1.x86_64.rpm` |
   | openSUSE (the `.rpm` above) | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.x86_64.rpm` |

   Installed that way, run `floe` in place of the file names below.

2. Run it:

   - Windows: double-click the `.exe`.
   - Linux: make it executable and run it:

     ```sh
     chmod +x floe-linux-x86_64
     ./floe-linux-x86_64
     ```

     Double-clicking it in a file manager may not run it.
   - macOS: the easiest way is [Homebrew](https://brew.sh):

     ```sh
     brew install jollaman999/floe/floe
     floe
     ```

     Without Homebrew, download Floe.app, unpack it, remove the quarantine
     mark the browser put on it, and run it from a terminal:

     ```sh
     ditto -x -k floe-macos-aarch64.app.zip .
     xattr -dr com.apple.quarantine Floe.app
     ./Floe.app/Contents/MacOS/floe
     ```

     Floe is signed with its own certificate but not notarized by Apple
     (that takes an Apple Developer ID), so macOS refuses to start a download
     that carries the mark, double-clicked or not. Homebrew does not put the
     mark on what a formula downloads. On an Intel Mac the file is
     `floe-macos-x86_64.app.zip`. If Safari has already unpacked it, start at
     the `xattr` line. A file fetched with `curl` carries no mark, and
     `xattr` then says `No such xattr`, which you can ignore.

3. The settings window opens:

   - Under **This computer**, choose **Server** on the computer with the mouse
     and **Client** on each of the others.
   - **Pairing**: on the server press **New** and **Copy**, and paste it on
     each client. A pairing string made on the server also carries the
     fingerprint of the server's key.
   - On the server, **Screen layout**: drag each client's box next to the edge
     of the screen the cursor leaves through.
   - On a client, **Connection**: the server's address, and the name the
     server uses to place this screen (the host name if left empty).

   Changes are saved automatically and apply at once. As soon as there is
   enough to run (the pairing secret, plus a client's place on a server or
   the server's address on a client), Floe starts with a tray icon. Running
   the downloaded file again later starts it the same way, with the settings
   window alongside.

4. Under **Install**, press **Install**. Floe is copied into place and starts
   right away with a tray icon, and again at every login (**Start at login**
   turns that off and on). On a Windows server, installing asks once through
   UAC to let Floe through the firewall: TCP and UDP on the server's port
   (24900 unless changed in the settings), on private, domain and public
   networks alike (the rules "Floe server (TCP)" and "Floe server (UDP)").
   Installed as a client and switched to the server later, or with the port
   changed, the server asks the same way when it starts. If you decline, it
   does not ask again at every login: press **Install again** to be asked
   once more.
   On a Windows client, the first install also asks once through UAC for the
   input helper, a Floe service that lets the server's mouse and
   keyboard reach the lock screen, UAC prompts and windows run as
   administrator. The same approval lets the service and Floe take UDP,
   which brings the mouse's movements, through the firewall (the rules
   "Floe input helper (UDP)" and "Floe (UDP)"): Windows never asks to
   allow a service, and would drop them without a word. Turning the
   service off takes its rule away. If you decline, Floe runs without it, and the
   settings window says why under **Also on the lock screen and UAC prompts**, with a
   button to install it later. Untick that box (or put
   `secure_desktop = off` in the settings file) to go without it.
   On a Windows server, the first install asks the same way for the same
   service, which lets the cursor go over to a client while a window run as
   administrator, such as Task Manager, is in front: Windows keeps the mouse
   and keyboard from Floe then. The service reads them only then, and only
   while the cursor is on a client, and hands them only to Floe: a window
   of the very program the service runs (the same version), in the session
   at the console. A program running under your account can still start
   Floe and put its own code into it, and so read what is typed into
   windows run as administrator; the check keeps out only programs that do
   not go that far. After updating Floe, update the service too when the
   settings window says it is another version, or the cursor stops at the
   border again while such a window is in front.
   The server's own UAC prompts and lock and logon screens take its mouse
   and keyboard as they are. Its box on a server is **Also while a window
   run as administrator is in front**.
   On macOS, Floe goes to `~/Applications/Floe.app` (installed with
   Homebrew, it runs from where Homebrew put it) and starts at login through
   a launch agent. When macOS asks, allow Floe under System Settings >
   Privacy & Security > Accessibility, and on a server under Input
   Monitoring too; until then Floe waits, and once allowed it restarts by
   itself. Floe's icon then sits in the menu bar, and its menu shows the
   state and opens the settings window. Floe.app also asks once whether it
   may show notifications; if you allow it, the notification for a copy
   coming in has a Cancel button (installed with Homebrew, Floe is not an
   app bundle and shows notifications without one). To uninstall, run
   `~/Applications/Floe.app/Contents/MacOS/floe uninstall`, or with Homebrew
   `floe uninstall` and then `brew uninstall floe`.

   From a terminal, the same is `floe install server` or `floe install client`
   (use the downloaded file's name for `floe`; on macOS,
   `./Floe.app/Contents/MacOS/floe install client`). In Windows PowerShell 5.1,
   `> out.txt` saves nothing of what Floe prints, as Floe is a Windows program
   rather than a console one: use `| Out-File out.txt` there, or run it in cmd.

   To open the settings window again later, click the tray icon (on GNOME,
   double-click it or use the middle button; on macOS, choose Floe settings in
   its menu in the menu bar).

The desktop asks you to allow input capture on a server and remote
interaction on a client; allow it. On GNOME 46 the server is asked every time
it starts and does not share its own clipboard, because its input capture
portal offers neither. On KDE Plasma, tick "without asking next time" in that
dialog. A GNOME or KDE Plasma server then asks once more, to control the
desktop: with that, files dragged from a client can be dropped on the server,
and a KDE Plasma server presses Escape after a file drag to a client, so the
drag ends on the server too. Without it, everything else works as before.
Where such a server cannot use FUSE (fuse3 not installed, or no /dev/fuse,
as in a container), a KDE program such as Dolphin does not take
files dragged from a client that are still arriving when the drag reaches it,
as a large folder may be: it waits a second at most for them. GNOME programs
wait until they are in. On
a GNOME server, the first click back on the server after a file drag to a
client only ends that drag. In an X11 session nothing asks, as Floe uses the
X server's XInput 2 and XTEST extensions. About Floe in the tray menu shows the version, the live state and
rate, and offers updates.

## Updating

Update every computer, the server and its clients, to the same version:
different versions may not connect. A computer running another version
shows in the About Floe and settings windows, in the tray menu and in one
notification, with which side to update.

- **About Floe** in the tray menu looks for a new release and installs it.
  It installs only a release whose signature checks out.
- A running Floe also looks every 6 hours, and soon after it starts if it
  has not looked in the last hour. It tells of each new version once, in a
  notification with an **Update** button, and the tray menu gets an
  **Update to Floe X.Y.Z** entry. Under **Install** in the settings window,
  **Check for updates automatically** turns this off or sets how often:
  every hour, 6 hours, 12 hours, day or week.
- Opening a newer downloaded Floe than the one installed asks first.
  **Update** puts it in place of the installed one, and of the input helper
  when it is on, and starts it from there; **Run this time** leaves the
  installed one as it is.
- On Windows, updating Floe also updates the input helper when it is on, in
  one UAC prompt. When the helper alone is left on another version, a
  notification offers to update it.
- A Floe installed with a package manager does not update itself: the
  notification names the command instead, such as `brew upgrade floe` or
  `scoop update floe`. For a `.deb` or `.rpm`, download the new release's
  package and install it the same way as the first time.
- On macOS, a Floe that an earlier version installed as `~/.local/bin/floe`
  moves to `~/Applications/Floe.app` the first time the new one starts.
  macOS may then ask once more to allow Floe under Accessibility (and Input
  Monitoring on a server) and to show notifications.

## Settings

`floe settings`, or `floe` run without arguments, opens a settings window.
There you set the pairing secret and the address, and lay out the client
screens around the server's monitors by dragging them, Synergy style. Open it
from the tray menu. What you save applies at once to the running server or
client. The server and the client both use TCP and UDP on the port: allow
incoming traffic on the server, and outgoing traffic on the client.

Under **This computer**, **theme** shows the settings and About Floe
windows light, dark, or as the system has it (the default). On a server,
the screen layout shows each of the server's monitors, on Linux and macOS
as on Windows, and a client can sit next to any of them or next to another
client. A layout can be kept as a profile: the list at the top right of the
screen layout card switches between profiles, and the server takes the one
picked at once. **Add** makes a new profile from the layout shown, the pencil
renames the one in use, and **Remove** deletes it (the last one stays). Up to
twenty profiles can be made.

On Windows, where OpenGL 2.0 is missing, as over Remote Desktop or in a
virtual machine without a graphics driver, the windows are drawn with wgpu and
Direct3D 12 instead (its WARP software renderer where no driver is). A window left
open while the session moves between the console and a remote desktop opens
again by itself, where it was and with what was typed in it. On a Linux
desktop that offers both Wayland and X11, the windows open through the other
one where a library the first needs is missing. If no way of
drawing works, Floe says why in a message box (a notification on Linux and
macOS), with how to set it up in the settings file instead.

### The settings file

The settings window keeps everything in a text file, one `key = value` per
line (`#` starts a comment): `%APPDATA%\floe\floe.conf` on Windows, and
`~/.config/floe/floe.conf` elsewhere (`$XDG_CONFIG_HOME/floe/floe.conf`
when that is set). Every key is optional. Floe names the line of an unknown
key, a key given twice or a bad value.

| Key | Value |
|---|---|
| `role` | `server` or `client` |
| `secret` | the pairing string |
| `listen` | on a server, the address and port it takes connections on: `0.0.0.0:24900` by default |
| `server` | on a client, its server: `HOST` or `HOST:PORT` |
| `name` | on a client, the name the server places this screen by: the host name by default |
| `side`, `align`, `offset`, `server_monitor` | on a server, where a client of any name sits: `left`, `right`, `top` or `bottom`; `proportional` (default), `top`, `center` or `bottom`; pixels along that side; the number of the server's monitor |
| `client.NAME.side`, `.of`, `.align`, `.offset`, `.server_monitor` | on a server, where the client called NAME sits: as above, and `of` is `server` (default) or another client's NAME |
| `language` | `en`, `ko`, `ja`, `zh-CN`, `zh-TW`, `de`, `fr`, `es`, or `system` (default) |
| `theme` | `system` (default), `light` or `dark` |
| `notify` | `on` (default) or `off`: notifications about file copies |
| `max_copy_size` | the largest copy taken from another computer, such as `64G`, or `off` (default) |
| `secure_desktop` | `on` (default) or `off`: the Windows input helper |
| `update_check` | `on` (default) or `off`: looking for a new release |
| `update_check_every` | how often it looks: `6h` (default), or hours, days or weeks, such as `1h`, `1d` or `1w` |

Profiles of the screen layout are kept apart, in `profiles.conf` in the same
folder, in the same `key = value` lines: `profile` is the name of the profile
in use, whose layout the keys above hold (`default` when not given), and
`profile.NAME.KEY` is a layout key of another profile, as the keys above after
`profile.NAME.`, such as `profile.Home.side` or
`profile.Home.client.laptop.side`. Only the settings window reads that file.
The server takes the layout in use from `floe.conf`, which so holds no profile
key an older Floe would stop at. Profile keys a development build of Floe wrote
into `floe.conf` are moved to `profiles.conf` the first time it is read.

## How it works

<p align="center"><img src="assets/how-it-works.en.svg" alt="How Floe works: the server catches the mouse and keyboard and sends the cursor over UDP, and keys, clipboard and files over TCP, to the client" width="860" /></p>

The client connects to the server over TCP on port 24900. Both sides prove
they hold the same pairing secret without sending it, and derive keys for
this connection only. The server then signs the connection with a key of its
own, made on its first run and kept beside the settings (`server.key`). A
client accepts only the server whose key its pairing string names, so another
computer holding the secret, such as another client, cannot answer in the
server's place. A pairing string with only the secret (made on a client, or
by an earlier Floe) accepts the first server that holds the secret, and only
that server from then on (recorded in `known_servers` beside the settings).
If the server's key changes, for example when it is set up again with its
settings removed, the client stops connecting and reports that the server's
identity changed. Copy the pairing string from the server's settings window
to each client again. While the cursor is on a client, the server sends its
position over UDP to the same port number, from the address the client
connected to: on a server with more than one address (a VPN beside the local
network, say), the client's firewall still takes the positions as the answer
to the client's own keepalives. The client keeps only the newest
position it has and puts the cursor there through the system's own input API.
While a button is held, positions that came at once go in with the newest, as
many as hold it up by half a millisecond at most, so a stroke in a paint
program keeps its shape.
Keys, buttons, the wheel and the clipboard go over the TCP connection, and
copied files over a second connection beside it.

## Building

Floe is a Rust workspace (Rust 2024 edition).

```sh
make                 # build for this system: target/release/floe
make test            # run the tests
make update          # update the dependencies
make release         # build, sign and publish the release (see below)
```

`make release` publishes the release of the version in `Cargo.toml` once its
tag `vX.Y.Z` is on HEAD and pushed. It builds the Windows program in a Debian
12 container and the Linux one in a Debian 11 container, so the Linux program
runs on glibc 2.31 and newer. It takes the macOS programs that CI builds for
the tag, and signs `SHA256SUMS` (first line `# floe vX.Y.Z`) into
`SHA256SUMS.sig` with the release key (`RELEASE_SIGNING_KEY`, by default
`~/floe/floe-jolla.key`). It needs Docker, `gh`, and the release notes as
`RELEASE_NOTES=<file>`. Updates from the info window install only a release
whose signature and version line check out. `make` produces a development
build, whose updates skip the signature check, and which asks `FLOE_LATEST`
(a `file://` JSON as GitHub's latest release API gives it, its download URLs
`file://` too) instead of GitHub when it is set, to try updates without a
newer release.

On a Mac the same commands work once the Xcode command line tools are installed
(`xcode-select --install`).

The Windows program is built with the GNU toolchain, natively or from Linux:

```sh
rustup target add x86_64-pc-windows-gnu    # and mingw-w64 for the linker
cargo build --release --target x86_64-pc-windows-gnu -p floe
```

## License

Apache License 2.0. See [LICENSE](LICENSE).
