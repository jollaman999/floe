# Inside the Ubuntu container: the first client side of the hero scene, the
# screen right of Windows. It accepts GNOME's permission dialog for the Floe
# client, puts the text editor in place,
# starts recording and says READY (the file OUT/ready); the host then plays
# the input on the Windows server (kvm/plan.py). Everything that happens
# here after that is the Floe client obeying that server; this script only
# watches the client's log for the cursor entering, and stops when the host
# says the play is over (the file OUT/done).
# With MONITORS=2 the container has two monitors side by side, and Files
# (Documents) goes on the first, Writer and Files (Pictures) on the second, for
# the scene where the server sits between them. The screen right of it is the
# macOS client (mac/).
# Writes OUT/take.mkv and OUT/marks.txt ("NAME SECONDS", seconds from the
# first recorded frame): dialog, ready, enter, end.
# usage: scene_kvm.py OUT
import json, os, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import desk
from layout import L

OUT = sys.argv[1]
CLIENT_LOG = "/tmp/client.err"
DIALOG = "xdg-desktop-portal-gnome"
EDITOR = "org.gnome.TextEditor"
EDITOR_AT = (110, 50)                              # clear of the dock
MONS = int(os.environ.get("MONITORS", "1"))
# HOTPLUG=1: one monitor at first; a second one is switched on during the
# play, at the plan's mon_add (OUT/plan.json), recorded to OUT/take2.mkv
HOTPLUG = os.environ.get("HOTPLUG") == "1"
W = int(os.environ.get("SCREEN", "1280x800").split("x")[0])
# x, y, width, height on the whole desktop (the second monitor starts at W)
# the lower part of both monitors stays clear: a file drag that goes over a
# window (Writer above all) is slowed down by its answers
FILES1_AT = (840, 40, 430, 420)               # no smaller than Files allows (380 high)
FILES2_AT = (W + 40, 60, 540, 420)
WRITER_AT = (W + 620, 50, 640, 560)
# HOTPLUG: on each monitor the text editor, Writer and Files, as the Mac has
# TextEdit and the Finder (mac/scene.py); the bottom rows stay clear for a
# drag to go by
ED_AT, WR_AT, FI_AT = (100, 40, 840, 480), (1000, 40, 860, 480), (1000, 540, 860, 400)

marks = []
t_rec = None


def d(*args):
    out = desk.send([str(a) for a in args])
    if out.startswith(("fail", "unknown")):
        raise RuntimeError(f"desk {args}: {out}")
    return out


def mark(name):
    marks.append((name, time.time() - t_rec))
    print(f"{marks[-1][1]:6.2f} {name}", flush=True)


def window(value, key="wmclass"):
    for w in json.loads(d("windows")):
        if w[key] == value:
            return w
    return None


def wait_window(value, present=True, timeout=30):
    end = time.time() + timeout
    while time.time() < end:
        if (window(value) is not None) == present:
            return window(value)
        time.sleep(0.1)
    sys.exit(f"scene: window {value!r} {'did not open' if present else 'still open'}")


def count(word):
    try:
        return sum(1 for l in open(CLIENT_LOG, errors="replace") if word in l)
    except OSError:
        return 0


def wait_count(word, n, timeout):
    end = time.time() + timeout
    while time.time() < end:
        if count(word) >= n:
            return True
        time.sleep(0.005)
    return False


def stop():
    out = d("stop").split()
    t0, t1 = float(out[1]), float(out[2])
    r = subprocess.run(["ffprobe", "-v", "error", "-count_packets", "-select_streams", "v:0", "-show_entries",
                        "stream=nb_read_packets", "-of", "csv=p=0", f"{OUT}/take.mkv"], capture_output=True, text=True)
    lag = (t1 - t0) - int(r.stdout.strip() or 0) / 25
    with open(f"{OUT}/marks.txt", "w") as f:
        for name, t in marks:
            f.write(f"{name} {t - lag:.3f}\n")
    print(f"recorded, startup lag {lag:.2f}s", flush=True)


