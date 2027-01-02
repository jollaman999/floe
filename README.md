<p align="center">
  <img src="assets/floe.svg" alt="The Floe icon: a cursor hopping from one ice floe to another" width="200" />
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
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/kvm-0.4.2-dark.gif" />
    <img src="docs/kvm-0.4.2.gif" alt="One mouse and keyboard on a Windows computer carry on to an Ubuntu (GNOME) computer and a Mac (macOS 26) chained after it. The Mac is added in the settings window and put next to Ubuntu, and a layout profile is picked and put back. Text copied on Windows is pasted on Ubuntu and on the Mac, a line is typed on each with the server's keyboard, an image is pasted on each, and a file is dragged onto each. Then Ubuntu gets a second monitor and the settings window draws it at once; the cursor runs across both Ubuntu monitors to the Mac and back. Ubuntu is split in the settings window so that the server sits between its two monitors, and the text, typing, image and file go to both of them and to the Mac again" width="900" />
  </picture>
</p>

**Floe shares one mouse and keyboard between computers.** Push the cursor past
the edge of the screen and it moves on to the next computer, keyboard and all.
Copy and paste, and drag files, between them.

It is made for mice that report 1000 times a second or more. Every move is
sent as it happens, never held back and batched.

Floe runs as server and client on:

- Windows 10 and 11.
- Linux on Wayland: GNOME 46+ (Ubuntu 24.04+) and KDE Plasma 6.1+. The
  clipboard needs Plasma 6.6 on a client and 6.7 on a server. GNOME 45 works
  if you untick "Remember this selection" in its permission dialog. On older
  GNOME, such as Ubuntu 22.04, log in to an X11 session ("Ubuntu on Xorg").
- Linux on wlroots desktops (Sway, Hyprland and others), with nothing to set
  up. Tried on Sway, and the client on Hyprland.
- Linux X11 sessions (Xfce, Cinnamon, MATE and others). Tried on virtual X
  displays.
- macOS on Apple silicon and Intel, as a server or a client. Tried on macOS
  15 and 26. Floe needs Accessibility, and on a server Input Monitoring too.

A server takes several clients at once. Floe has its own protocol and does
not work with Synergy, Deskflow or Input Leap.

## The name

A floe is a flat sheet of ice drifting on the sea. Think of each computer as a
floe, with the cursor gliding from one to the next as if the ice never broke.
That is what the icon shows. The name is also short and easy to type as a
command.

## How it differs

| | Floe | Deskflow | Input Leap | Lan Mouse | Mouse Without Borders | Synergy | Logitech Flow |
|---|---|---|---|---|---|---|---|
| How it works | The mouse stays on one computer, which sends its input over the network | Same | Same | Same | Same | Same | The mouse is paired with each computer and changes its wireless connection as the cursor crosses: 300 ms to over 2 seconds, by Logitech's figures |
| Windows | Yes | Yes | Yes | Yes | Yes | Yes | Yes |
| macOS | Yes | Yes | Yes | Yes | No | Yes | Yes |
| Linux on X11 | Yes | Yes | Yes | Receiving side only | No | Yes | No |
| Linux on Wayland | GNOME 45+, KDE Plasma 6.1+, wlroots | GNOME 46+, KDE Plasma 6.1+ | Yes | GNOME 45+, KDE Plasma 6.1+, wlroots | No | GNOME 46+, KDE Plasma 6.1+ | No |
| Cursor latency, 1000 Hz median: clean / 1% loss | 0.22 / 1.88 ms | 0.42 / 2.91 ms | 0.41 / 2.93 ms | 4.23 / 8.35 ms | 0.54 / 2.64 ms (between VMs, see below) | Not measured | Not measured (see below) |
| Clipboard | Text, images | Text, images | Text, images | No | Text, images | Text, images | Text, images |
| Files | Copy and paste, or drag across the edge | No | Drag, on Windows and macOS | No | One file: copy (up to 100 MB) or drag | Synergy 4 Plus and Max | Copy and paste |
| Encryption | AES-256-GCM when both CPUs have AES acceleration, ChaCha20-Poly1305 otherwise, always on | TLS 1.2+ (AES-256-GCM), on by default | TLS (AES-256-GCM), on by default | DTLS 1.2 (AES-128-GCM), always on | AES-256-GCM, always on | TLS 1.2+ (AES-256-GCM), in Synergy 3 Plus and Max | Encrypted (cipher not named) |
| How the computers know each other | Pairing secret (CPace), and the server's own key | Certificate fingerprints | Certificate fingerprints | The receiving side checks the sender's certificate fingerprint | Shared security key | Certificate fingerprints, as a code to compare on both screens | Finds the computers on the network that are paired with the same mouse |
| License, price | Apache-2.0, free | GPL-2.0, free | GPL-2.0, free | GPL-3.0, free | MIT, free (part of PowerToys) | Paid: Synergy 3 from $49, once | Free app (Logi Options+), for a Logitech mouse that supports Flow |

- Checked in January 2027 against Floe 0.5.0, Deskflow 1.27.0, Input Leap
  3.0.3, Lan Mouse 0.12.0, PowerToys 0.103 and the Synergy and Logitech
  websites, from each project's README, documentation and source. The Synergy
  column is Synergy 3 unless another version is named. Input Leap's repository
  is archived, and Synergy 4 is in early access.
