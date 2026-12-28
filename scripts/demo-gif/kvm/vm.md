# The Windows side of the hero GIF

`record_kvm.sh` films a Windows computer running the Floe server next to two
computers running the client: a container with Ubuntu 26.04 GNOME right of
Windows, and a macOS 26 VM (`../mac`) chained to the right of Ubuntu; then
Ubuntu gets a second monitor and is split around the server. Every screen
is 1920x1080 at 100%, so the cursor crosses 1:1 and the plan's points are
"screen n, (x, y)".
The Windows computer is a
throwaway VM: [dockur/windows](https://github.com/dockur/windows) (QEMU/KVM in a
container) with the Windows 11 Enterprise Evaluation image that it downloads
from Microsoft (valid 90 days, shows a watermark). Nothing personal is in it.
Once those 90 days are over, Windows shuts itself down about an hour after
each boot (`slmgr /rearm` does not bring an expired evaluation back): restart
the container (`docker restart -t 60 floe-kvm-win`) right before a take, which
runs about 7 minutes, or install the evaluation again. The container's IP can
change on a restart, so leave `KVM_HOST` unset and `record_kvm.sh` asks Docker.

## Set it up once (on a Linux PC with /dev/kvm and Docker, tens of GB free)

```sh
docker run -d --name floe-kvm-win --device=/dev/kvm --device=/dev/net/tun --cap-add NET_ADMIN \
  -e VERSION=11e -e RAM_SIZE=6G -e CPU_CORES=4 -e DISK_SIZE=40G \
  -e USERNAME=demo -e PASSWORD=demo -e LANGUAGE=English \
  -v $HOME/floe-kvm/storage:/storage -v $HOME/floe-kvm/shared:/shared \
  -e ARGUMENTS="-global virtio-vga.xres=1920 -global virtio-vga.yres=1080" \
  --stop-timeout 120 dockurr/windows
```

The install takes about 20 minutes and ends at the desktop. Then:

1. Put the agent in place: copy `srv.py`, `agent.ps1` and `cap.py` from this folder
   into `$HOME/floe-kvm/shared`, and start the queue server in the container:
   `docker exec -d floe-kvm-win python3 /shared/srv.py 8077`.
2. In the guest, as an administrator: save the agent as `C:\floe\agent.ps1`
   (from `http://host.lan:8077/file/agent.ps1`), allow local scripts with
   `Set-ExecutionPolicy -Scope LocalMachine RemoteSigned`, and write
   `C:\floe\agent.cmd` with the line
   `@start "" powershell -NoProfile -WindowStyle Hidden -File C:\floe\agent.ps1`.
   Do not paste a download-and-run line (`iex(irm ...)`) into the Run box:
   Microsoft Defender reports that as Trojan:Win32/ClickFix. Make the
   console host the default terminal (`DelegationConsole` and
   `DelegationTerminal` under `HKCU\Console\%%Startup` set to
   `{B23D10C0-E52E-411E-9D5B-C09FDF709C7D}`): with Windows Terminal the
   hidden agent leaves a black window on the desktop.
3. Start the agent once in the desktop session: open the Run box (Win+R) and
   type `C:\floe\agent.cmd` (through the QEMU monitor's `sendkey` if nothing
   else reaches the guest). To start it at every logon, copy `agent.cmd` to
   `%ProgramData%\Microsoft\Windows\Start Menu\Programs\StartUp`. Only one
   agent may run: two would take turns at the queue.
4. For the settings window: the guest has no OpenGL, which `floe settings` needs.
   Put Mesa's software OpenGL next to `floe.exe`: `opengl32.dll` and
   `libgallium_wgl.dll` from the x64 folder of the mesa-dist-win release
   (`mesa3d-VERSION-release-mingw.7z`, MIT licensed; the msvc build needs the
   VC++ runtime, which a fresh Windows lacks) in `$HOME/floe-kvm/shared`;
   `guest.py prep` copies them to `C:\floe`. This is only for the film, not
   something Floe needs, and a released `floe.exe` does not take it: it loads
   its DLLs from System32 alone. Its window only appears with llvmpipe on one thread
   (`GALLIUM_DRIVER=llvmpipe`, `LP_NUM_THREADS=0`, set by `prep`).
5. For the films of the settings window's tabs, `floe service install` has to
   get administrator rights without a question on the screen. The image comes
   with UAC off; the films were made with it on and silent: `EnableLUA` 1 and
   `ConsentPromptBehaviorAdmin` 0 under
   `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System`, then a
   restart of Windows. Only for a throwaway VM.
6. Notepad's "automatically saves" tip: `guest.py prep` clicks in Notepad
   and presses Esc to put it away before the film.

## Record

Build `floe.exe` for Windows (`cargo build --release --target x86_64-pc-windows-gnu -p floe`),
the guest's input player `demo_input.exe` (`cargo build --release --target
x86_64-pc-windows-gnu -p server --example demo_input`, in `examples/`) and a Linux
`floe`, put the repo's `scripts/demo-gif` on the PC that hosts the VM, and run there:

```sh
KVM_SSH=local KVM_CONTAINER=floe-kvm-win KVM_SHARED=$HOME/floe-kvm/shared \
  MAC_SSH=user@mac-vm-pc MAC_CONTAINER=floe-macos26 MAC_PASSWORD='~/mac-password' \
  DEMO_LANG=ko ./record_kvm.sh floe.exe demo_input.exe floe-linux docs/kvm.ko-X.Y.Z.gif
