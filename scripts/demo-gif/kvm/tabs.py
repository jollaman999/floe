# The settings window's tab GIFs: one short film of each tab, played in the
# Windows VM (kvm/vm.md) by demo_input like the hero scene (plan.py).
# record_tabs.sh runs all of it.
#   tabs.py prep LANG THEME PORT        the PowerShell that opens the settings
#                                    window at AT, with settings of its own
#                                    that touch no running Floe
#   tabs.py helper                   the PowerShell that installs the Floe input
#                                    helper from prep's floe.exe and settings
#   tabs.py play LANG THEME          the PowerShell that plays the film
#   tabs.py cut LANG THEME DIR OUT   the GIFs OUT/settings-TAB-VERSION
#                                    [.LANG][-dark].gif out of DIR (cap.py's
#                                    frames and times.txt)
import os, subprocess, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import plan
from guest import EVENTS_FILE, IN, events, write

VERSION = "0.4.2"
TABS = ("connection", "screens", "switching", "files", "program", "updates")
SECRET = "abcde-fghjk-mnpqr-stuvw-xyz23-45678"
AT = (600, 130)                                   # the window's top left corner


def prep(lang, theme, port):
    return f"""
Get-Process floe, demo_input, notepad, mspaint, Microsoft.Lightbox -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
# folder windows a stopped record_kvm.sh left, which would cover the settings window
foreach ($demoWin in (New-Object -ComObject Shell.Application).Windows()) {{ try {{ $demoWin.Quit() }} catch {{ }} }}
Start-Sleep -Seconds 1
$ProgressPreference = 'SilentlyContinue'
netsh advfirewall set allprofiles state off | Out-Null
foreach ($demoF in 'floe.exe', 'demo_input.exe') {{ Invoke-WebRequest -UseBasicParsing -Uri http://host.lan:8077/file/$demoF -OutFile C:\\floe\\$demoF }}
foreach ($demoF in 'opengl32.dll', 'libgallium_wgl.dll') {{ if (-not (Test-Path C:\\floe\\$demoF)) {{ Invoke-WebRequest -UseBasicParsing -Uri http://host.lan:8077/file/$demoF -OutFile C:\\floe\\$demoF }} }}
& {IN} noaccel
$demoIso = 'C:\\floe\\iso'
# all of the last take but server.key, which the client took on first use
Get-ChildItem $demoIso -Recurse -File -Exclude server.key -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$demoIso\\appdata\\floe", "$demoIso\\local", "$demoIso\\temp" | Out-Null
[IO.File]::WriteAllText("$demoIso\\appdata\\floe\\floe.conf", "role = server`nlanguage = {lang}`ntheme = {theme}`nsecret = {SECRET}`nlisten = 0.0.0.0:{port}`nclient.ubuntu.side = right`n", (New-Object Text.UTF8Encoding $false))
function demoFloe($what) {{
    $demoPsi = New-Object Diagnostics.ProcessStartInfo 'cmd.exe'
    $demoPsi.Arguments = "/c C:\\floe\\floe.exe $what > $demoIso\\$what.log 2>&1"
    $demoPsi.UseShellExecute = $false
    $demoPsi.CreateNoWindow = $true
    $demoPsi.EnvironmentVariables['APPDATA'] = "$demoIso\\appdata"
    $demoPsi.EnvironmentVariables['LOCALAPPDATA'] = "$demoIso\\local"
    $demoPsi.EnvironmentVariables['TEMP'] = "$demoIso\\temp"
    $demoPsi.EnvironmentVariables['TMP'] = "$demoIso\\temp"
    $demoPsi.EnvironmentVariables['GALLIUM_DRIVER'] = 'llvmpipe'
    $demoPsi.EnvironmentVariables['LP_NUM_THREADS'] = '0'
    [void][Diagnostics.Process]::Start($demoPsi)
}}
for ($demoI = 0; $demoI -lt 20; $demoI++) {{ if ((& {IN} find 'Floe ') -eq '0') {{ break }}; Start-Sleep -Seconds 1 }}
demoFloe server
Start-Sleep -Seconds 6
demoFloe settings
$global:demoSlot = '0'
for ($demoI = 0; $demoI -lt 60; $demoI++) {{ $global:demoSlot = & {IN} find 'Floe '; if ($global:demoSlot -ne '0') {{ break }}; Start-Sleep -Seconds 1 }}
if ($global:demoSlot -eq '0') {{ throw 'the settings window did not open' }}
Start-Sleep -Seconds 2
{write(EVENTS_FILE, events([(0, 4, *AT), (300, 3, AT[0] + 350, AT[1] + 700)]))}& {IN} play {EVENTS_FILE} $global:demoSlot
"""


