# Writes the PowerShell the Windows VM's agent runs (agent.ps1 takes any .ps1
# dropped in its queue folder):
#   guest.py prep    Notepad in place, pointer acceleration off, the Floe server running
#   guest.py arm     loads plan.py's events (and writes their marks to MARKS.json)
#   guest.py go      plays them at the server's mouse and keyboard
# usage: guest.py prep SECRET PORT LANG | guest.py arm MARKS.json | guest.py go
import os, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import plan

NOTEPAD_TEXT = "Typed on Windows"
UBUNTU_TEXT = "Hello Floe"

INPUT_CS = r"""
using System; using System.Diagnostics; using System.Runtime.InteropServices; using System.Threading;
public static class P2 {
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
  [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
  public static void Park() { SetWindowPos(Slot0, IntPtr.Zero, 3000, 20, 0, 0, 0x0001 | 0x0010); }
  public static IntPtr Slot0;                       // the settings window, kept off screen until it is shown
  [DllImport("winmm.dll")] static extern uint timeBeginPeriod(uint ms);
  delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc p, IntPtr l);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr h, System.Text.StringBuilder s, int n);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  // the first visible window whose title contains part
  public static IntPtr Find(string part) {
    IntPtr found = IntPtr.Zero;
    EnumWindows(delegate(IntPtr h, IntPtr l) {
      if (!IsWindowVisible(h)) return true;
      System.Text.StringBuilder sb = new System.Text.StringBuilder(256);
      GetWindowText(h, sb, 256);
      if (sb.ToString().Contains(part)) { found = h; return false; }
      return true;
    }, IntPtr.Zero);
    return found;
  }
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
        case 4: SetWindowPos(Slot0, IntPtr.Zero, a[i], b[i], 0, 0, 0x0001 | 0x0040); SetForegroundWindow(Slot0); break;
        case 5: SetWindowPos(Slot0, IntPtr.Zero, 3000, 20, 0, 0, 0x0001 | 0x0010); break;
      }
    }
  }
}
"""

HEAD = "if (-not ('P2' -as [type])) { Add-Type -TypeDefinition @'\n" + INPUT_CS + "'@ }\n"


