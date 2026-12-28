# Writes the PowerShell the Windows VM's agent runs (agent.ps1 takes any .ps1
# dropped in its queue folder):
#   guest.py prep    Notepad, Paint and File Explorer in place, pointer acceleration off,
#                    the Floe server running with Ubuntu and the Mac chained to its right,
#                    and two settings windows parked: one in a folder of its own for the
#                    first scene, and the server's own for the split
#   guest.py arm     (DEMO_LANG: the take's language) starts demo_input with plan.py's events (and writes their marks to MARKS.json)
#   guest.py go      lets it play them at the server's mouse and keyboard
# usage: guest.py prep SECRET PORT LANG THEME | guest.py arm MARKS.json | guest.py go
import os, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import plan

NOTEPAD_TEXT = "Copied on Windows"
# PLAN_PARTS (comma separated: set, one, two) plays only those scenes, to try them
LANG = os.environ.get("DEMO_LANG", "en")
PARTS = tuple(os.environ.get("PLAN_PARTS", "set,one,two").split(","))
# The settings window's two layout profiles, per language: the one in use (the
# screens in a row) and one with the Ubuntu screen left of Windows. The list
# sorts them by name and the film picks the second, so the first name sorts first.
PROFILES = {
    "en": ("All in a row", "Ubuntu on the left"),
    "ko": ("가로 한 줄", "왼쪽에 Ubuntu"),
    "ja": ("一列に並べる", "左に Ubuntu"),
    "zh-CN": ("一字排开", "左边放 Ubuntu"),
}

# The guest's hands: server/examples/demo_input.rs, built for Windows next to
# floe.exe (kvm/vm.md). A program rather than C# through Add-Type, which
# antivirus programs stop.
IN = "C:\\floe\\demo_input.exe"


def events(ev):
    """An EVENTS file for demo_input play: one `ms kind a b` per line."""
    return "".join(f"{t} {k} {a} {b}\n" for t, k, a, b in ev)


def write(path, text):
    return f"Set-Content -Path {path} -Encoding ASCII -Value @'\n{text}'@\n"


CLEAR_FILE = "C:\\floe\\clear.txt"
# a click in Notepad and Esc first: they put away its "automatically saves" tip
CLEAR = events([(0, 3, 100, 260), (50, 2, 1, 0), (120, 2, 0, 0), (400, 1, 27, 1), (440, 1, 27, 0),
                (600, 1, 17, 1), (630, 1, 65, 1), (670, 1, 65, 0), (700, 1, 17, 0), (750, 1, 46, 1), (790, 1, 46, 0)])
EVENTS_FILE = "C:\\floe\\events.txt"
GO_FILE = "C:\\floe\\go"


