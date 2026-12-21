# The Windows side of the hero GIF

`record_kvm.sh` films a Windows computer running the Floe server next to two
containers running the client: Ubuntu 26.04 GNOME right of Windows, and
Kubuntu 26.04 (KDE Plasma on X11, `../kde`) chained to the right of Ubuntu.
The Windows computer is a
throwaway VM: [dockur/windows](https://github.com/dockur/windows) (QEMU/KVM in a
container) with the Windows 11 Enterprise Evaluation image that it downloads
from Microsoft (valid 90 days, shows a watermark). Nothing personal is in it.

## Set it up once (on a Linux PC with /dev/kvm and Docker, tens of GB free)

```sh
docker run -d --name floe-kvm-win --device=/dev/kvm --device=/dev/net/tun --cap-add NET_ADMIN \
  -e VERSION=11e -e RAM_SIZE=6G -e CPU_CORES=4 -e DISK_SIZE=40G \
  -e USERNAME=demo -e PASSWORD=demo -e LANGUAGE=English \
  -v $HOME/floe-kvm/storage:/storage -v $HOME/floe-kvm/shared:/shared \
  --stop-timeout 120 dockurr/windows
```

The install takes about 20 minutes and ends at the desktop (1280x800). Then:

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
   something Floe needs. Its window only appears with llvmpipe on one thread
   (`GALLIUM_DRIVER=llvmpipe`, `LP_NUM_THREADS=0`, set by `prep`).
5. Notepad's "automatically saves" tip: `guest.py prep` clicks in Notepad
   and presses Esc to put it away before the film.

## Record

Build `floe.exe` for Windows (`cargo build --release --target x86_64-pc-windows-gnu -p floe`),
the guest's input player `demo_input.exe` (`cargo build --release --target
x86_64-pc-windows-gnu -p server --example demo_input`, in `examples/`) and a Linux
`floe`, put the repo's `scripts/demo-gif` on the PC that hosts the VM, and run there:

```sh
KVM_SSH=local DEMO_LANG=ko FLOE_DEB=floe_0.2.0_amd64.deb ./record_kvm.sh floe.exe demo_input.exe floe-linux docs/kvm.ko-X.Y.Z.gif
```

The GIFs carry the version in their names (`docs/kvm-X.Y.Z.gif`, `kvm.ko-X.Y.Z.gif`
and so on), so a README pointing at a new one is not shown an old copy GitHub
or a browser still holds; record into a new name and point the READMEs at it.

`FLOE_DEB` is the `.deb` of the same build (`packaging/linux/build.sh`): the
Kubuntu image installs it with apt, so its dependencies are resolved as on a
real install. Both images are built when missing (they download packages);
on a PC without internet access, build them elsewhere and `docker load` them.

(`KVM_SSH=user@host` runs it from another PC instead, but then the client
containers must reach the VM's address and port 24931 themselves. When the
VM's container is on a Docker network of its own, put the client containers
on it with `KVM_NETWORK`.)

How it works:

* Three machines run side by side in the film: the settings window is a real
  `floe settings` on the Windows guest, in a settings and status folder of its
  own (so it never touches the running server), with `language` set to the
  take's language. It starts with `ubuntu` right of Windows; the film adds
  `kubuntu` and drags it right of `ubuntu`. The server itself runs with that
  layout from the start (`client.kubuntu.of = ubuntu` in its settings file).
* The client containers run the real client; the Windows guest runs the real
  server. Nothing is faked on any side.
* `plan.py` makes one timed event list (a person's mouse at 1000 Hz: flicks,
  overshoot, corrections; typing; Ctrl+A, Ctrl+C, Ctrl+V). The guest plays it
  with `SendInput` (`guest.py` runs `demo_input.exe`, which also places the
  windows), so the server sees ordinary mouse and keyboard input. No C# through
  PowerShell's `Add-Type`: antivirus programs stop the DLL it compiles.
* The cursor runs from Windows across both client screens and back; then text
  goes from Notepad to the text editor on Ubuntu, an image from Paint to
  LibreOffice Writer on Kubuntu, and two files are dragged from File Explorer
  across Ubuntu into Dolphin on Kubuntu. `guest.py prep` stacks Notepad, Paint
  and Explorer, `kvm/scene_kvm.py` puts the editor on Ubuntu and
  `kde/scene.py` puts Writer and Dolphin side by side on Kubuntu. Dolphin asks
  what to do with dropped files; the plan picks "Copy Here". All sides must
  run the same Floe version.
* The settings window also switches to a second layout profile and back.
  `guest.py prep` writes the two profiles, named in the take's language, to
  the window's `profiles.conf`.
* `cap.py` records the guest's screen with the QEMU monitor's `screendump`.
* `compose.py` lines each client recording up on the moment the cursor first
  crosses onto it, puts the three in monitor bezels with a keyboard and mouse drawing, the labels and
  the captions (`KVM_LATENCY` trims the alignment).
