# Writes the PowerShell the Windows VM's agent runs (agent.ps1 takes any .ps1
# dropped in its queue folder):
#   guest.py prep    Notepad in place, pointer acceleration off, the Floe server running
#   guest.py arm     loads plan.py's events (and writes their marks to MARKS.json)
#   guest.py go      plays them at the server's mouse and keyboard
# usage: guest.py prep SECRET PORT | guest.py arm MARKS.json | guest.py go
import os, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import plan

NOTEPAD_TEXT = "Typed on Windows"
UBUNTU_TEXT = "Hello Floe"

INPUT_CS = r"""
using System; using System.Diagnostics; using System.Runtime.InteropServices; using System.Threading;
public static class P {
  [StructLayout(LayoutKind.Sequential)] struct MI { public int dx, dy; public uint data, flags, time; public IntPtr extra; }
  [StructLayout(LayoutKind.Sequential)] struct KI { public ushort vk, scan; public uint flags, time; public IntPtr extra; }
  [StructLayout(LayoutKind.Explicit)] struct U { [FieldOffset(0)] public MI mi; [FieldOffset(0)] public KI ki; }
  [StructLayout(LayoutKind.Sequential)] struct IN { public uint type; public U u; }
  [DllImport("user32.dll", SetLastError=true)] static extern uint SendInput(uint n, IN[] i, int cb);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern bool SystemParametersInfo(uint a, uint b, int[] c, uint d);
  [DllImport("user32.dll")] public static extern bool SystemParametersInfo(uint a, uint b, IntPtr c, uint d);
  [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h, int x, int y, int w, int hh, bool r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("winmm.dll")] static extern uint timeBeginPeriod(uint ms);
  static void Send(uint type, int dx, int dy, uint data, uint flags, ushort vk) {
    IN[] a = new IN[1]; a[0].type = type;
    if (type == 0) { a[0].u.mi.dx = dx; a[0].u.mi.dy = dy; a[0].u.mi.data = data; a[0].u.mi.flags = flags; }
    else { a[0].u.ki.vk = vk; a[0].u.ki.flags = flags; }
    SendInput(1, a, Marshal.SizeOf(typeof(IN)));
  }
  public static void NoAccel() {
    SystemParametersInfo(0x0004, 0, new int[] {0, 0, 0}, 0);
    SystemParametersInfo(0x0071, 0, (IntPtr)10, 0);
  }
  public static void Play(int[] t, int[] k, int[] a, int[] b) {
    timeBeginPeriod(1);
    Thread.CurrentThread.Priority = ThreadPriority.Highest;
    Stopwatch sw = Stopwatch.StartNew();
    for (int i = 0; i < t.Length; i++) {
      while (true) {
        double left = t[i] - sw.Elapsed.TotalMilliseconds;
        if (left <= 0) break;
        if (left > 2.5) Thread.Sleep(1); else Thread.SpinWait(50);
      }
      switch (k[i]) {
        case 0: Send(0, a[i], b[i], 0, 0x0001, 0); break;
        case 1: Send(1, 0, 0, 0, b[i] == 1 ? 0u : 2u, (ushort)a[i]); break;
        case 2: Send(0, 0, 0, 0, a[i] == 1 ? 0x0002u : 0x0004u, 0); break;
        case 3: SetCursorPos(a[i], b[i]); break;
      }
    }
  }
}
"""

HEAD = "if (-not ('P' -as [type])) { Add-Type -TypeDefinition @'\n" + INPUT_CS + "'@ }\n"


def prep(secret, port):
    return HEAD + f"""
[P]::NoAccel()
Get-Process floe -ErrorAction SilentlyContinue | Stop-Process -Force
Get-Process notepad -ErrorAction SilentlyContinue | Stop-Process -Force
# Notepad would reopen the text of the last take; the server reads no settings file
$demoNp = Join-Path $env:LOCALAPPDATA 'Packages\\Microsoft.WindowsNotepad_8wekyb3d8bbwe\\LocalState'
Remove-Item (Join-Path $demoNp 'TabState\\*'), (Join-Path $demoNp 'WindowState\\*') -Force -ErrorAction SilentlyContinue
Remove-Item (Join-Path $env:APPDATA 'floe\\floe.conf') -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force C:\\floe | Out-Null
Invoke-WebRequest -UseBasicParsing -Uri http://host.lan:8077/file/floe.exe -OutFile C:\\floe\\floe.exe
$floeArgs = 'server --secret {secret} --side right --listen 0.0.0.0:{port}'
Start-Process cmd -ArgumentList "/c C:\\floe\\floe.exe $floeArgs > C:\\floe\\server.log 2>&1" -WindowStyle Hidden
$demoNotepad = Start-Process notepad -PassThru
Start-Sleep -Seconds 3
$demoHandle = (Get-Process notepad | Where-Object {{ $_.MainWindowHandle -ne 0 }} | Select-Object -First 1).MainWindowHandle
[void][P]::MoveWindow($demoHandle, 120, 110, 640, 400, $true)
[void][P]::SetForegroundWindow($demoHandle)
Start-Sleep -Milliseconds 500
# whatever Notepad restored from the last take: select all, delete
[int[]]$demoT = @(0, 30, 70, 100, 150, 190); [int[]]$demoK = @(1, 1, 1, 1, 1, 1)
[int[]]$demoA = @(17, 65, 65, 17, 46, 46); [int[]]$demoB = @(1, 1, 0, 0, 1, 0)
[P]::Play($demoT, $demoK, $demoA, $demoB)
[P]::SetCursorPos(260, 640) | Out-Null
Invoke-WebRequest -UseBasicParsing -Method Put -Uri http://host.lan:8077/put/prep.done -Body prepared | Out-Null
"""


def arm():
    """Loads the events (the type from prep stays defined in the agent's session)."""
    p = plan.build(NOTEPAD_TEXT, UBUNTU_TEXT)
    cols = [[e[i] for e in p.ev] for i in range(4)]
    arrays = "\n".join(f"$global:v{i} = [int[]]({','.join(map(str, c))})" for i, c in enumerate(cols))
    return arrays + "\nInvoke-WebRequest -UseBasicParsing -Method Put -Uri http://host.lan:8077/put/arm.done -Body armed | Out-Null\n"


def go():
    return "[P]::Play($global:v0, $global:v1, $global:v2, $global:v3)\n" \
        "Invoke-WebRequest -UseBasicParsing -Method Put -Uri http://host.lan:8077/put/play.done -Body done | Out-Null\n"


if __name__ == "__main__":
    what = sys.argv[1]
    if what == "prep":
        sys.stdout.write(prep(sys.argv[2], sys.argv[3]))
    elif what == "arm":
        sys.stdout.write(arm())
        # the marks (ms from the start of the play) for the compositor
        import json
        marks = plan.build(NOTEPAD_TEXT, UBUNTU_TEXT).marks
        with open(sys.argv[2], "w") as f:
            json.dump({k: round(v) for k, v in marks.items()}, f)
    elif what == "go":
        sys.stdout.write(go())