def prep(secret, port, lang, theme):
    base = "http://host.lan:8077"
    return f"""
$ProgressPreference = 'SilentlyContinue'
# a throwaway VM: nothing in the way of the clients' connections
netsh advfirewall set allprofiles state off | Out-Null
Get-Process floe, demo_input -ErrorAction SilentlyContinue | Stop-Process -Force
New-Item -ItemType Directory -Force C:\\floe | Out-Null
Invoke-WebRequest -UseBasicParsing -Uri {base}/file/demo_input.exe -OutFile {IN}
& {IN} noaccel
Get-Process notepad, mspaint, Microsoft.Lightbox -ErrorAction SilentlyContinue | Stop-Process -Force
foreach ($demoWin in (New-Object -ComObject Shell.Application).Windows()) {{ try {{ $demoWin.Quit() }} catch {{ }} }}
# Notepad would reopen the text of the last take. The server's settings file
# has the layout the settings scene ends on: ubuntu right of this computer,
# macos right of ubuntu; and the take's language, for the live settings window.
$demoNp = Join-Path $env:LOCALAPPDATA 'Packages\\Microsoft.WindowsNotepad_8wekyb3d8bbwe\\LocalState'
Remove-Item (Join-Path $demoNp 'TabState\\*'), (Join-Path $demoNp 'WindowState\\*') -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force (Join-Path $env:APPDATA 'floe') | Out-Null
Remove-Item (Join-Path $env:APPDATA 'floe\\profiles.conf'), (Join-Path $env:APPDATA 'floe\\client-monitors') -Force -ErrorAction SilentlyContinue
Set-Content -Path (Join-Path $env:APPDATA 'floe\\floe.conf') -Encoding ASCII -Value "role = server`nlanguage = {lang}`ntheme = {theme}`nsecret = {secret}`nlisten = 0.0.0.0:{port}`nclient.ubuntu.side = right`nclient.macos.side = right`nclient.macos.of = ubuntu`n"
Invoke-WebRequest -UseBasicParsing -Uri {base}/file/floe.exe -OutFile C:\\floe\\floe.exe
Invoke-WebRequest -UseBasicParsing -Uri {base}/file/floe-256.png -OutFile C:\\floe\\icon.png
$floeArgs = 'server --listen 0.0.0.0:{port}'
$demoPsi = New-Object Diagnostics.ProcessStartInfo 'cmd.exe'
$demoPsi.Arguments = "/c C:\\floe\\floe.exe $floeArgs > C:\\floe\\server.log 2>&1"
$demoPsi.UseShellExecute = $false
$demoPsi.CreateNoWindow = $true
[void][Diagnostics.Process]::Start($demoPsi)
# Notepad first, alone, so that what it restored can be cleared safely
Start-Process notepad
Start-Sleep -Seconds 4
$demoNote = & {IN} find Notepad
& {IN} move $demoNote 60 60 560 300
& {IN} front $demoNote
Start-Sleep -Milliseconds 600
# its tip away; Ctrl+A, Delete: what Notepad restored
{write(CLEAR_FILE, CLEAR)}& {IN} play {CLEAR_FILE} 0
# the File Explorer window: two files to drag over to the Mac
New-Item -ItemType Directory -Force C:\\floe\\drag | Out-Null
Get-ChildItem C:\\floe\\drag -Force | Remove-Item -Force -Recurse
Invoke-WebRequest -UseBasicParsing -Uri {base}/file/floe-128.png -OutFile C:\\floe\\drag\\photo.png
Set-Content -Path C:\\floe\\drag\\memo.txt -Value 'Dragged across the edge from Windows.'
Start-Process explorer.exe 'C:\\floe\\drag'
Start-Sleep -Seconds 4
$demoDrag = & {IN} find drag
& {IN} move $demoDrag 620 440 640 340
# Paint's mspaint.exe alias comes some minutes after the first logon; until
# then the picture's Edit verb opens it
if (Get-Command mspaint.exe -ErrorAction SilentlyContinue) {{ Start-Process mspaint.exe 'C:\\floe\\icon.png' }} else {{ Start-Process -FilePath 'C:\\floe\\icon.png' -Verb Edit }}
Start-Sleep -Seconds 7
$demoPaint = & {IN} find icon.png
& {IN} move $demoPaint 260 150 640 420
# the settings window, in a config and status folder of its own so that it
# does not touch the running server; Mesa's software OpenGL next to floe.exe
# lets it draw in this VM (llvmpipe on one thread: with its worker threads the
# window never appeared). It waits off screen until the film shows it.
foreach ($demoF in 'opengl32.dll', 'libgallium_wgl.dll') {{ if (-not (Test-Path C:\\floe\\$demoF)) {{ Invoke-WebRequest -UseBasicParsing -Uri {base}/file/$demoF -OutFile C:\\floe\\$demoF }} }}
$demoIso = 'C:\\floe\\iso'
Remove-Item $demoIso -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$demoIso\\appdata\\floe", "$demoIso\\local", "$demoIso\\temp" | Out-Null
# UTF-8 without a byte order mark, for the profile names
$demoUtf8 = New-Object Text.UTF8Encoding $false
[IO.File]::WriteAllText("$demoIso\\appdata\\floe\\floe.conf", "role = server`nlanguage = {lang}`ntheme = {theme}`nsecret = {secret}`nlisten = 0.0.0.0:{port}`nclient.ubuntu.side = right`n", $demoUtf8)
[IO.File]::WriteAllText("$demoIso\\appdata\\floe\\profiles.conf", "profile = {PROFILES[lang][0]}`nprofile.{PROFILES[lang][1]}.client.ubuntu.side = left`n", $demoUtf8)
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
# the window of the last take's settings process can outlive it a little
# (its title is "Floe settings" in the take's language, so "Floe " finds it)
for ($demoI = 0; $demoI -lt 20; $demoI++) {{ if ((& {IN} find 'Floe ') -eq '0') {{ break }}; Start-Sleep -Seconds 1 }}
$global:demoSlot = '0'
[void][Diagnostics.Process]::Start($demoPsi2)
# the settings window, which the play shows and parks again (llvmpipe takes a while)
for ($demoI = 0; $demoI -lt 60; $demoI++) {{ $global:demoSlot = & {IN} find 'Floe '; if ($global:demoSlot -ne '0') {{ break }}; Start-Sleep -Seconds 1 }}
if ($global:demoSlot -eq '0') {{ throw 'the settings window did not open' }}
Start-Sleep -Seconds 2
& {IN} park $global:demoSlot
# the live one: the server's own settings and status, so it draws Ubuntu as
# the monitors the server saw and its changes apply to the running server
$demoPsi3 = New-Object Diagnostics.ProcessStartInfo 'C:\\floe\\floe.exe'
$demoPsi3.Arguments = 'settings'
$demoPsi3.UseShellExecute = $false
$demoPsi3.CreateNoWindow = $true
$demoPsi3.EnvironmentVariables['GALLIUM_DRIVER'] = 'llvmpipe'
$demoPsi3.EnvironmentVariables['LP_NUM_THREADS'] = '0'
$global:demoSlot2 = '0'
[void][Diagnostics.Process]::Start($demoPsi3)
for ($demoI = 0; $demoI -lt 60; $demoI++) {{ $global:demoSlot2 = & {IN} find 'Floe ' $global:demoSlot; if ($global:demoSlot2 -ne '0') {{ break }}; Start-Sleep -Seconds 1 }}
if ($global:demoSlot2 -eq '0') {{ throw 'the live settings window did not open' }}
Start-Sleep -Seconds 2
& {IN} park $global:demoSlot2
# bottom to top: File Explorer, Paint, Notepad
foreach ($demoH in ($demoDrag, $demoPaint, $demoNote)) {{ & {IN} front $demoH; Start-Sleep -Milliseconds 400 }}
& {IN} cursor 260 640
Invoke-WebRequest -UseBasicParsing -Method Put -Uri {base}/put/prep.done -Body prepared | Out-Null
"""


