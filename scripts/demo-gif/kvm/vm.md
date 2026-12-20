# The Windows side of the hero GIF

`record_kvm.sh` films a Windows computer running the Floe server next to an
Ubuntu 26.04 GNOME container running the client. The Windows computer is a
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
2. In the guest, open the Run box (Win+R) and start the agent once:
   `powershell -w hidden -ep bypass -c iex(irm http://host.lan:8077/a)`.
   (Type it through the QEMU monitor's `sendkey` if nothing else reaches the guest.)
3. Make it start at every logon: queue a script that writes
   `%ProgramData%\Microsoft\Windows\Start Menu\Programs\StartUp\floe-agent.cmd`
   with `powershell -w hidden -ep bypass -c "while(1){try{iex(irm http://host.lan:8077/a)}catch{Start-Sleep 2}}"`.
4. For the settings window: the guest has no OpenGL, which `floe settings` needs.
   Put Mesa's software OpenGL next to `floe.exe`: `opengl32.dll` and
   `libgallium_wgl.dll` from the x64 folder of the mesa-dist-win release
   (`mesa3d-VERSION-release-mingw.7z`, MIT licensed; the msvc build needs the
   VC++ runtime, which a fresh Windows lacks) in `$HOME/floe-kvm/shared`;
   `guest.py prep` copies them to `C:\floe`. This is only for the film, not
   something Floe needs. Its window only appears with llvmpipe on one thread
   (`GALLIUM_DRIVER=llvmpipe`, `LP_NUM_THREADS=0`, set by `prep`).
5. Open Notepad once and dismiss its "automatically saves" tip, so it does not
   show in the film.

## Record

Build `floe.exe` for Windows (`cargo build --release --target x86_64-pc-windows-gnu -p floe`),
the guest's input player `demo_input.exe` (`cargo build --release --target
x86_64-pc-windows-gnu -p server --example demo_input`, in `examples/`) and a Linux
`floe`, put the repo's `scripts/demo-gif` on the PC that hosts the VM, and run there:

```sh
KVM_SSH=local DEMO_LANG=ko ./record_kvm.sh floe.exe demo_input.exe floe-linux docs/kvm.ko.gif
```

(`KVM_SSH=user@host` runs it from another PC instead, but then the Ubuntu
container must reach the VM's address and port 24931 itself.)

How it works:

* Two machines run side by side in the film: the settings window is a real
  `floe settings` on the Windows guest, in a settings and status folder of its
  own (so it never touches the running server), with `language` set to the
  take's language. The server itself runs with `--align top --offset 160`, which
  is the layout the settings scene ends on, and `compose.py` draws the Ubuntu
  monitor lowered by the same amount.
* The Ubuntu container runs the real client; the Windows guest runs the real
  server. Nothing is faked on either side.
* `plan.py` makes one timed event list (a person's mouse at 1000 Hz: flicks,
  overshoot, corrections; typing; Ctrl+A, Ctrl+C, Ctrl+V). The guest plays it
  with `SendInput` (`guest.py` runs `demo_input.exe`, which also places the
  windows), so the server sees ordinary mouse and keyboard input. No C# through
  PowerShell's `Add-Type`: antivirus programs stop the DLL it compiles.
* The film has three round trips, each copying something different on Windows
  and pasting it on Ubuntu: text (Notepad to the text editor), an image (Paint to
  LibreOffice Writer) and three files (File Explorer to Files). `guest.py prep`
  stacks Notepad, Paint and Explorer, and `scene_kvm.py` stacks the editor,
  Writer and Files, each with a bit of its title bar showing for the cursor to
  click. Both sides must run the same Floe version.
* `cap.py` records the guest's screen with the QEMU monitor's `screendump`.
* `compose.py` lines the two recordings up on the moment the cursor crosses,
  puts them in monitor bezels with a keyboard and mouse drawing, the labels and
  the captions (`KVM_LATENCY` trims the alignment).