dlg = wait_window(DIALOG)
d("move", *L["park"])
time.sleep(0.5)
t_rec = float(d("rec", f"{OUT}/take.mkv").split()[1])
time.sleep(1.0)
mark("dialog")
time.sleep(1.5)
dlg = window(DIALOG)
dx, dy = L["dlg_input"]
d("move", dlg["x"] + dx, dlg["y"] + dy, 1.0)
time.sleep(0.3)
d("click")
time.sleep(0.8)
dx, dy = L["dlg_share"]
d("move", dlg["x"] + dx, dlg["y"] + dy, 0.6)
time.sleep(0.3)
d("click")
wait_window(DIALOG, present=False)
d("move", *L["park"], 0.6)
if not wait_count("connected to", 1, 40):
    sys.exit("scene: the client did not connect to the server")
time.sleep(1.0)
mark("connected")

# The text editor, clear of the dock.
os.makedirs(os.path.expanduser("~/Documents"), exist_ok=True)
# no pointer acceleration, as on the Windows side: the server's moves land 1:1
subprocess.run(["gsettings", "set", "org.gnome.desktop.peripherals.mouse", "accel-profile", "flat"], check=False)
# a bigger editor font, so the typed and pasted lines read in the small picture
subprocess.run(["gsettings", "set", "org.gnome.TextEditor", "custom-font", "Ubuntu Mono 44"], check=False)
shown = []
if not HOTPLUG:
    subprocess.Popen(["gnome-text-editor", "--standalone", "--new-window"],
                     stdout=open("/tmp/editor.log", "w"), stderr=subprocess.STDOUT)
    wait_window(EDITOR)
    time.sleep(1.0)
    # The title can still change as the window opens (in some languages it does),
    # and the move goes by title: tried until the window is there.
    for _ in range(20):
        d("movewin", window(EDITOR)["title"], *EDITOR_AT)
        time.sleep(0.5)
        w = window(EDITOR)
        if abs(w["x"] - EDITOR_AT[0]) < 40 and abs(w["y"] - EDITOR_AT[1]) < 40:
            break
    else:
        sys.exit(f"scene: the editor stays at {w['x']},{w['y']}")
    shown = [("editor", EDITOR)]


def window_titled(title):
    for w in json.loads(d("windows")):
        if w["title"] == title:
            return w
    return None


def place(cmd, at, timeout=60):
    """Starts cmd and puts its new window at `at` (x, y, width, height)."""
    before = {w["title"] for w in json.loads(d("windows"))}
    subprocess.Popen(cmd, stdout=open(f"/tmp/{cmd[0]}.log", "a"), stderr=subprocess.STDOUT)
    end = time.time() + timeout
    while time.time() < end:
        new = [w for w in json.loads(d("windows")) if w["title"] not in before and w["type"] == 0 and w["title"]]
        if new:
            break
        time.sleep(0.3)
    else:
        sys.exit(f"scene: {cmd[0]} did not open a window")
    time.sleep(2.0)
    new = [w for w in json.loads(d("windows")) if w["title"] not in before and w["type"] == 0 and w["title"]]
    # an app can still size its window after it shows: placed until it stays
    held = 0
    for _ in range(40):
        d("placewin", new[0]["title"], *at)
        d("movewin", new[0]["title"], at[0], at[1])
        time.sleep(0.5)
        w = [v for v in json.loads(d("windows")) if v["title"] == new[0]["title"]]
        if w and all(abs(w[0][k] - v) < 40 for k, v in zip(("x", "y", "w", "h"), at)):
            held += 1
            if held >= 3:
                return w[0]
        else:
            held = 0
    sys.exit(f"scene: {cmd[0]} stays at {w}")


if MONS > 1:
    for sub in ("Documents", "Pictures"):
        os.makedirs(os.path.expanduser(f"~/{sub}"), exist_ok=True)
    f1 = place(["nautilus", "--new-window", os.path.expanduser("~/Documents")], FILES1_AT)
    wr = place(["libreoffice", "--writer", "--norestore", "--nologo"], WRITER_AT, timeout=120)
    f2 = place(["nautilus", "--new-window", os.path.expanduser("~/Pictures")], FILES2_AT)
    for name, w in (("files1", f1), ("writer", wr), ("files2", f2)):
        print(name, w["x"], w["y"], w["w"], w["h"], flush=True)
    # the editor in front again
    d("movewin", window(EDITOR)["title"], *EDITOR_AT)
