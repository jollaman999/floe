# Inside the Ubuntu container: the client side of the hero scene. It accepts
# GNOME's permission dialog for the Floe client, puts a text editor in place,
# starts recording and says READY (the file OUT/ready); the host then plays
# the input on the Windows server (kvm/plan.py). Everything that happens
# here after that is the Floe client obeying that server; this script only
# watches the client's log for the cursor entering and leaving (six times:
# the offset check twice, text, an image, files, a file drag).
# Writes OUT/take.mkv and OUT/marks.txt ("NAME SECONDS", seconds from the
# first recorded frame): dialog, ready, enter, leave, end.
# usage: scene_kvm.py OUT
import json, os, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import desk
from layout import L

OUT = sys.argv[1]
CLIENT_LOG = "/tmp/client.err"
DIALOG = "xdg-desktop-portal-gnome"
EDITOR = "org.gnome.TextEditor"
EDITOR_AT = (250, 70)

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

# Three windows, bottom to top: the text editor, Writer and Files. Each
# shows a bit of its title bar, which the Windows side clicks to bring it up.
WRITER = "libreoffice-writer"
FILES = "org.gnome.Nautilus"
EDITOR_AT, WRITER_AT, FILES_AT = (110, 50), (300, 150), (370, 230)   # the editor clear of the dock
os.makedirs(os.path.expanduser("~/Documents"), exist_ok=True)
# a bigger editor font, so the typed and pasted lines read in the small picture
subprocess.run(["gsettings", "set", "org.gnome.TextEditor", "custom-font", "Ubuntu Mono 28"], check=False)
subprocess.Popen(["gnome-text-editor", "--standalone", "--new-window"],
                 stdout=open("/tmp/editor.log", "w"), stderr=subprocess.STDOUT)
e = wait_window(EDITOR)
time.sleep(1.0)
d("movewin", window(EDITOR)["title"], *EDITOR_AT)
subprocess.Popen(["libreoffice", "--writer", "--norestore", "--nologo"],
                 stdout=open("/tmp/writer.log", "w"), stderr=subprocess.STDOUT)
o = wait_window(WRITER, timeout=90)
time.sleep(3.0)
d("movewin", window(WRITER)["title"], *WRITER_AT)
subprocess.Popen(["nautilus", "--new-window", os.path.expanduser("~/Documents")],
                 stdout=open("/tmp/nautilus.log", "w"), stderr=subprocess.STDOUT)
n = wait_window(FILES)
time.sleep(2.0)
d("movewin", window(FILES)["title"], *FILES_AT)
time.sleep(1.0)
for name, w in (("editor", window(EDITOR)), ("writer", window(WRITER)), ("files", window(FILES))):
    print(name, w["x"], w["y"], w["w"], w["h"], flush=True)
mark("editor")
# The pointer waits out of the way; the host's input moves it from here.
d("move", 1279, 799, 0.3)
time.sleep(0.5)
open(f"{OUT}/ready", "w").write("ready\n")
mark("ready")

if not wait_count("enter at", 1, 90):
    mark("fail")
    stop()
    sys.exit("scene: the cursor never entered")
mark("enter")
if not wait_count("floe client: leave", 6, 150):
    mark("fail")
    stop()
    sys.exit("scene: the cursor did not come back six times")
mark("leave")
time.sleep(3.0)
mark("end")
stop()