```

The GIFs carry the version in their names (`docs/kvm-X.Y.Z.gif`, `kvm.ko-X.Y.Z.gif`
and so on), so a README pointing at a new one is not shown an old copy GitHub
or a browser still holds; record into a new name and point the READMEs at it.

The Ubuntu image is built when missing (it downloads packages); on a PC
without internet access, build it elsewhere and `docker load` it. The Mac
needs its own Floe build and permissions once: `../mac/README.md`.

(`KVM_SSH=user@host` runs it from another PC instead, but then the client
containers must reach the VM's address and port 24931 themselves. When the
VM's container is on a Docker network of its own, put the client containers
on it with `KVM_NETWORK`.)

How it works:

* Three machines run side by side in the film: the settings window is a real
  `floe settings` on the Windows guest, in a settings and status folder of its
  own (so it never touches the running server), with `language` set to the
  take's language. It starts with `ubuntu` right of Windows; the film adds
  `macos` and drags it right of `ubuntu`. The server itself runs with that
  layout from the start (`client.macos.of = ubuntu` in its settings file).
  A second settings window, the server's own (its settings and status), is
  shown while Ubuntu switches its second monitor on (a virtual monitor of
  Mutter's, `desk.py addmon`) and redraws Ubuntu as its two monitors once the
  client tells the server; later the film right-clicks Ubuntu there and picks
  split, and the running server takes that at once.
* The client containers run the real client; the Windows guest runs the real
  server. Nothing is faked on any side.
* `plan.py` makes one timed event list (a person's mouse at 1000 Hz: flicks,
  overshoot, corrections; typing; Ctrl+A, Ctrl+C, Ctrl+V). The guest plays it
  with `SendInput` (`guest.py` runs `demo_input.exe`, which also places the
  windows), so the server sees ordinary mouse and keyboard input. No C# through
  PowerShell's `Add-Type`: antivirus programs stop the DLL it compiles.
* Scene 1: a line copied in Notepad is pasted on Ubuntu and on the Mac, a
  line is typed on each, an image copied in Paint is pasted on each, and a
  file is dragged from File Explorer onto each. Scene 2: once Ubuntu has its
  second monitor the cursor runs across both to the Mac and back; after the
  split the same four go to both of Ubuntu's monitors and to the Mac.
  `guest.py prep` stacks Notepad, Paint and Explorer; `kvm/scene_kvm.py`
  puts the text editor, Writer and Files at the same places on each Ubuntu
  monitor (the second one's wait behind the first one's until it is there),
  and `mac/scene.py` puts TextEdit and the Finder at the editor's and Files'
  places on the Mac. All sides must run the same Floe version.
* The settings window also switches to a second layout profile and back.
  `guest.py prep` writes the two profiles, named in the take's language, to
  the window's `profiles.conf`.
* Both settings windows open at the Connection tab and the film clicks
  Screens. The places of things in that tab, which move with the language, are
  measured in `plan.py` (`SCREENS_TAB`). They are in the film's theme
  (`GIF_THEME`), so each language is filmed once light and once dark.
* `cap.py` records the guest's screen with the QEMU monitor's `screendump`;
  `mac/rec.sh` records the Mac's the same way.
* `compose.py` lines each client recording up on the moment the cursor first
  crosses onto it, puts the screens in monitor bezels (three, then four
  when Ubuntu's second monitor comes, then Ubuntu's first one left of Windows
  for the split) with a keyboard and mouse drawing, the labels and
  the captions (`KVM_LATENCY` trims the alignment). The monitors fill the
  film's width: it is drawn on a canvas 4/3 as large, shown 1:1 round the
  three monitors first and whole (the camera pulling back) once the fourth
  comes; the settings window's layout part is shown a little larger than its size. It plays the cursor's
  moves 1.8 times and the waits 3 times as fast (`GIF_MOVE`, `GIF_WAIT`),
  from the play's events in `arm.ps1`; a caption's first 2 seconds and what
  a click or key does stay at the recording's pace.

## The settings window's tabs

The GIFs next to the README's text on the settings (`docs/settings-TAB-X.Y.Z.gif`,
`settings-TAB.LANG-X.Y.Z-dark.gif` and so on) show one tab each. They need the
Windows VM and one Linux client called `ubuntu`, no Mac. With the three
programs built as above, on the PC that hosts the VM:

```sh
KVM_CONTAINER=floe-kvm-win KVM_SHARED=$HOME/floe-kvm/shared \
  ./record_tabs.sh floe.exe demo_input.exe floe-linux docs ko:light ko:dark
```

Without a `LANG:THEME` it films all eight, 48 GIFs. What it does:

1. It starts a server and a settings window in the guest (`tabs.py prep`), in
   folders of their own, and installs the Floe input helper from the same
   `floe.exe` (`tabs.py helper`), so that the Program tab shows it on and
   running.
2. It runs the Linux client in the Ubuntu image: `start.sh` for the GNOME
   session, `kvm/setup_kvm.sh HOST:PORT ubuntu` for `floe client`, and
   `kvm/allow.py` for GNOME's permission dialog.
3. For each take it opens the window again in that language and theme, waits
   until its title says that `ubuntu` is connected, and films (`cap.py`) one
   play of the six films in a row (`tabs.py play`).
4. `tabs.py cut` cuts that into the six GIFs. `VERSION` in `tabs.py` is the
   version in their names.

The frames of a take go through a pipe into an encoder (`pipeenc.py`), in a
folder of the VM's storage that is deleted at the end.
The places the films click are measured in `tabs.py` (`AT_LANG`) and `plan.py`
(`SCREENS_TAB`): measure them again when the window's layout changes.

"Up to date" in the Updates tab is a real answer: film with a build whose
version is not older than the latest release.