def prep(secret, port, lang):
    base = "http://host.lan:8077"
    return HEAD + f"""
[P2]::NoAccel()
# a throwaway VM: nothing in the way of the client's connection
netsh advfirewall set allprofiles state off | Out-Null
Get-Process floe -ErrorAction SilentlyContinue | Stop-Process -Force
Get-Process notepad, mspaint -ErrorAction SilentlyContinue | Stop-Process -Force
foreach ($demoWin in (New-Object -ComObject Shell.Application).Windows()) {{ try {{ $demoWin.Quit() }} catch {{ }} }}
# Notepad would reopen the text of the last take; the server reads only the secret from its settings file
$demoNp = Join-Path $env:LOCALAPPDATA 'Packages\\Microsoft.WindowsNotepad_8wekyb3d8bbwe\\LocalState'
Remove-Item (Join-Path $demoNp 'TabState\\*'), (Join-Path $demoNp 'WindowState\\*') -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force (Join-Path $env:APPDATA 'floe') | Out-Null
Set-Content -Path (Join-Path $env:APPDATA 'floe\\floe.conf') -Encoding UTF8 -Value 'secret = {secret}'
New-Item -ItemType Directory -Force C:\\floe\\share | Out-Null
Invoke-WebRequest -UseBasicParsing -Uri {base}/file/floe.exe -OutFile C:\\floe\\floe.exe
Invoke-WebRequest -UseBasicParsing -Uri {base}/file/floe-256.png -OutFile C:\\floe\\icon.png
$floeArgs = 'server --side right --align top --offset 160 --listen 0.0.0.0:{port}'
$demoPsi = New-Object Diagnostics.ProcessStartInfo 'cmd.exe'
$demoPsi.Arguments = "/c C:\\floe\\floe.exe $floeArgs > C:\\floe\\server.log 2>&1"
$demoPsi.UseShellExecute = $false
$demoPsi.CreateNoWindow = $true
[void][Diagnostics.Process]::Start($demoPsi)
# Notepad first, alone, so that what it restored can be cleared safely
Start-Process notepad
Start-Sleep -Seconds 4
$demoNote = [P2]::Find('Notepad')
[void][P2]::MoveWindow($demoNote, 60, 60, 560, 300, $true)
[void][P2]::SetForegroundWindow($demoNote)
Start-Sleep -Milliseconds 600
[int[]]$demoT = @(0, 30, 70, 100, 150, 190); [int[]]$demoK = @(1, 1, 1, 1, 1, 1)
[int[]]$demoA = @(17, 65, 65, 17, 46, 46); [int[]]$demoB = @(1, 1, 0, 0, 1, 0)
[P2]::Play($demoT, $demoK, $demoA, $demoB)
# the second File Explorer window: two files to drag over to Ubuntu
New-Item -ItemType Directory -Force C:\\floe\\drag | Out-Null
Get-ChildItem C:\\floe\\drag -Force | Remove-Item -Force -Recurse
Invoke-WebRequest -UseBasicParsing -Uri {base}/file/floe-128.png -OutFile C:\\floe\\drag\\photo.png
Set-Content -Path C:\\floe\\drag\\memo.txt -Value 'Dragged across the edge from Windows.'
Start-Process explorer.exe 'C:\\floe\\drag'
Start-Sleep -Seconds 4
$demoDrag = [P2]::Find('drag')
[void][P2]::MoveWindow($demoDrag, 620, 440, 640, 340, $true)
# the files File Explorer will show
Get-ChildItem C:\\floe\\share -Force | Remove-Item -Force -Recurse
Copy-Item C:\\floe\\icon.png C:\\floe\\share\\logo.png
Set-Content -Path C:\\floe\\share\\notes.txt -Value 'Floe: one mouse and keyboard, several computers.'
Set-Content -Path C:\\floe\\share\\todo.txt -Value ('1. Cross the screen edge', '2. Paste on the other computer')
Start-Process explorer.exe 'C:\\floe\\share'
Start-Sleep -Seconds 4
$demoExpl = [P2]::Find('share')
[void][P2]::MoveWindow($demoExpl, 460, 260, 700, 420, $true)
Start-Process mspaint.exe 'C:\\floe\\icon.png'
Start-Sleep -Seconds 7
$demoPaint = [P2]::Find('icon.png')
[void][P2]::MoveWindow($demoPaint, 260, 150, 640, 420, $true)
# the settings window, in a config and status folder of its own so that it
# does not touch the running server; Mesa's software OpenGL next to floe.exe
# lets it draw in this VM (llvmpipe on one thread: with its worker threads the
# window never appeared). It waits off screen until the film shows it.
foreach ($demoF in 'opengl32.dll', 'libgallium_wgl.dll') {{ if (-not (Test-Path C:\\floe\\$demoF)) {{ Invoke-WebRequest -UseBasicParsing -Uri {base}/file/$demoF -OutFile C:\\floe\\$demoF }} }}
$demoIso = 'C:\\floe\\iso'
Remove-Item $demoIso -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$demoIso\\appdata\\floe", "$demoIso\\local", "$demoIso\\temp" | Out-Null
Set-Content -Path "$demoIso\\appdata\\floe\\floe.conf" -Encoding UTF8 -Value "role = server`nlanguage = {lang}`nsecret = {secret}`nlisten = 0.0.0.0:{port}`nclient.ubuntu.side = right`n"
$demoPsi2 = New-Object Diagnostics.ProcessStartInfo 'C:\\floe\\floe.exe'
$demoPsi2.Arguments = 'settings'
$demoPsi2.UseShellExecute = $false
$demoPsi2.CreateNoWindow = $true
$demoPsi2.EnvironmentVariables['APPDATA'] = "$demoIso\\appdata"
$demoPsi2.EnvironmentVariables['LOCALAPPDATA'] = "$demoIso\\local"
$demoPsi2.EnvironmentVariables['TEMP'] = "$demoIso\\temp"
$demoPsi2.EnvironmentVariables['TMP'] = "$demoIso\\temp"
$demoPsi2.EnvironmentVariables['GALLIUM_DRIVER'] = 'llvmpipe'
$demoPsi2.EnvironmentVariables['LP_NUM_THREADS'] = '0'
[void][Diagnostics.Process]::Start($demoPsi2)
Start-Sleep -Seconds 8
[P2]::Slot0 = [P2]::Find('Floe')
[P2]::Park()
# bottom to top: File Explorer, Paint, Notepad
foreach ($demoH in ($demoDrag, $demoExpl, $demoPaint, $demoNote)) {{ [void][P2]::SetForegroundWindow($demoH); Start-Sleep -Milliseconds 400 }}
[P2]::SetCursorPos(260, 640) | Out-Null
Invoke-WebRequest -UseBasicParsing -Method Put -Uri {base}/put/prep.done -Body prepared | Out-Null
"""


def arm():
    """Loads the events (the type from prep stays defined in the agent's session)."""
    p = plan.build(NOTEPAD_TEXT, UBUNTU_TEXT)
    cols = [[e[i] for e in p.ev] for i in range(4)]
    arrays = "\n".join(f"$global:v{i} = [int[]]({','.join(map(str, c))})" for i, c in enumerate(cols))
    return arrays + "\nInvoke-WebRequest -UseBasicParsing -Method Put -Uri http://host.lan:8077/put/arm.done -Body armed | Out-Null\n"


def go():
    return "[P2]::Play($global:v0, $global:v1, $global:v2, $global:v3)\n" \
        "Invoke-WebRequest -UseBasicParsing -Method Put -Uri http://host.lan:8077/put/play.done -Body done | Out-Null\n"


if __name__ == "__main__":
    what = sys.argv[1]
    if what == "prep":
        sys.stdout.write(prep(sys.argv[2], sys.argv[3], sys.argv[4]))
    elif what == "arm":
        sys.stdout.write(arm())
        # the marks (ms from the start of the play) for the compositor
        import json
        marks = plan.build(NOTEPAD_TEXT, UBUNTU_TEXT).marks
        with open(sys.argv[2], "w") as f:
            json.dump({k: round(v) for k, v in marks.items()}, f)
    elif what == "go":
        sys.stdout.write(go())