def arm():
    """Starts demo_input with the events, waiting for the go (prep found the settings window)."""
    p = plan.build(NOTEPAD_TEXT, PARTS, LANG)
    return write(EVENTS_FILE, events(p.ev)) + f"""Remove-Item {GO_FILE} -Force -ErrorAction SilentlyContinue
$global:demoPlayer = Start-Process -FilePath {IN} -ArgumentList 'play', '{EVENTS_FILE}', $global:demoSlot, '{GO_FILE}', $global:demoSlot2 -WindowStyle Hidden -PassThru
Start-Sleep -Milliseconds 500
if ($global:demoPlayer.HasExited) {{ throw "demo_input play ended before the go: exit $($global:demoPlayer.ExitCode)" }}
Invoke-WebRequest -UseBasicParsing -Method Put -Uri http://host.lan:8077/put/arm.done -Body armed | Out-Null
"""


def go():
    return f"""New-Item -ItemType File -Force {GO_FILE} | Out-Null
$global:demoPlayer.WaitForExit()
Invoke-WebRequest -UseBasicParsing -Method Put -Uri http://host.lan:8077/put/play.done -Body done | Out-Null
"""


if __name__ == "__main__":
    what = sys.argv[1]
    if what == "prep":
        sys.stdout.write(prep(*sys.argv[2:6]))
    elif what == "arm":
        sys.stdout.write(arm())
        # the marks (ms from the start of the play) for the compositor
        import json
        marks = plan.build(NOTEPAD_TEXT, PARTS, LANG).marks
        with open(sys.argv[2], "w") as f:
            json.dump({k: round(v) for k, v in marks.items()}, f)
    elif what == "go":
        sys.stdout.write(go())
