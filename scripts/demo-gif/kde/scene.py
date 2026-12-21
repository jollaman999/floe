# Inside the KDE container: the Kubuntu client side of the hero scene, the
# screen right of the Ubuntu one. It puts LibreOffice Writer and Dolphin side
# by side, starts recording the X screen and
# says READY (the file OUT/ready); the host then plays the input on the
# Windows server (kvm/plan.py). Everything after that is the Floe client
# obeying that server; this script only watches the client's log for the
# cursor entering, and stops when the host says the play is over (OUT/done).
# Writes OUT/take.mkv and OUT/marks.txt ("NAME SECONDS", seconds from the
# first recorded frame): connected, ready, enter, end.
# usage: scene.py OUT
import os, subprocess, sys, time

OUT = sys.argv[1]
CLIENT_LOG = "/tmp/client.err"
W, H = (int(v) for v in os.environ.get("SCREEN", "1280x800").split("x"))
WRITER_AT, FILES_AT = (60, 150, 560, 520), (640, 230, 620, 470)   # x, y, width, height

marks = []
t_rec = None
rec = None


def xdo(*args):
    return subprocess.run(["xdotool", *map(str, args)], capture_output=True, text=True).stdout.strip()


def mark(name):
    marks.append((name, time.time() - t_rec))
    print(f"{marks[-1][1]:6.2f} {name}", flush=True)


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


def wait_window(cls, timeout=90):
    end = time.time() + timeout
    while time.time() < end:
        ids = xdo("search", "--onlyvisible", "--class", cls).split()
        if ids:
            return ids[-1]
        time.sleep(0.3)
    sys.exit(f"scene: no {cls} window")


def place(wid, x, y, w, h):
    xdo("windowactivate", "--sync", wid)
    if f"Geometry: {W}x" in xdo("getwindowgeometry", wid):
        # Writer starts maximized: a double click on its title bar puts it back
        xdo("mousemove", W // 2, 12)
        xdo("click", "--repeat", "2", "--delay", "80", "1")
        time.sleep(1.0)
    xdo("windowsize", wid, w, h)
    xdo("windowmove", wid, x, y)
    xdo("windowactivate", "--sync", wid)


def stop():
    t1 = time.time()
    rec.communicate(b"q", timeout=30)
    r = subprocess.run(["ffprobe", "-v", "error", "-count_packets", "-select_streams", "v:0", "-show_entries",
                        "stream=nb_read_packets", "-of", "csv=p=0", f"{OUT}/take.mkv"], capture_output=True, text=True)
    lag = (t1 - t_rec) - int(r.stdout.strip() or 0) / 25
    with open(f"{OUT}/marks.txt", "w") as f:
        for name, t in marks:
            f.write(f"{name} {t - lag:.3f}\n")
    print(f"recorded, startup lag {lag:.2f}s", flush=True)


xdo("mousemove", W - 1, H - 1)
rec = subprocess.Popen(["ffmpeg", "-loglevel", "error", "-y", "-f", "x11grab", "-draw_mouse", "1", "-framerate", "25",
                        "-video_size", f"{W}x{H}", "-i", os.environ["DISPLAY"], "-c:v", "libx264rgb", "-preset",
                        "ultrafast", "-qp", "0", f"{OUT}/take.mkv"], stdin=subprocess.PIPE)
t_rec = time.time()
if not wait_count("connected to", 1, 60):
    sys.exit("scene: the client did not connect to the server")
mark("connected")
os.makedirs(os.path.expanduser("~/Documents"), exist_ok=True)
subprocess.Popen(["libreoffice", "--writer", "--norestore", "--nologo"],
                 stdout=open("/tmp/writer.log", "w"), stderr=subprocess.STDOUT)
w = wait_window("libreoffice", timeout=120)
time.sleep(4.0)
place(w, *WRITER_AT)
subprocess.Popen(["dolphin", "--new-window", os.path.expanduser("~/Documents")],
                 stdout=open("/tmp/dolphin.log", "w"), stderr=subprocess.STDOUT)
f = wait_window("dolphin")
time.sleep(2.0)
place(f, *FILES_AT)
time.sleep(1.0)
for name, wid in (("writer", w), ("files", f)):
    print(name, xdo("getwindowgeometry", wid).replace("\n", " "), flush=True)
xdo("mousemove", W - 1, H - 1)
time.sleep(0.5)
open(f"{OUT}/ready", "w").write("ready\n")
mark("ready")

if not wait_count("enter at", 1, 120):
    mark("fail")
    stop()
    sys.exit("scene: the cursor never entered")
mark("enter")
end = time.time() + 180
while not os.path.exists(f"{OUT}/done"):
    if time.time() > end:
        mark("fail")
        stop()
        sys.exit("scene: the host never said the play was over")
    time.sleep(0.1)
time.sleep(1.0)
mark("end")
stop()
