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

VERSION = "0.4.0"
TABS = ("connection", "screens", "switching", "files", "program", "updates")
SECRET = "abcde-fghjk-mnpqr-stuvw-xyz23-45678"
AT = (600, 130)                                   # the window's top left corner


def prep(lang, theme, port):
    return f"""
Get-Process floe, demo_input -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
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
    "en": dict(tabs=(96, 210, 320, 418, 512, 620), show=(481, 436), copy=(628, 436),
               held=(461, 183), only=(593, 183), shift=(542, 243),
               hotkey=(620, 361), hotkey_only=(620, 302), dark=(626, 236), light=(562, 236)),
    "ko": dict(tabs=(79, 170, 277, 385, 491, 612), show=(440, 443), copy=(629, 443),
               held=(508, 183), only=(611, 183), shift=(530, 243),
               hotkey=(611, 357), hotkey_only=(611, 298), dark=(619, 236), light=(549, 236)),
    "ja": dict(tabs=(70, 146, 251, 369, 480, 607), show=(444, 443), copy=(622, 443),
               held=(445, 183), only=(589, 183), shift=(534, 243),
               hotkey=(622, 357), hotkey_only=(622, 298), dark=(619, 236), light=(543, 236)),
    "zh-CN": dict(tabs=(84, 186, 302, 419, 520, 622), show=(490, 422), copy=(630, 422),
                  held=(497, 183), only=(604, 183), shift=(549, 243),
                  hotkey=(622, 357), hotkey_only=(622, 298), dark=(626, 236), light=(564, 236)),
}
START = (350, 640)                                # the cursor at the start of each film: over nothing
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
    plan.drag(p, *at((428, y)), *at((120, y)), ms=900)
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
    press((634, 180), 0.9)
    press((634, 180), 0.9)
    press((581, 239), 0.2)
    p.type("8", pace=90)
    p.key(plan.VK["g"], shift=True)
    p.rest(1.4)
    begin(4)                                      # the languages, the other theme and back
    press((550, 180), 1.4)
    p.key(0x1B)
    p.rest(0.5)
    there, back = ("light", "dark") if theme == "dark" else ("dark", "light")
    press(c[there], 1.6)
    press(c[back], 1.3)
    begin(5)                                      # a check now, the automatic one off and on, how often
    press((353, 314), 1.6)
    press((634, 393), 0.9)
    press((634, 393), 0.9)
    press((580, 446), 1.4)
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
CROP = (AT[0] + 4, AT[1] + 1, 698, 784)           # x, y, width, height: the window


def cut(lang, theme, d, out):
    from PIL import Image, ImageChops
    marks = {k: v / 1000 for k, v in film(lang, theme).marks.items()}
    times = [(int(i), float(t)) for i, t in (l.split() for l in open(f"{d}/times.txt"))]
    times = [(i, t) for i, t in times if os.path.exists(f"{d}/{i:05d}.ppm")]
    x, y = AT[0] + START[0], AT[1] + START[1]
    spot = lambda i: Image.open(f"{d}/{i:05d}.ppm").convert("RGB").crop((x - 4, y - 4, x + 20, y + 24))
    first = spot(times[0][0])
    t0 = next(t for i, t in times if ImageChops.difference(first, spot(i)).getbbox())
    tail = {"en": ""}.get(lang, "." + lang)
    for name in TABS:
        a, b = t0 + marks[name], t0 + marks[name + "_end"]
        lst = f"{d}/{name}.txt"
        part = [(i, t) for i, t in times if a <= t <= b]
        with open(lst, "w") as f:
            for (i, t), n in zip(part, [t for _, t in part[1:]] + [b]):
                f.write(f"file '{i:05d}.ppm'\nduration {n - t:.3f}\n")
        gif = f"{out}/settings-{name}{tail}-{VERSION}{'-dark' if theme == 'dark' else ''}.gif"
        cx, cy, w, h = CROP
        subprocess.run(["ffmpeg", "-y", "-v", "error", "-f", "concat", "-i", lst, "-filter_complex",
                        f"fps={FPS},crop={w}:{h}:{cx}:{cy},split[a][b];[a]palettegen=max_colors=200:stats_mode=full[p];"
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