# The Program tab shows the helper "On and running". RunAs asks nothing in a
# guest set up as in vm.md.
def helper():
    return r"""$demoP = Start-Process C:\floe\floe.exe -ArgumentList 'service', 'install', '--from', 'C:\floe\iso\appdata\floe\floe.conf' -Verb RunAs -PassThru -Wait
if ($demoP.ExitCode -eq 0) { 'helper installed' } else { "floe service install: exit $($demoP.ExitCode)" }
"""


# Where things are in each language, offsets from the window's top left corner
# measured on the VM: the tabs (at plan.TAB_Y), then what each film presses; the Screens
# tab's are in plan.SCREENS_TAB.
AT_LANG = {
    "en": dict(tabs=(86, 200, 309, 407, 501, 609), show=(472, 375), copy=(617, 375),
               held=(451, 150), only=(583, 150), shift=(531, 196),
               hotkey_only=(609, 254), dark=(616, 200), light=(552, 200)),
    "ko": dict(tabs=(68, 159, 267, 374, 480, 602), show=(431, 389), copy=(619, 389),
               held=(498, 150), only=(601, 150), shift=(520, 196),
               hotkey_only=(600, 247), dark=(609, 200), light=(539, 200)),
    "ja": dict(tabs=(60, 135, 241, 360, 470, 596), show=(435, 389), copy=(612, 389),
               held=(435, 150), only=(579, 150), shift=(523, 196),
               hotkey_only=(612, 247), dark=(609, 200), light=(533, 200)),
    "zh-CN": dict(tabs=(73, 175, 291, 409, 510, 612), show=(480, 361), copy=(620, 361),
                  held=(487, 150), only=(594, 150), shift=(537, 196),
                  hotkey_only=(612, 247), dark=(616, 200), light=(554, 200)),
}
START = (350, 665)                                # the cursor at the start of each film: over nothing
ALT = 0x12


def film(lang, theme):
    """The six films one after another in one play: each opens its tab from
    another one, does what the tab is for, and is cut out between its marks."""
    c, s = AT_LANG[lang], plan.SCREENS_TAB[lang]
    at = lambda xy: (AT[0] + xy[0], AT[1] + xy[1])
    p = plan.Plan(at(START))

    def press(xy, wait):
        p.move(*at(xy), overshoot=False)
        p.rest(0.12)
        p.click()
        p.rest(wait)

    def tab(i, wait=1.1):
        press((c["tabs"][i], plan.TAB_Y), wait)

    def begin(i):
        """The end of a film and the start of the next one."""
        if i:
            p.mark(TABS[i - 1] + "_end")
        p.move(*at(START))
        p.rest(3.5)                               # the "Saved" note of the last film goes
        p.mark(TABS[i])
        p.rest(0.5)
        tab(i)

    p.rest(1.0)
    tab(1)
    begin(0)                                      # the secret shown, copied and hidden again
    press(c["show"], 1.4)
    press(c["copy"], 2.8)                         # until "Copied", which moves the buttons, is gone
    press(c["show"], 1.2)
    begin(1)                                      # a screen dragged to the other side, one more added
    y = s["box"]
    plan.drag(p, *at((418, y)), *at((110, y)), ms=900)
    p.rest(1.0)
    press(s["name"], 0.2)
    p.type("macos", pace=70)
    press(s["add"], 7.5)                           # the server takes it by starting again; Ubuntu comes back
    begin(2)                                      # with a key held, which key, by hotkey only and the hotkey
    press(c["held"], 1.0)
    press(c["shift"], 1.0)
    press(c["only"], 1.0)
    press(c["hotkey_only"], 0.7)
    for vk, on in ((plan.CTRL, 1), (ALT, 1), (plan.VK["n"], 1), (plan.VK["n"], 0), (ALT, 0), (plan.CTRL, 0)):
        p.ev.append((round(p.t), 1, vk, on))
        p.rest(0.09)
    p.rest(1.5)
    begin(3)                                      # notifications off and on, the largest copy
    press((625, 155), 0.9)
    press((625, 155), 0.9)
    press((571, 214), 0.2)
    p.type("8", pace=90)
    p.key(plan.VK["g"], shift=True)
    p.rest(1.4)
    begin(4)                                      # the languages, the other theme and back
    press((540, 152), 1.4)
    p.key(0x1B)
    p.rest(0.5)
    there, back = ("light", "dark") if theme == "dark" else ("dark", "light")
    press(c[there], 1.6)
    press(c[back], 1.3)
    begin(5)                                      # a check now, the automatic one off and on, how often
    press((342, 288), 1.6)
    press((625, 357), 0.9)
    press((625, 357), 0.9)
    press((570, 402), 1.4)
    p.key(0x1B)
    p.rest(3.0)
    p.mark(TABS[5] + "_end")
    p.rest(0.5)
    return p


