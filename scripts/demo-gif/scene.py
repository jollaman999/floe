# Inside the container: plays the demo and records it. The cursor, the keys
# and the clipboard come from the Floe client, which a scripted stand-in
# server (fake_server, fed through the FIFO /tmp/cmd) drives exactly as a
# real server would; desk.py only records, answers GNOME's permission
# dialog and finds windows.
# Writes OUT/take.mkv and OUT/marks.txt ("NAME SECONDS", seconds from the
# first recorded frame); post.py cuts the waits out by the marks.
# usage: scene.py OUT
import json, math, os, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import desk
from layout import L

OUT = sys.argv[1]
FS_LOG = "/tmp/fs.log"
CLIENT_LOG = "/tmp/client.err"
DIALOG = "xdg-desktop-portal-gnome"
EDITOR = "org.gnome.TextEditor"
TYPED = "Typed on the server's keyboard"
COPIED = "Copied on the server, pasted here"
SCREEN_W, SCREEN_H = (int(v) for v in os.environ["SCREEN"].split("x"))
STEP_MS = 16                                     # one motion step of the glide

# evdev key codes for what TYPED needs
KEYS = {"q": 16, "w": 17, "e": 18, "r": 19, "t": 20, "y": 21, "u": 22, "i": 23, "o": 24, "p": 25,
        "a": 30, "s": 31, "d": 32, "f": 33, "g": 34, "h": 35, "j": 36, "k": 37, "l": 38,
        "z": 44, "x": 45, "c": 46, "v": 47, "b": 48, "n": 49, "m": 50,
        " ": 57, "'": 40, ",": 51, ".": 52, "\n": 28}
SHIFT, CTRL, V = 42, 29, 47

marks = []
t_rec = None
seen = 0                                         # "ok"/"error" lines of fake_server taken


def d(*args):
    out = desk.send([str(a) for a in args])
    if out.startswith(("fail", "unknown")):
        raise RuntimeError(f"desk {args}: {out}")
    return out


def mark(name, *vals):
    marks.append((name, time.time() - t_rec, vals))
    print(f"{marks[-1][1]:6.2f} {name} {' '.join(map(str, vals))}", flush=True)


def fail(why):
    if t_rec is None:
        sys.exit("scene: " + why)
    mark("fail", why)
    stop()
    sys.exit("scene: " + why)


def answers():
    try:
        with open(FS_LOG, errors="replace") as f:
            return [l for l in f.read().splitlines() if l == "ok" or l.startswith("error")]
    except OSError:
        return []


def srv(*cmds, timeout=60):
    """Sends commands to fake_server and waits until it has answered them all."""
    global seen
    with open("/tmp/cmd", "w") as f:
        f.write("".join(c + "\n" for c in cmds))
    seen += len(cmds)
    end = time.time() + timeout
    while time.time() < end:
        a = answers()
        if len(a) >= seen:
            bad = [x for x in a[seen - len(cmds):seen] if x != "ok"]
            if bad:
                fail(f"fake_server: {bad[0]}")
            return
        time.sleep(0.005)
    fail(f"fake_server did not answer {cmds[0]!r}")


def window(key_value, key="wmclass"):
    for w in json.loads(d("windows")):
        if w[key] == key_value:
            return w
    return None


def wait_window(value, present=True, timeout=15, key="wmclass"):
    end = time.time() + timeout
    while time.time() < end:
        w = window(value, key)
        if (w is not None) == present:
            return w
        time.sleep(0.1)
    fail(f"window {value!r} {'did not open' if present else 'still open'}")


def log_has(text):
    try:
        return text in open(CLIENT_LOG, errors="replace").read()
    except OSError:
        return False


def catmull(pts, t):
    """A point at t in [0, 1] on a smooth curve through pts (uniform Catmull-Rom)."""
    n = len(pts) - 1
    s = min(t * n, n - 1e-9)
    i = int(s)
    u = s - i
    p0, p1, p2, p3 = (pts[max(i - 1, 0)], pts[i], pts[i + 1], pts[min(i + 2, n)])
    def f(a, b, c, e):
        return 0.5 * (2 * b + (-a + c) * u + (2 * a - 5 * b + 4 * c - e) * u * u + (-a + 3 * b - 3 * c + e) * u ** 3)
    return f(p0[0], p1[0], p2[0], p3[0]), f(p0[1], p1[1], p2[1], p3[1])


pos = [0, 0]


