# Writes the PowerShell the Windows VM's agent runs (agent.ps1 takes any .ps1
# dropped in its queue folder):
#   guest.py prep    Notepad in place, pointer acceleration off, the Floe server running
#   guest.py arm     starts demo_input with plan.py's events (and writes their marks to MARKS.json)
#   guest.py go      lets it play them at the server's mouse and keyboard
# usage: guest.py prep SECRET PORT LANG | guest.py arm MARKS.json | guest.py go
import os, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import plan

NOTEPAD_TEXT = "Typed on Windows"
UBUNTU_TEXT = "Hello Floe"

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
CLEAR = events([(0, 1, 17, 1), (30, 1, 65, 1), (70, 1, 65, 0), (100, 1, 17, 0), (150, 1, 46, 1), (190, 1, 46, 0)])
EVENTS_FILE = "C:\\floe\\events.txt"
GO_FILE = "C:\\floe\\go"


def prep(secret, port, lang):
    base = "http://host.lan:8077"
    return f"""
# a throwaway VM: nothing in the way of the client's connection
netsh advfirewall set allprofiles state off | Out-Null
Get-Process floe, demo_input -ErrorAction SilentlyContinue | Stop-Process -Force
New-Item -ItemType Directory -Force C:\\floe | Out-Null
Invoke-WebRequest -UseBasicParsing -Uri {base}/file/demo_input.exe -OutFile {IN}
& {IN} noaccel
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
$demoNote = & {IN} find Notepad
& {IN} move $demoNote 60 60 560 300
& {IN} front $demoNote
Start-Sleep -Milliseconds 600
# Ctrl+A, Delete: what Notepad restored
{write(CLEAR_FILE, CLEAR)}& {IN} play {CLEAR_FILE} 0
# the second File Explorer window: two files to drag over to Ubuntu
New-Item -ItemType Directory -Force C:\\floe\\drag | Out-Null
Get-ChildItem C:\\floe\\drag -Force | Remove-Item -Force -Recurse
Invoke-WebRequest -UseBasicParsing -Uri {base}/file/floe-128.png -OutFile C:\\floe\\drag\\photo.png
Set-Content -Path C:\\floe\\drag\\memo.txt -Value 'Dragged across the edge from Windows.'
Start-Process explorer.exe 'C:\\floe\\drag'
Start-Sleep -Seconds 4
$demoDrag = & {IN} find drag
& {IN} move $demoDrag 620 440 640 340
# the files File Explorer will show
Get-ChildItem C:\\floe\\share -Force | Remove-Item -Force -Recurse
Copy-Item C:\\floe\\icon.png C:\\floe\\share\\logo.png
Set-Content -Path C:\\floe\\share\\notes.txt -Value 'Floe: one mouse and keyboard, several computers.'
Set-Content -Path C:\\floe\\share\\todo.txt -Value ('1. Cross the screen edge', '2. Paste on the other computer')
Start-Process explorer.exe 'C:\\floe\\share'
Start-Sleep -Seconds 4
$demoExpl = & {IN} find share
& {IN} move $demoExpl 460 260 700 420
Start-Process mspaint.exe 'C:\\floe\\icon.png'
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
# the settings window, which the play shows and parks again
$global:demoSlot = & {IN} find Floe
& {IN} park $global:demoSlot
# bottom to top: File Explorer, Paint, Notepad
foreach ($demoH in ($demoDrag, $demoExpl, $demoPaint, $demoNote)) {{ & {IN} front $demoH; Start-Sleep -Milliseconds 400 }}
& {IN} cursor 260 640
Invoke-WebRequest -UseBasicParsing -Method Put -Uri {base}/put/prep.done -Body prepared | Out-Null
"""


def arm():
    """Starts demo_input with the events, waiting for the go (prep found the settings window)."""
    p = plan.build(NOTEPAD_TEXT, UBUNTU_TEXT)
    return write(EVENTS_FILE, events(p.ev)) + f"""Remove-Item {GO_FILE} -Force -ErrorAction SilentlyContinue
$global:demoPlayer = Start-Process -FilePath {IN} -ArgumentList 'play', '{EVENTS_FILE}', $global:demoSlot, '{GO_FILE}' -WindowStyle Hidden -PassThru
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
