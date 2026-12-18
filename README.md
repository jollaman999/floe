<p align="center">
  <img src="assets/floe-512.png" alt="The Floe icon: a cursor hopping from one ice floe to another" width="200" />
</p>

<h1 align="center">Floe</h1>

<p align="center">A low-latency, pixel-precise KVM built for high polling rate mice.</p>

<!-- A demo GIF of the cursor crossing between the computers goes here,
     as ![...](docs/demo.gif), once it is filmed. -->

**Floe shares one mouse and keyboard between multiple computers.** The
computer the mouse and keyboard are plugged into runs the server; each of the
others runs a client. Push the cursor off the edge of the server's screen and it
carries on across the screen of the computer placed there, with the keyboard
following it; push it back and it returns. Text, HTML and images copied on one
computer can be pasted on another.

It is made for mice that report a thousand times a second or more: every move
the server's mouse makes is passed on as it happens, and nothing between the
computers holds moves back to send them later in a batch.

Status: work in progress. The server and the client each run on Windows or on
Linux with GNOME on Wayland; a server takes several clients at once. A macOS
server and client are written and built and unit tested on macOS in CI, but
have not been tried on a real Mac yet. It is a new program with its own
protocol and does not work with Synergy, Deskflow or Input Leap.

## How it differs

| | Synergy and its forks | Floe |
|---|---|---|
| Cursor moves | TCP, in order: one late packet holds up every move behind it | UDP: each packet carries where the cursor is now, so a late or lost one is simply passed over by the next |
| A busy desktop | Moves pile up and arrive late | The client hands the desktop only the newest position when it falls behind |
| Keys, buttons, clipboard | TCP | TCP, in order, so no key is lost or repeated |
| Encryption | Optional TLS | Always: a pairing secret, a fresh key for each connection, ChaCha20-Poly1305 on both channels |

## What it does

- The cursor crosses at the screen edge you choose and comes back the same way.
  While it is on a client, the server's own cursor stays put and the server
  does not see the mouse or the keyboard.
- Several clients at once, each next to the server or next to another client,
  as in Synergy. Keys, buttons and the wheel go only to the client the cursor
  is on; crossing to another client lets go of what is held on the one left.
- Keys are sent as physical keys, so the client types with its own keyboard
  layout. The Korean Han/Yeong and Hanja keys are passed on too.
- Clipboard: text, HTML and images, both ways, from the moment the two connect.
  What one client copies goes to the server and to every other client.
- Files and folders: copy them in the file manager on one side and paste them
  in the other's. They are sent when copied, over a connection of their own so
  keys are not held up, up to 4 GiB at a time, and checked with SHA-256 on
  arrival.
- Scroll Lock on the server brings the cursor home at once. A Mac sees Scroll
  Lock of a PC keyboard as F14, so F14 does it there.
- If the connection drops, every key and button held on the client is let go,
  the server takes its mouse back, and the client keeps trying to connect again.
- On GNOME the client asks once for permission to control the desktop and keeps
  the answer, so later starts do not ask again.

## Quick start

There are no release builds yet; build Floe from source (see Building below).

1. Make a pairing secret on either computer and use the same one on both:

   ```sh
   floe pair
   ```

2. On the server (the computer with the mouse), allow the port Floe listens on.
   In an administrator PowerShell on Windows:

   ```powershell
   New-NetFirewallRule -DisplayName "Floe TCP" -Direction Inbound -Protocol TCP -LocalPort 24900 -Action Allow
   New-NetFirewallRule -DisplayName "Floe UDP" -Direction Inbound -Protocol UDP -LocalPort 24900 -Action Allow
   ```

3. Start the server, saying on which side of its screen the client's screen is:

   ```powershell
   floe.exe server --secret SECRET --side right
   ```

   A Linux server runs `floe server` the same way. GNOME asks to allow input
   capture; from GNOME 51 it keeps the answer and shares the clipboard too,
   while GNOME 50 and older ask at every start and share no clipboard.

4. Start the client and point it at the server. GNOME asks once to allow remote
   interaction; allow it.

   ```sh
   floe client --server SERVER-ADDRESS --secret SECRET
   ```

Both print what they are doing, including the rate cursor moves are going
through at, once a second.

## Settings

`floe settings` opens a settings window: the pairing secret, the address, and
the client screens laid out around the server's monitors by dragging them,
Synergy style. Open it from the tray menu; what is saved applies at once to
the running server or client. The server and the client both use TCP and UDP
on the port: allow incoming on the server, and outgoing on the client.

## How it works

```mermaid
flowchart LR
    subgraph server [Server: the computer with the mouse]
        capture[["Windows: mouse and keyboard hooks, raw mouse input<br/>GNOME: input capture portal, libei"]]
    end
    subgraph client [Client]
        inject[["GNOME remote desktop portal<br/>libei"]]
    end
    capture == "UDP: cursor position, newest wins" ==> inject
    capture -- "TCP: keys, buttons, wheel, clipboard" --> inject
```

The client connects to the server over TCP on port 24900. Both prove they hold
the same pairing secret without sending it, and derive keys for this connection
only. The server then sends cursor positions over UDP to the same port number;
the client keeps only the newest one it has, and hands it to GNOME through the
remote desktop portal and libei.

## Building

Floe is a Rust workspace (Rust 2024 edition).

```sh
cargo build --release            # target/release/floe
cargo test
```

On a Mac the same commands work once the Xcode command line tools are installed
(`xcode-select --install`).

The Windows server is built with the GNU toolchain, natively or from Linux:

```sh
rustup target add x86_64-pc-windows-gnu    # and mingw-w64 for the linker
cargo build --release --target x86_64-pc-windows-gnu -p floe
```

## Planned

- Trying the macOS server and client on a real Mac; copied files on macOS.

## License

Apache License 2.0. See [LICENSE](LICENSE).
