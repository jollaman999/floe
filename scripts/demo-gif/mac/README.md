# The Mac side of the hero GIF

The Mac in the film is a macOS 26 virtual machine:
[dockur/macos](https://github.com/dockur/macos) (QEMU/KVM in a container,
`VERSION=26`), on a PC other than the one with the Windows VM. Its screen is
1920x1080. `record_kvm.sh` drives it over ssh (`MAC_SSH`, `MAC_CONTAINER`,
`MAC_PASSWORD`, `MAC_LOCK`, see the script).

## Set it up once

1. Install macOS in the VM with a user, Remote Login on, sleep and the
   screen lock off, the Xcode command line tools and Rust (rustup).
2. Build Floe in the VM from the same commit as the other sides
   (`cargo build --release -p floe`), and put it in a bundle of its own:
   `mac/bundle.sh TARGET ~/floe-gif` makes `~/floe-gif/FloeGif.app`, with the
   identifier `io.github.jollaman999.floe.gif`, so that it does not share the
   permissions of a Floe.app installed in the same VM.
3. Start it once as a client (as `mac/scene.py prep` does) and allow FloeGif
   under System Settings > Privacy & Security > Accessibility. The first
   `osascript` that places TextEdit and Finder windows asks to control them:
   allow that too.

## How it works

* `mac/scene.py prep` sets the Mac's language to the take's (the Finder, the
  Dock and the menu bar are started again to take it), opens an empty rich
  text document in TextEdit and a Finder window of `~/Documents/Floe`, side
  by side, and starts the client with `swap_control_command = on`, so the
  server's Ctrl+V pastes. `scene.py restore` stops it, closes the windows
  and puts the language back.
* The Mac cannot connect to the PC with the Windows VM, but that PC can ssh
  to the Mac's: `record_kvm.sh` opens an ssh tunnel back (`ssh -R`), and
  `mac/relay.py` carries the client's TCP connections through it as they
  are and its UDP datagrams (the cursor) framed on one TCP connection.
* `mac/rec.sh` films the Mac's screen with the QEMU monitor's `screendump`
  (`kvm/cap.py`; the Mac draws its cursor into the picture) and turns the
  frames into `u2/take.mkv`. The first `enter at` in the client's log,
  timed on the same PC, lines it up with the Windows recording.