- Latency is measured as in the chart below; the second number is with 1%
  loss and 2 ms jitter. The Input Leap measured is 3.0.2, in an
  earlier run under the same conditions. Synergy was not measured.
- Mouse Without Borders runs only between Windows computers, so it was measured
  between two Windows 11 virtual machines. There, at 1000 Hz, Floe had
  0.37 / 2.04 ms and Deskflow 0.83 / 3.40 ms. At 125 Hz Floe was lowest on a
  clean network (0.44 ms, Mouse Without Borders 0.79 ms), and Mouse Without
  Borders with loss (2.05 ms, Floe 2.51 ms). Compare these only with each other.
- Logitech Flow moves the mouse itself to the other computer, with Logitech's
  Easy-Switch. The network is for finding the computers, switching between them
  and what is copied. From then on the mouse talks to that computer directly, so
  the latency measured here, that of sending each move over the network, does
  not apply to it. It waits as the cursor crosses instead: the mouse leaves one
  computer and connects to the other, and the cursor stands still until it has.
  Logitech puts reconnecting at
  [over 2 seconds with Bluetooth and 300 ms with a Logi Bolt receiver](https://www.logitech.com/content/dam/logitech/en/business/pdf/logi-bolt-usb-c-receiver-whitepaper.pdf);
  it was not measured here. Flow works with up to three computers, and not on
  the sign-in screen.
- Deskflow, Input Leap and Synergy leave the choice of cipher to OpenSSL, which
  picks AES-256-GCM when both computers have TLS 1.3.
- Clipboard on Wayland: Floe needs KDE Plasma 6.6 on a client and 6.7 on a
  server, and a GNOME server up to 50 has none. Deskflow needs GNOME 50+ or
  KDE Plasma 6.7.1+, Input Leap has none, and Synergy 3 has it from 3.7.1.
- Left out, as they were not checked for every tool: whether each move of a
  1000 Hz mouse is sent on its own, and putting a client's monitors on both
  sides of the server. Floe does both.

Against Deskflow and Lan Mouse in more detail:

| | Floe | Deskflow (and Synergy, built on it) | Lan Mouse |
|---|---|---|---|
| Cursor moves | UDP, each move as the new position; a late or lost packet holds nothing up | TCP: one late packet holds up every move behind it | UDP (DTLS), each move as a step; a lost step is lost |
| Keys, buttons | TCP on a connection of their own, and UDP beside it; the first to arrive counts: a lost packet holds none up, none lost or repeated | TCP, with the moves | UDP, with the moves, no resend |
| Encryption | AES-256-GCM when both CPUs have AES acceleration, ChaCha20-Poly1305 otherwise, always on | TLS 1.2+ (AES-256-GCM), on by default | DTLS 1.2 (AES-128-GCM), always on |
| How the computers know each other | Pairing secret (CPace), and the server's own key | Certificate fingerprints | The receiver checks the sender's certificate fingerprint; the sender does not check the receiver |
| Clipboard | Text, HTML, images, both ways | Text, HTML, images; on Wayland text and images only, if the portal allows | None |
| Copied passwords | Not sent when marked secret | Not handled | None |
| Files | Copy and paste, or drag across the edge | Not in Deskflow; Synergy 4 (paid tiers) | None |
| Linux on Wayland | GNOME 45+, KDE Plasma 6.1+, wlroots, server and client | GNOME 46+, KDE Plasma 6.1+; no server on wlroots | GNOME 45+, KDE Plasma 6.1+, wlroots |
| Linux on X11 | Server and client | Server and client | Receiving side only |
| Screen layout | Dragged to match the real desk, offset or of different sizes; clients beside clients | Screens around each other | Each client left, right, above or below |
| License | Apache-2.0 | GPL-2.0 (Synergy: commercial) | GPL-3.0 |

Checked against Deskflow v1.27.0 and Lan Mouse v0.12.0 in January 2027.
Synergy is the commercial build of Deskflow.

### Cursor latency

<p align="center"><img src="docs/latency-windows.svg" alt="Cursor latency of Floe, Deskflow and Lan Mouse from a Windows 11 server to an Ubuntu 26.04 GNOME client at 1000 Hz and 125 Hz, on a clean network and with 1% loss and 2 ms jitter" width="860" /></p>

Measured from a Windows 11 server to an Ubuntu 26.04 GNOME (Wayland) client
on a 2.5 Gbit wired LAN. Floe is lowest at both the median and the 99th
percentile in all four cases. Lan Mouse 0.12.0 reads the mouse as raw input,
which Windows 11 hands to a program in the background at most 125 times a
second: with a 1000 Hz mouse its cursor moved every 8 ms.

## Features

- Cross at the screen edge, and back. Scroll Lock on the server brings the
  cursor straight back (F14 on a Mac).
- If the cursor crosses when you do not mean it to, have it cross only while a
  key is held (Ctrl, Alt, Shift or a combination of your own), or only by
  hotkey. A hotkey can also take the cursor to the next screen.
- Lay out the screens as they sit on your desk: higher, lower, a different
  size or half off to the side. The cursor crosses where the edges line up.
- Several clients at once, each beside the server or beside another client.
- A client with several monitors can sit on both sides of the server: put its
  left monitor to the server's left and its right one to the right, as on
  your desk.
- Physical keys are sent as they are, so each computer types with its own
  keyboard layout. The Korean Han/Yeong and Hanja keys work too; on a Mac
  client, Han/Yeong switches between a Korean input source (add one under
  System Settings > Keyboard > Input Sources) and the Latin one, and Hanja
  shows the Hanja choices as Option-Return does.
- Clipboard: text, HTML and images, both ways. A password that a password
  manager marks secret (KeePassXC, Bitwarden desktop, the Chrome and Firefox
  password managers) is not sent, nor a copy made in a Chrome or Firefox
  private window. When the side that copied it empties its clipboard, the
  other side's is emptied too.
- Files and folders: copy and paste them between file managers, or drag them
  across the edge, between any two computers. Any size the receiver has room
  for, checked with SHA-256. They keep the time they were last modified and,
  between Linux and macOS, the permission to run them.
- While the server is locked, the cursor stays on it.
- While a computer is used through a remote session (Remote Desktop, xrdp, SSH
  X forwarding, macOS Screen Sharing), Floe pauses and says so once.
- If the connection drops, held keys and buttons are released and the client
  reconnects.
- Settings window and tray icon in eight languages, light or dark. Changes
  apply at once.

## Quick start

1. Download the program for each computer from the
   [latest release](https://github.com/jollaman999/floe/releases/latest):

   | System | File |
   |---|---|
   | Windows 10 and 11 (x86_64) | `floe-windows-x86_64.exe` |
   | Linux x86_64 (glibc 2.31 or newer) | `floe-linux-x86_64` |
   | Windows 11 on Arm (ARM64) | `floe-windows-aarch64.exe` |
   | Linux ARM64 (glibc 2.31 or newer) | `floe-linux-aarch64` |
   | macOS on Apple silicon | `floe-macos-aarch64.app.zip` (Floe.app) |
   | macOS on Intel | `floe-macos-x86_64.app.zip` (Floe.app) |
   | Ubuntu, Debian (x86_64) | `floe_X.Y.Z_amd64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora, openSUSE (x86_64) | `floe-X.Y.Z-1.x86_64.rpm` |
   | Ubuntu, Debian (ARM64) | `floe_X.Y.Z_arm64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora, openSUSE (ARM64) | `floe-X.Y.Z-1.aarch64.rpm` |

   Use the same Floe version on every computer. `SHA256SUMS` in the release
   lists the checksums.

   On Linux, if a window does not open with `floe-linux-x86_64` (or
   `floe-linux-aarch64`) on a minimal desktop, install the X11 and OpenGL
   libraries, for example
   `sudo apt install libx11-xcb1 libxcursor1 libxi6 libgl1 libegl1` on Ubuntu.
   libxkbcommon and libxkbcommon-x11 are not needed: Floe carries its own for
   systems without them. The `.deb` and `.rpm` bring all of them along.

   Or install it with a package manager, then run `floe` in place of the file
   names below:

   | System | Command |
   |---|---|
   | macOS, Linux x86_64 and ARM64 ([Homebrew](https://brew.sh)) | `brew install jollaman999/floe/floe` |
   | Windows ([Scoop](https://scoop.sh)) | `scoop bucket add floe https://github.com/jollaman999/scoop-floe`, then `scoop install floe` |
   | Ubuntu, Debian (the `.deb` above) | `sudo apt install ./floe_X.Y.Z_amd64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora (the `.rpm` above) | `sudo dnf install ./floe-X.Y.Z-1.x86_64.rpm` |
   | openSUSE (the `.rpm` above) | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.x86_64.rpm` |
   | Ubuntu, Debian on ARM64 | `sudo apt install ./floe_X.Y.Z_arm64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora on ARM64 | `sudo dnf install ./floe-X.Y.Z-1.aarch64.rpm` |
   | openSUSE on ARM64 | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.aarch64.rpm` |

2. Run it:

   - Windows: double-click the `.exe`. With Scoop there is nothing to run: Floe
     starts once it is installed, and is in the Start menu under **Scoop Apps**.
   - Linux: make it executable and run it from a terminal (double-clicking it
     in a file manager may not work):

     ```sh
     chmod +x floe-linux-x86_64
     ./floe-linux-x86_64
     ```

   - macOS: the easiest way is [Homebrew](https://brew.sh):

     ```sh
     brew install jollaman999/floe/floe
     floe
     ```

     Without Homebrew, unpack Floe.app, remove the quarantine mark the browser
     put on it, and run it from a terminal:

     ```sh
     ditto -x -k floe-macos-aarch64.app.zip .
     xattr -dr com.apple.quarantine Floe.app
     ./Floe.app/Contents/MacOS/floe
     ```

     - Floe is signed but not notarized by Apple (that takes an Apple
       Developer ID), so macOS will not start it with the mark on, even with a
       double-click. Homebrew does not add the mark.
     - On an Intel Mac the file is `floe-macos-x86_64.app.zip`.
     - If Safari has already unpacked it, start at the `xattr` line.
     - A file fetched with `curl` has no mark; ignore `No such xattr`.

3. The settings window opens:

   - On the **Connection** tab, choose **Server** on the computer with the
     mouse and **Client** on the others.
   - **Pairing**, on the same tab: on the server press **New** and **Copy**,
     and paste it on each client.
   - On a client, also enter the server's address there, and a name for this
     screen (the host name if left empty).
   - On the server, the **Screens** tab: drag each client's box next to the
     edge the cursor should leave through.

   Changes are saved and apply at once. Once the needed values are in, Floe
   starts with a tray icon.

4. On the **Program** tab, press **Install**. Floe is copied into place, starts
   right away and again at every login (**Start at login** turns that off).
   It may ask for more:

   - Windows server: UAC asks once to let Floe through the firewall, and once
     for the input helper, which lets the cursor go to a client even while a
     window run as administrator is in front.
   - Windows client: UAC asks once for the input helper, which lets the
     server's mouse and keyboard reach the lock screen, UAC prompts and
     windows run as administrator. Floe works without it, and you can install
     it later from the settings window.
   - macOS: allow Floe under System Settings > Privacy & Security >
     Accessibility, and on a server under Input Monitoring too. On macOS 15
     and later, also allow Floe when macOS asks to find devices on the local
     network (Privacy & Security > Local Network); without it Floe cannot
     connect.
   - macOS server with the firewall on: macOS asks once for an administrator
     password to let Floe in.

   A Floe from Scoop or winget has no **Install** button. Opened from the Start
   menu or with `floe`, it asks for the input helper in the same way, unless
   that was declined before. To have it start at every login, turn on **Start at
   login** on the **Program** tab.

   From a terminal, `floe install server` or `floe install client` does the
   same (use the downloaded file's name for `floe`).

   To open the settings window again, click the tray icon (on GNOME,
   double-click it or use the middle button; on macOS, choose Floe settings in
   its menu in the menu bar). About Floe in the tray menu shows the version,
   the live state and rate, and offers updates.

   <details>
   <summary>Details</summary>

   **Windows server, firewall**

   - The rules "Floe server (TCP)" and "Floe server (UDP)" allow TCP and UDP
     on the server's port (24900 unless changed), on private, domain and
     public networks.
   - Each time the server starts, it checks that these rules are there, turned
     on, allow the port and name the program it runs as, and that no rule
     blocks that program (Windows makes such a rule when its own "allow
     access" prompt for Floe is cancelled). If not (a client switched to
     server, the port changed, the rules removed, Floe updated into another
     folder), UAC asks again; approving makes the rules again and removes
     the blocking ones.
   - Declined, the server runs without them and asks again at its next start
     (the next login, or Floe started again).

   **Windows client, input helper**

   - The same approval adds the firewall rules "Floe input helper (UDP)" and
     "Floe (UDP)", for the cursor moves. Windows drops them without asking
     otherwise. Turning the helper off removes the rules.
   - While it runs, it puts in all of the server's mouse and keyboard input,
     so nothing pauses when a window run as administrator opens or closes.
     Files you drag, and the clipboard, stay with Floe in your account. While
     a window run as administrator is in front, the helper presses and lets go
     of the button of such a drag, so that the files drop on your other windows
     and the desktop, though not on that window. This needs 0.5.0 on both
     computers, and Floe's program under the name it was downloaded or
     installed with. If the helper stops or hangs, Floe takes the input over,
     with the keys and clicks the helper left out just before. What you typed
     in a window run as administrator waits about a second for the next helper
     instead.
   - After you sign in, it takes the input on your desktop until Floe in your
     account has started, which Windows does some seconds later, for a minute at
     the most. Only where Floe is set to start at login.
   - It keeps its own copy of the server's address, the pairing string and this
     client's name. When you change one in the settings window, or switch
     between client and server, UAC asks once to give it the new ones.
     Declined, the **Program** tab says that the helper still has the old
     settings, with a button to try again.
   - The helper has a key that only Windows and administrators can read, and
     proves to the server with it that it is the helper. The server remembers
     the helper of each Windows client by that key from the first time it
     connects. While that helper is connected, what you type on the lock screen,
     at a UAC prompt or in a window run as administrator goes to it alone, not
     to another program that connects under the client's name. This needs 0.5.0
     on both computers. Turning the helper off has the server forget the key.
     After Windows was installed again the helper has a new key, which the
     server does not take: the **Program** tab says so, and **Forget** beside
     that client in the server's settings window lets the new one in.
   - Declined, the **Program** tab of the settings window says why under
     **Also on the lock screen and UAC prompts**, with a button to install it
     later.
   - To go without it, turn that switch off, or put `secure_desktop = off` in the
     settings file.

   **Windows server, input helper**

   - Its switch, on the **Program** tab of the settings window, is **Also
     while a window run as administrator is in front**.
   - The server's own UAC prompts and lock and logon screens take its mouse
     and keyboard as before.
   - After updating Floe, if the settings window says the helper is another
     version, update it too. Otherwise the cursor stops at the border again
     while such a window is in front.

   **macOS**

   - Floe goes to `~/Applications/Floe.app` (with Homebrew, it stays where
     Homebrew put it) and starts at login through a launch agent.
   - Until you allow it, Floe waits. Once allowed, it restarts by itself and
     its icon appears in the menu bar.
   - Floe.app also asks once to show notifications. Allowed, the notification
     for an incoming copy gets a Cancel button. Floe installed with Homebrew
     is not an app bundle and shows no such button.
   - Server, firewall: Floe is added to the allowed apps under System
     Settings > Network > Firewall > Options. Each time the server starts, it
     checks that the firewall, when on, lets Floe in. If not (a client
     switched to server, the firewall turned on later, Floe removed from the
     list or set to block there, as declining macOS's own "accept incoming
     connections" prompt does, Floe updated into another folder), macOS asks
     for the administrator password again. Declined, the server runs without
     it and asks again at its next start (the next login, or Floe started
     again). If **Block all incoming connections** is on there, Floe does not
     ask and clients cannot connect: turn it off.
   - To uninstall: `~/Applications/Floe.app/Contents/MacOS/floe uninstall`.
     With Homebrew, `floe uninstall` and then `brew uninstall floe`. Floe
     stays in the firewall's allowed apps: remove it there.

   **Terminal**

   - On macOS: `./Floe.app/Contents/MacOS/floe install client`.
   - In Windows PowerShell 5.1, `> out.txt` saves nothing, as Floe is not a
     console program. Use `| Out-File out.txt`, or run it in cmd.

   </details>

On Linux with GNOME or KDE Plasma (Wayland), the desktop asks the server to
allow input capture and the client to allow remote interaction: allow it. To
drop files on the server, also allow the remote control the server asks for
next. An X11 session asks nothing.

<details>
<summary>Details</summary>

- GNOME 46 asks the server at every start, and the server does not share its
  own clipboard: GNOME 46's input capture portal offers neither.
- If you stop input capture on the desktop while the server runs, the tray
  shows why, and the server asks again when a client next connects, 30 seconds
  later at the earliest. Each refusal makes that wait longer, up to an hour. A
  desktop that remembers the permission may not ask.
- On KDE Plasma, tick "without asking next time" in that dialog. A client on
  GNOME or KDE Plasma asks once and remembers the answer.
- Remote control on the server is asked once. With it, files dragged from a
  client can be dropped on the server, and a GNOME or KDE Plasma server
  presses Escape after a file drag to a client so the drag ends there too.
  Without it, the first click back on the server after such a drag does
  nothing, and everything else works. If the desktop ends it while the server
  runs, the next file drag opens it again; a desktop that does not remember
  the permission asks then.
- Without FUSE on such a server (fuse3 not installed, or no /dev/fuse as in a
  container), a KDE program such as Dolphin does not take files from a client
  that are still arriving, as with a large folder: it waits a second at most.
  GNOME programs wait.
- On a GNOME client, programs get about 1000 moves a second from a faster
  mouse, each time the newest. GNOME takes a program that is busy and gets
  more of them for one that hangs, and drops the clicks on it.

</details>

## Updating

Update the server and every client to the same version: different versions
may not connect. The About Floe and settings windows, the tray menu and a
notification say which side is behind.

- **About Floe** in the tray menu, and the **Updates** tab of the settings
  window, show the version, look for a new release and install it. The tab
  also lists what changed. Only a release whose signature checks out is
  installed.
- A running Floe also looks every 6 hours, and soon after it starts if it has
  not looked in the last hour. A new version shows a notification with an
  **Update** button and an **Update to Floe X.Y.Z** entry in the tray menu.
  **Check for updates automatically**, on the **Updates** tab, turns this off
  or sets how often: every hour, 6 hours, 12 hours, day or week.
- Opening a newer downloaded Floe asks first. **Update** replaces the
  installed one (and the input helper, if on) and starts it; **Run this time**
  leaves the installed one alone.
- However it was updated, Floe says so once in a notification when the new
  version starts.
- On Windows, the input helper is updated with Floe in one UAC prompt. After
  `scoop update` or `winget upgrade`, UAC asks for it as the new Floe starts,
  once per version. If the helper alone is left behind, a notification offers
  to update it.
- A Floe from the `.deb` or `.rpm` updates itself too: it downloads the new
  release's package and installs it with `apt-get`, `dnf` or `zypper`, after
  asking for the administrator password (pkexec). If that cannot go (no
  pkexec, the prompt is cancelled, or the install fails), the message gives
  the command that installs the downloaded package by hand.
- A Floe from Homebrew, Scoop, winget or the AUR does not update itself. The
  notification gives the command instead, such as `brew upgrade floe`,
  `scoop update floe` or `yay -Syu floe-kvm-bin`. Scoop does not update a
  program that runs: quit Floe in its tray menu first. Scoop starts it again
  after the update.
- On macOS, a Floe an earlier version put at `~/.local/bin/floe` moves to
  `~/Applications/Floe.app` the first time the new one starts. macOS may ask
  again for Accessibility (and Input Monitoring on a server) and
  notifications.

## Settings

`floe settings`, or `floe` with no arguments, opens the settings window. It
is also in the tray menu. Saved changes apply at once.

The settings are on tabs. A red dot on a tab says that something there needs a
look: a new version, or on Windows an input helper that is off, of another
version or still on the settings from before a change.

- **Connection**: server or client, the pairing secret and the address. The
  server and client both use TCP and UDP on the port: allow incoming traffic
  on the server, and outgoing traffic on the client.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-connection-0.4.2-dark.gif" />
    <img src="docs/settings-connection-0.4.2.gif" alt="The Connection tab: the pairing secret is shown, copied and hidden again" width="480" />
  </picture>

- **Screens**, on a server: each of the server's monitors, with the
  clients dragged around them or beside each other. A client that has
  connected once is drawn as its monitors are, each with its number and size,
  on one plate with the client's name; while it is not connected, it is drawn
  faded with the monitors it had last and marked "not connected". With many
  screens, the arrows at the corner of the layout open it in a larger window
  of its own; what is moved in one window moves in the other. Right-click a client to put the server between
  its monitors, one part on each side of the server (left and right, or above
  and below: whichever way its monitors can be cut; **split** below the layout
  does the same), to rename it, to change the side it is on or the monitor it
  is next to, or to remove it. A way that has no room is shown faded, with
  what is there. Right-click one of this computer's monitors, or an empty
  spot, to add a client there.
  The list of layout profiles above it switches them, and the server takes
  the one picked at once. **Add** makes one from the layout shown, **Edit
  name** renames the one in use, and **Remove** deletes it (the last one
  stays). Up to twenty.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-screens-0.4.2-dark.gif" />
    <img src="docs/settings-screens-0.4.2.gif" alt="The Screens tab: the Ubuntu screen is dragged from the right of this computer to its left, and a client named macos is added" width="480" />
  </picture>

- **Switching**, on a server: whether the cursor crosses at an edge right
  away, only while a key is held (Ctrl, Alt, Shift or a combination of your
  own) or only by hotkey, and the hotkey to the next screen. To set a
  combination, click it and press the keys; Esc cancels.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-switching-0.4.2-dark.gif" />
    <img src="docs/settings-switching-0.4.2.gif" alt="The Switching tab: the cursor crosses with a key held, Shift is picked, then by hotkey only, and Ctrl+Alt+N is set as the hotkey" width="480" />
  </picture>

- **Files**, on a client **Input & files**: notifications and the largest copy
  to receive, and on a client the direction of the wheel.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-files-0.4.2-dark.gif" />
    <img src="docs/settings-files-0.4.2.gif" alt="The Files tab: notifications are turned off and on, and the largest copy to receive is set to 8G" width="480" />
  </picture>

- **Program**: language, theme (light, dark or as the system has it),
  installing, start at login and the input helper on Windows.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-program-0.4.2-dark.gif" />
    <img src="docs/settings-program-0.4.2.gif" alt="The Program tab: the list of languages opens, and the theme is switched and put back" width="480" />
  </picture>

- **Updates**: the version, what changed in a new one and the button to
  install it, and how often to check.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-updates-0.4.2-dark.gif" />
    <img src="docs/settings-updates-0.4.2.gif" alt="The Updates tab: Floe checks for a new version, the automatic check is turned off and on, and the list of how often to check opens" width="480" />
  </picture>

### The settings file

Everything is kept in a text file, one `key = value` per line (`#` starts a
comment): `%APPDATA%\floe\floe.conf` on Windows, and
`~/.config/floe/floe.conf` elsewhere (`$XDG_CONFIG_HOME/floe/floe.conf` when
that is set). Every key is optional. Floe names the line of an unknown key, a
key given twice or a bad value.

| Key | Value |
|---|---|
| `role` | `server` or `client` |
| `secret` | the pairing string |
| `listen` | on a server, the address and port it takes connections on: `0.0.0.0:24900` by default |
| `server` | on a client, its server: `HOST` or `HOST:PORT` |
| `name` | on a client, the name the server places this screen by: the host name by default |
| `side`, `align`, `offset`, `server_monitor` | on a server, where a client of any name sits: `left`, `right`, `top` or `bottom`; `proportional` (default), `top`, `center` or `bottom`; pixels along that side; the number of the server's monitor, 0 for the first (the settings window shows it as Monitor 1). Do not let two Windows PCs share it: the first whose input helper connects keeps it, and the other is turned away. Give each its name below |
| `client.NAME.side`, `.of`, `.align`, `.offset`, `.server_monitor` | on a server, where the client called NAME sits: as above, and `of` is `server` (default) or another client's NAME |
| `split`, `client.NAME.split` | on a server, puts the server between the client's monitors: they are cut in two at the Nth place (1 to 15) from the left, or from the top for `top` and `bottom`, where no monitor is crossed, and one part sits on each side of the server. With monitors that cannot be cut there (one monitor left) the whole screen sits on `side`. Not with `of` set to another client |
| `language` | `en`, `ko`, `ja`, `zh-CN`, `zh-TW`, `de`, `fr`, `es`, or `system` (default) |
| `theme` | `system` (default), `light` or `dark` |
| `notify` | `on` (default) or `off`: notifications about file copies |
| `max_copy_size` | the largest copy taken from another computer, such as `64G`, or `off` (default) |
| `secure_desktop` | `on` (default) or `off`: the Windows input helper |
| `update_check` | `on` (default) or `off`: looking for a new release |
| `update_check_every` | how often it looks: `6h` (default), or hours, days or weeks, such as `1h`, `1d` or `1w` |
| `swap_control_command` | on a macOS client, `on` or `off` (default): the server's Ctrl keys act as Command and its Windows keys as Control, so Ctrl+C and Ctrl+V copy and paste |
| `reverse_wheel` | on a client, `on` or `off` (default): the wheel scrolls the other way, up and down and left and right |
| `cross` | on a server, how the cursor leaves its screen at an edge: `free` (default), `held`, only while the `cross_keys` are held, or `hotkey`, not at the edges at all, only with `next_screen_hotkey`. With `held` it comes back to the server without any key |
| `cross_keys` | on a server, the keys to hold with `cross = held`: `ctrl` (default), `alt`, `shift`, `meta` (the Windows or Command key) or several, such as `ctrl+shift` or `ctrl+space`. What is held to cross is not typed on the client |
| `next_screen_hotkey` | on a server, takes the cursor to the middle of the next connected screen, and from the last one back to the server: such as `ctrl+alt+n`, or `off` (default). It works with any `cross` |

Layout profiles are kept in `profiles.conf` in the same folder. `profile` is
the name of the one in use (`default` when not given), and
`profile.NAME.KEY` is a layout key of another profile, such as
`profile.Home.side` or `profile.Home.client.laptop.side`.

`floe server` and `floe client` also take the main keys as options
(`floe --help` lists them). To give the pairing string this way, keep it in a
file only you can read and pass `--secret-file FILE`, or `--secret-file -` to
read it from standard input. Avoid `--secret`: what you type after it shows up
in the process list, where other users of the computer may see it.

## Known limits

- A program that hooks every mouse move of the whole system slows the
  cursor on both sides. On a Windows client, a stroke
  drawn with a button held can lag and cut corners. Closing it fixes that.
- A server on GNOME up to 50 or KDE Plasma before 6.7 has no clipboard: it
  cannot share its own, and what a client copies cannot be pasted on it. It
  still goes on to the other clients.
- KDE's Klipper puts an emptied clipboard back, so on KDE an emptied copy
  stays. GNOME does the same when Floe empties its clipboard.
- A copy made in a Chrome private window on macOS is not marked, so it is
  sent.
- Files dragged from a client cannot be dropped on a server on a wlroots
  desktop, nor on a Windows server if a window run as administrator is in
  front as they come over.
- On a Wayland server, `cross = held` and `next_screen_hotkey` reach as far as
  the desktop lets them. On GNOME `held` does not work, as it does not tell
  which keys are held: the cursor then does not leave at the edges. On KDE
  Plasma it works with Ctrl, Alt, Shift and Meta alone. The hotkey needs
  GNOME 48+ or KDE Plasma, which ask once whether to allow it, and a
  combination the desktop does not use itself (GNOME has Ctrl+Alt+Right). On
  wlroots desktops it works only while the cursor is on a client.
- On Linux, a desktop shared as it is (GNOME Remote Desktop, KRdp, KRFB) is
  not seen as a remote session, so input still passes while it is shared.

## How it works

<p align="center"><img src="assets/how-it-works.en.svg" alt="How Floe works: the server catches the mouse and keyboard and sends the cursor over UDP, keys over both UDP and TCP, and the clipboard and files over TCP, to the client" width="860" /></p>

- **Pairing.** The client connects to the server over TCP on port 24900. Both
  prove they hold the same pairing secret without sending it (CPace), and
  make keys for this connection only. Everything after that is encrypted: with
  AES-256-GCM when the processors of both computers have instructions for it,
  which is faster, and with ChaCha20-Poly1305 otherwise. Floe chooses on its
  own, and the log says which one a connection uses.
- **Server identity.** The server signs each connection with its own key,
  made on its first run and kept beside the settings (`server.key`). A client
  accepts only the server its pairing string names, so another computer
  holding the secret cannot pass for it. A pairing string with only the secret
  (made on a client, or by an earlier Floe) accepts the first server that
  holds it, and only that one from then on (`known_servers`). If the server's
  key changes, the client stops and says so: copy the pairing string to it
  again.
- **Cursor.** While the cursor is on a client, the server sends its position
  over UDP to the same port number, from the address the client connected to,
  so the client's firewall takes it as the answer to its keepalives. The
  client keeps only the newest position. While a button is held, positions
  that came at once go in too, up to half a millisecond's worth, and each
  packet repeats the positions of the last 64 ms (at most 64), so a stroke
  keeps its shape though packets are lost. While the cursor moves there, the
  client wakes every millisecond so the processor does not sink into deep
  sleep.
- **Scale.** A move is scaled by the ratio of the client screen's size to
  the server's, so on equal screens one pixel is one pixel.
- **Keys, clipboard, files.** Keys, buttons, the wheel and the clipboard go
  over the TCP connection, and files over a second connection beside it. Keys,
  buttons and the wheel also go over UDP, again and again until the client says
  it has them, so a click does not wait for TCP to notice a lost packet. The
  client numbers what comes, takes each one once, from whichever brings it
  first, and keeps the order. With an earlier Floe on either side they go over
  TCP only. A button says where the cursor was, so it goes in there even when
  it overtakes the cursor's position. While the cursor is on a client, the
  server sends files a little below the measured link speed and in short
  pieces, so the cursor and keys hardly wait behind them.
  Files copied on a client go on to the other clients through the server as
  they arrive.
- **Pasting from a terminal (Linux with FUSE).** A copy is on the clipboard
  while it is still coming in. `wl-paste -t text/uri-list` (Wayland) or
  `xclip -selection clipboard -o -t text/uri-list` (X11) prints
  `file:///run/user/<uid>/floe/stream/paste/<id>/<name>`, and `cp` from that
  path copies the file as it arrives. If `cp` stops after reading 1 MiB or
  more, the copy is called off 3 seconds later. Floe keeps that path out of
  Klipper's history, as the folder goes away once read.
- **Windows input helper.** On a server it reads the mouse and keyboard only
  while a window run as administrator is in front and the cursor is on a
  client. With `cross = held` or `next_screen_hotkey` set, it also reads the
  modifier keys and the keys of those combinations, and no others, while the
  cursor is on the server and such a window is in front, and the mouse while
  the `cross_keys` are held. Otherwise it tells the server only where the
  cursor reaches the edge of a monitor while such a window is in front, so
  that it can go over there. It hands all this only to a window of the same
  program and version, in the console session. A program running under your
  account can still start Floe, put its own code in it, and so read what is
  typed into such windows. On a client the helper looks at what is pressed on
  that computer only when the helper before it was killed while it held a key
  or button down, and only for whether it is one of those, until they are let
  go of; it keeps and sends none of it. To lose none when that helper stops or
  hangs, the server keeps the keys and clicks the helper has yet to confirm, in
  memory only. Floe in your account gets none older than a second. Before it
  gets any, the server asks it what is in front, and hands over none if a
  window run as administrator, a UAC prompt or the lock screen came to the
  front since. What was typed there goes only to the next helper, if that comes
  within about a second, or a little later where it is connecting by then. Else
  it goes nowhere. While no helper runs, what you type goes to Floe in your
  account, and so may some of what you type into such a window. Once the helper
  is on, what you type there goes to it. The helper tells Floe in your account
  only how many went in, not which. If it hangs in the middle of a mouse
  button, that Floe watches the mouse input of the computer until the helper
  gets on or is gone, to stop that button from coming late; it keeps and sends
  none of it. A released Floe installs or updates the helper only from a file
  that carries Floe's release signature.
- **Locked server.** On Windows the cursor comes back as the server locks; on
  Linux (GNOME and KDE Plasma, which tell logind) and macOS at the next move
  or key there.
- **Windows.** Where OpenGL 2.0 is missing (Remote Desktop, a virtual machine
  without a graphics driver), the windows are drawn with wgpu and Direct3D 12,
  or its WARP software renderer. A window left open while the session moves
  between the console and a remote desktop opens again as it was. On Linux
  the windows fall back from Wayland to X11 or back when a library is
  missing. If nothing works, Floe says why and how to use the settings file
  instead.
- **X11.** Floe uses the X server's XInput 2 and XTEST extensions, so nothing
  asks for permission.

## Building

Floe is a Rust workspace (Rust 2024 edition).

```sh
make                 # build for this system: target/release/floe
make test            # run the tests
make update          # update the dependencies, and the libxkbcommon Floe carries
make release         # build, sign and publish the release (see below)
```

On a Mac, install the Xcode command line tools first
(`xcode-select --install`).

On Linux, `make` also builds the libxkbcommon Floe carries for systems without
it. That needs `python3`, `bison` and, the first time, the network; where it
cannot be done, `make` says why and builds Floe without it. `make update`
moves it to its newest version once that builds and runs in the Linux release
container (Docker), and lists the crates with a new major version, which it
leaves to you.

The Windows program is built with the GNU toolchain, natively or from Linux:

```sh
rustup target add x86_64-pc-windows-gnu    # and mingw-w64 for the linker
cargo build --release --target x86_64-pc-windows-gnu -p floe
```

`make release` publishes the version in `Cargo.toml` once its tag `vX.Y.Z` is
on HEAD and pushed. It needs Docker, `gh`, and the release notes as
`RELEASE_NOTES=<file>`. It builds Windows in a Debian 12 container and Linux
in a Debian 11 one, takes the macOS programs CI built for the tag, and signs
`SHA256SUMS` (first line `# floe vX.Y.Z`) into `SHA256SUMS.sig` with
`RELEASE_SIGNING_KEY` (by default `~/floe/floe-jolla.key`).

A `make` build skips the signature check on updates, and only a released Floe
checks its own signature before it installs the Windows input helper. Set `FLOE_LATEST` to a
`file://` JSON shaped like GitHub's latest release API (download URLs
`file://` too) to try updates without a new release.

## License

Apache License 2.0. See [LICENSE](LICENSE). The Linux programs carry
libxkbcommon, under the licenses in [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES),
which `floe licenses` prints too.

---

<p align="center">If Floe is useful to you, please star it on GitHub. It helps others find Floe.</p>