# The cursor waits outside the window until the play's first event sets it at
# START: the first frame that shows it there is the start of the play.
def play(lang, theme):
    return f"""& {IN} cursor 300 900
Start-Sleep -Milliseconds 1200
{write(EVENTS_FILE, events(film(lang, theme).ev))}& {IN} play {EVENTS_FILE} $global:demoSlot
"""


FPS = 20
CROP = (AT[0] + 4, AT[1] + 1, 678, 704)           # x, y, width, height: the window


def cut(lang, theme, d, out):
    from PIL import Image, ImageChops
    marks = {k: v / 1000 for k, v in film(lang, theme).marks.items()}
    times = [(int(i), float(t)) for i, t in (l.split() for l in open(f"{d}/times.txt"))]
    # the window out of each frame of the take, numbered as times.txt has them
    cx, cy, w, h = CROP
    subprocess.run(["ffmpeg", "-y", "-v", "error", "-i", f"{d}/take.mkv", "-vf", f"crop={w}:{h}:{cx}:{cy}",
                    "-fps_mode", "passthrough", "-start_number", "0", f"{d}/%05d.png"], check=True)
    times = [(i, t) for i, t in times if os.path.exists(f"{d}/{i:05d}.png")]
    x, y = AT[0] + START[0] - cx, AT[1] + START[1] - cy
    spot = lambda i: Image.open(f"{d}/{i:05d}.png").convert("RGB").crop((x - 4, y - 4, x + 20, y + 24))
    first = spot(times[0][0])
    t0 = next(t for i, t in times if ImageChops.difference(first, spot(i)).getbbox())
    tail = {"en": ""}.get(lang, "." + lang)
    for name in TABS:
        a, b = t0 + marks[name], t0 + marks[name + "_end"]
        lst = f"{d}/{name}.txt"
        part = [(i, t) for i, t in times if a <= t <= b]
        with open(lst, "w") as f:
            for (i, t), n in zip(part, [t for _, t in part[1:]] + [b]):
                f.write(f"file '{i:05d}.png'\nduration {n - t:.3f}\n")
        gif = f"{out}/settings-{name}{tail}-{VERSION}{'-dark' if theme == 'dark' else ''}.gif"
        subprocess.run(["ffmpeg", "-y", "-v", "error", "-f", "concat", "-i", lst, "-filter_complex",
                        f"fps={FPS},split[a][b];[a]palettegen=max_colors=200:stats_mode=full[p];"
                        "[b][p]paletteuse=dither=none:diff_mode=rectangle", "-loop", "0", gif], check=True)
        print(f"{gif} {b - a:.1f}s {os.path.getsize(gif) / 1e6:.2f}MB")


if __name__ == "__main__":
    what, lang, theme = (sys.argv[1:4] + ["", ""])[:3]
    if what == "helper":
        sys.stdout.write(helper())
    elif what == "prep":
        sys.stdout.write(prep(lang, theme, sys.argv[4]))
    elif what == "play":
        sys.stdout.write(play(lang, theme))
    elif what == "cut":
        cut(lang, theme, *sys.argv[4:6])