def glide_path(pts, secs):
    """Moves the server's cursor along a smooth curve through pts, easing in
    and out, in one small glide per STEP_MS."""
    pts = [tuple(pos)] + list(pts)
    steps = max(2, int(secs * 1000 / STEP_MS))
    cmds, prev = [], tuple(pos)
    for i in range(1, steps + 1):
        e = 0.5 - 0.5 * math.cos(math.pi * i / steps)
        x, y = catmull(pts, e)
        cur = (round(min(max(x, 0), SCREEN_W - 1)), round(min(max(y, 0), SCREEN_H - 1)))
        cmds.append(f"glide {prev[0]} {prev[1]} {cur[0]} {cur[1]} {STEP_MS}")
        prev = cur
    srv(*cmds, timeout=secs * 3 + 10)
    pos[:] = prev


def click():
    srv("button 1 down", "sleep 70", "button 1 up")


def type_text(text, pace=75):
    for ch in text:
        shift = ch.isupper()
        code = KEYS[ch.lower()]
        cmds = (["key 42 down", "sleep 15"] if shift else []) + [
            f"key {code} down", "sleep 25", f"key {code} up"] + (["sleep 15", "key 42 up"] if shift else [])
        srv(*cmds, f"sleep {pace - 25}")


def stop():
    out = d("stop").split()
    t0, t1 = float(out[1]), float(out[2])
    # Frames recorded, at 25 a second, against the wall time recorded: the
    # difference is the startup delay before the first frame.
    r = subprocess.run(["ffprobe", "-v", "error", "-count_packets", "-select_streams", "v:0", "-show_entries",
                        "stream=nb_read_packets", "-of", "csv=p=0", f"{OUT}/take.mkv"],
                       capture_output=True, text=True)
    frames = int(r.stdout.strip() or 0)
    lag = (t1 - t0) - frames / 25
    with open(f"{OUT}/marks.txt", "w") as f:
        for name, t, vals in marks:
            f.write(" ".join([name, f"{t - lag:.2f}", *map(str, vals)]) + "\n")
    print(f"recorded {frames} frames, startup lag {lag:.2f}s", flush=True)


with open("/tmp/clip.txt", "w") as f:
    f.write(COPIED)
# The client asked for the input and the clipboard when it started; GNOME
# shows its Remote Desktop dialog until it is answered.
dlg = wait_window(DIALOG, timeout=30)
d("move", *L["park"])
time.sleep(0.5)
# The scripted server waits for the client's first keepalive; the client
# connects once the portal session is open.
t_rec = float(d("rec", f"{OUT}/take.mkv").split()[1])
time.sleep(1.0)
mark("dialog")
time.sleep(1.5)                                  # the dialog finishes opening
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
end = time.time() + 30
while not any("hello" in l for l in open(FS_LOG, errors="replace").read().splitlines()) and time.time() < end:
    time.sleep(0.2)
time.sleep(1.5)
mark("ready")

# The text editor, in place, with a bigger font so it reads in the GIF.
subprocess.Popen(["gnome-text-editor", "--standalone", "--new-window"],
                 stdout=open("/tmp/editor.log", "w"), stderr=subprocess.STDOUT)
e = wait_window(EDITOR, timeout=30)
time.sleep(1.0)
e = window(EDITOR)
d("movewin", e["title"], *L["editor_at"])
time.sleep(1.0)
e = window(EDITOR)
mark("editor", e["x"], e["y"], e["w"], e["h"])
time.sleep(1.0)

# The cursor comes in from the left edge.
srv("enter 0 420")
pos[:] = [0, 420]
time.sleep(0.4)
mark("enter")
tx, ty = e["x"] + L["editor_text"][0], e["y"] + L["editor_text"][1]
glide_path([(180, 600), (560, 660), (1000, 540), (tx + 150, ty + 60), (tx, ty)], 3.6)
time.sleep(0.3)
click()
time.sleep(0.5)
mark("typing")
type_text(TYPED)
srv("tap 28")
time.sleep(0.5)
mark("typed")
# Copy on the server, paste here.
srv("offer text/plain;charset=utf-8 /tmp/clip.txt")
time.sleep(1.2)
mark("offer")
srv("key 29 down", "sleep 40", "tap 47", "sleep 40", "key 29 up")
time.sleep(1.5)
mark("pasted")
# Back to the left edge and off.
glide_path([(tx - 120, ty + 200), (400, 640), (150, 520), (0, 430)], 3.0)
time.sleep(0.2)
srv("leave")
time.sleep(1.5)
mark("end")
stop()