if HOTPLUG:
    # On each monitor the text editor, Writer and Files (Documents on the
    # first, Pictures on the second); the second monitor's open once it is
    # there (below)
    notes = os.path.expanduser("~/Notes")
    for sub in ("Documents", "Pictures", "Notes"):
        os.makedirs(os.path.expanduser(f"~/{sub}"), exist_ok=True)
    for n in (1, 2):
        open(f"{notes}/notes-{n}.txt", "w").close()
    editor = ["gnome-text-editor", "--standalone"]
    writer = ["libreoffice", "--writer", "--norestore", "--nologo"]
    for key, cmd, at in (("ed1", editor + [f"{notes}/notes-1.txt"], ED_AT), ("wr1", writer, WR_AT),
                         ("fi1", ["nautilus", "--new-window", os.path.expanduser("~/Documents")], FI_AT)):
        w = place(cmd, at, timeout=120)
        print(key, w["title"], w["x"], w["y"], w["w"], w["h"], flush=True)
    later = [(["nautilus", "--new-window", os.path.expanduser("~/Pictures")], FI_AT),
             (editor + [f"{notes}/notes-2.txt"], ED_AT), (writer, WR_AT)]
time.sleep(1.0)
for name, cls in shown:
    w = window(cls)
    print(name, w["x"], w["y"], w["w"], w["h"], flush=True)
mark("editor")
# The pointer waits out of the way; the host's input moves it from here.
d("move", 1279, 799, 0.3)
time.sleep(0.5)
open(f"{OUT}/ready", "w").write("ready\n")
mark("ready")

if not wait_count("enter at", 1, float(os.environ.get("SCENE_WAIT", "120"))):
    mark("fail")
    stop()
    sys.exit("scene: the cursor never entered")
mark("enter")
t_enter = time.time()
pm = json.load(open(f"{OUT}/plan.json")) if HOTPLUG else {}
if HOTPLUG and "mon_add" in pm:
    # the second monitor at the plan's mon_add, timed from the start of the
    # play (OUT/go, written by record_kvm.sh as it lets the play go)
    while not os.path.exists(f"{OUT}/go"):
        time.sleep(0.05)
    t_go = float(open(f"{OUT}/go").read())
    time.sleep(max(0.0, t_go + 0.15 + pm["mon_add"] / 1000 - time.time()))
    t_mon = float(d("addmon", f"{OUT}/take2.mkv").split()[1])
    marks.append(("mon", t_mon - t_rec))
    print(f"{t_mon - t_rec:6.2f} mon", flush=True)
    # its windows, as the first monitor has them: all started at once, then
    # each put in its place as it shows (matched by the title it opens with)
    before = {w["title"] for w in json.loads(d("windows"))}
    for cmd, _ in later:
        subprocess.Popen(cmd, stdout=open(f"/tmp/{cmd[0]}.log", "a"), stderr=subprocess.STDOUT)
    want = {"notes-2": (W + ED_AT[0],) + ED_AT[1:], "LibreOffice": (W + WR_AT[0],) + WR_AT[1:],
            "Pictures": (W + FI_AT[0],) + FI_AT[1:]}
    end = time.time() + 60
    done = set()
    while len(done) < len(want) and time.time() < end:
        for w in json.loads(d("windows")):
            if w["title"] in before or w["type"] != 0:
                continue
            for key, at in want.items():
                if key in w["title"]:
                    d("placewin", w["title"], *at)
                    d("movewin", w["title"], at[0], at[1])
                    if all(abs(w[k] - v) < 40 for k, v in zip(("x", "y", "w", "h"), at)):
                        done.add(key)
        time.sleep(0.3)
    print("second monitor's windows in place:", sorted(done), flush=True)
end = time.time() + 240
while not os.path.exists(f"{OUT}/done"):
    if time.time() > end:
        mark("fail")
        stop()
        sys.exit("scene: the host never said the play was over")
    time.sleep(0.1)
time.sleep(1.0)
mark("end")
# the take first: the session may not outlive its second monitor going
stop()
if HOTPLUG and "mon_add" in pm:
    shutil.copy(CLIENT_LOG, f"{OUT}/client.log")
    d("stopmon")
