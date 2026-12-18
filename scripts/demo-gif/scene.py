# Inside the container: plays the demo and records it. The cursor, the keys
# and the clipboard come from the Floe client, which a scripted stand-in
# server (fake_server, fed through the FIFO /tmp/cmd) drives exactly as a
# real server would; desk.py only records, answers GNOME's permission
# dialog and finds windows.
# Writes OUT/take.mkv and OUT/marks.txt ("NAME SECONDS", seconds from the
# first recorded frame); post.py cuts the waits out by the marks.
# usage: scene.py OUT
import json, math, os, random, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import desk
from layout import L

OUT = sys.argv[1]
FS_LOG = "/tmp/fs.log"
CLIENT_LOG = "/tmp/client.err"
DIALOG = "xdg-desktop-portal-gnome"
EDITOR = "org.gnome.TextEditor"
WRITER = "libreoffice-writer"
FILES = "org.gnome.Nautilus"
LANG = os.environ.get("DEMO_LANG", "en")
# Key taps cannot type CJK without an input method, so the typed line is
# ASCII in every take; the pasted line travels as UTF-8 in the language.
TYPED = "Typed on the server's keyboard" if LANG == "en" else "Hello Floe"
COPIED = {"en": "Copied on the server, pasted here",
          "ko": "서버에서 복사해 여기에 붙여넣음",
          "ja": "サーバーでコピーして、ここに貼り付けました",
          "zh-CN": "在服务器上复制,在这里粘贴"}[LANG]
SCREEN_W, SCREEN_H = (int(v) for v in os.environ["SCREEN"].split("x"))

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


FLOE = os.path.expanduser("~/bin/floe")
SETTINGS = "floe"
SETTINGS_ENV = dict(os.environ, XDG_CONFIG_HOME="/tmp/settings-demo")
# Colours of the settings window's layout box (light theme).
SELECTED, OTHER, HERE, WHITE = (26, 95, 180), (98, 140, 196), (222, 228, 237), (255, 255, 255)


def boxes(w):
    """Finds, on a shot of the settings window `w`, the layout box's screens
    (selected client, other client, this computer: x0 y0 x1 y1) and the row
    of the field that names a new screen (x0 x1 y)."""
    from PIL import Image
    time.sleep(0.12)                             # the window draws a drop on its next frame
    d("shot", "/tmp/layout.png")
    im = Image.open("/tmp/layout.png").convert("RGB")
    px = im.load()
    x, top, bottom = w["x"] + 30, w["y"] + 120, min(w["y"] + w["h"], SCREEN_H) - 1
    # The layout box: the tallest white run down a column near the left edge.
    best, y = (0, 0), top
    while y < bottom:
        if px[x, y] == WHITE:
            y0 = y
            while y < bottom and px[x, y] == WHITE:
                y += 1
            best = max(best, (y - y0, y0))
        y += 1
    ch, cy0 = best
    out = {}
    for name, colour in (("selected", SELECTED), ("other", OTHER), ("here", HERE)):
        pts = [(i, j) for j in range(cy0, cy0 + ch, 2) for i in range(w["x"], w["x"] + w["w"], 2)
               if px[i, j] == colour]
        if pts:
            xs, ys = [p[0] for p in pts], [p[1] for p in pts]
            out[name] = (min(xs), min(ys), max(xs), max(ys))
    # The name field: the first long white run on a row below the layout box
    # (the hint text inside it breaks the run for a few pixels).
    for j in range(cy0 + ch + 5, bottom):
        runs, s, last = [], None, None
        for i in range(w["x"] + 20, w["x"] + w["w"] - 20):
            if px[i, j] == WHITE:
                if s is None or i - last > 8:
                    if s is not None:
                        runs.append((s, last))
                    s = i
                last = i
        if s is not None:
            runs.append((s, last))
        long = [r for r in runs if r[1] - r[0] > 100]
        if long:
            out["field"] = (long[0][0], long[0][1], j + 8)
            break
    print("boxes", out, flush=True)
    return out


def drag(box, to, secs=0.45):
    """Takes hold of `box` in its middle and drops its middle at `to`."""
    cx, cy = (box[0] + box[2]) / 2, (box[1] + box[3]) / 2
    d("move", cx, cy, 0.25)
    d("drag", cx, cy, to[0], to[1], secs)


pos = [0, 0]
rng = random.Random(7)


def min_jerk(u):
    return 10 * u ** 3 - 15 * u ** 4 + 6 * u ** 5


def stroke(p0, p1, secs, curve, noise):
    """The points of one aimed movement from p0 to p1, one per millisecond:
    a minimum jerk speed profile (a quick start, the peak speed in the
    middle, a soft landing), bent sideways by `curve` of the distance, with a
    little hand tremor."""
    n = max(2, int(secs * 1000))
    dx, dy = p1[0] - p0[0], p1[1] - p0[1]
    dist = math.hypot(dx, dy) or 1.0
    px, py = -dy / dist, dx / dist
    out, jx, jy = [], 0.0, 0.0
    for i in range(1, n + 1):
        u = i / n
        s = min_jerk(u)
        side = curve * dist * math.sin(math.pi * s)
        jx = 0.9 * jx + rng.uniform(-1, 1) * noise
        jy = 0.9 * jy + rng.uniform(-1, 1) * noise
        fade = 1 - u ** 4                         # the hand is steady at the target
        out.append((p0[0] + dx * s + px * side + jx * fade, p0[1] + dy * s + py * side + jy * fade))
    return out


def human_move(tx, ty, secs=None, overshoot=True):
    """Moves the server's cursor like a hand on a 1000 Hz mouse: a quick
    flick that may overshoot a little, then a small correction onto the
    target, one motion datagram per millisecond."""
    p0 = tuple(pos)
    dist = math.hypot(tx - p0[0], ty - p0[1])
    if dist < 2:
        return
    secs = secs or 0.16 + 0.095 * math.log2(dist / 30 + 1)
    curve = rng.choice((-1, 1)) * rng.uniform(0.03, 0.07)
    pts = []
    if overshoot and dist > 150:
        ux, uy = (tx - p0[0]) / dist, (ty - p0[1]) / dist
        o = rng.uniform(9, 16)
        aim = (tx + ux * o, ty + uy * o)
        pts += stroke(p0, aim, secs, curve, 0.35)
        pts += stroke(aim, (tx, ty), 0.14, 0.0, 0.1)
    else:
        pts += stroke(p0, (tx, ty), secs, curve, 0.3)
    cmds = []
    for x, y in pts:
        x = min(max(round(x), 0), SCREEN_W - 1)
        y = min(max(round(y), 0), SCREEN_H - 1)
        cmds.append(f"glide {x} {y} {x} {y} 1")
    cmds[-1] = f"glide {tx} {ty} {tx} {ty} 1"
    srv(*cmds, timeout=len(cmds) / 100 + 15)
    pos[:] = [tx, ty]


def rest(secs):
    srv(f"sleep {int(secs * 1000)}")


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


with open("/tmp/clip.txt", "w", encoding="utf-8") as f:
    f.write(COPIED)
# What the server copies as files: two texts and a picture.
os.makedirs("/tmp/share", exist_ok=True)
for name, text in (("notes.txt", "Floe: one mouse and keyboard, several computers.\n"),
                   ("todo.txt", "1. Cross the screen edge\n2. Paste on the other computer\n")):
    with open(f"/tmp/share/{name}", "w") as f:
        f.write(text)
subprocess.run(["cp", "/assets/floe-128.png", "/tmp/share/logo.png"], check=True)
# The settings the window shows: a server with one client, the laptop, on
# its right, lined up by the middles so a drop keeps its offset.
os.makedirs("/tmp/settings-demo/floe", exist_ok=True)
with open("/tmp/settings-demo/floe/floe.conf", "w") as f:
    f.write("role = server\nsecret = abcde-fghjk-mnpqr-stuvw-xyz23-45678\nlisten = 0.0.0.0:24801\n"
            "client.laptop.side = right\nclient.laptop.align = center\n")
# The settings window adds its menu entry and icon when it first starts, and
# the dock shows a stock icon for a window whose entry came after it. Started
# once before the take, and closed as soon as they are there.
menu = os.path.expanduser("~/.local/share/applications/floe.desktop")
if not os.path.exists(menu):
    warm = subprocess.Popen([FLOE, "settings"], env=dict(SETTINGS_ENV, XDG_CONFIG_HOME="/tmp/settings-warm"),
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    end = time.time() + 20
    while not os.path.exists(menu) and time.time() < end:
        time.sleep(0.05)
    warm.terminate()
    warm.wait()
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

# The settings window, as a server would show it: a settings file of its own
# (XDG_CONFIG_HOME), so that nothing it saves touches the running client,
# which starts again when its own file changes.
mark("settings_start")
subprocess.Popen([FLOE, "settings"], env=SETTINGS_ENV,
                 stdout=open("/tmp/settings.log", "w"), stderr=subprocess.STDOUT)
wait_window(SETTINGS, timeout=30)
time.sleep(1.5)                                  # the window sizes itself to what it shows
w = window(SETTINGS)
b = boxes(w)
mark("settings", w["x"], w["y"], w["w"], w["h"])
t = time.time()


def hold(secs):
    """Waits until `secs` after the last step began (finding the boxes counts)."""
    global t
    time.sleep(max(0.0, t + secs - time.time()))
    t = time.time()


hold(0.7)                                        # as saved: the laptop on the right
here = b["here"]
drag(b["selected"], (here[0] - (here[2] - here[0]) / 2, (here[1] + here[3]) / 2))
t = time.time()
mark("layout_left")
b = boxes(w)
hold(0.6)
here, ww = b["here"], b["here"][2] - b["here"][0]
# Above, a little to the right: the alignment keeps the offset it was dropped at.
drag(b["selected"], ((here[0] + here[2]) / 2 + 0.4 * ww, here[1] - (here[3] - here[1]) / 2))
t = time.time()
mark("layout_top")
b = boxes(w)
hold(0.6)
# A second client, by name: it takes a free side of this computer.
fx0, fx1, fy = b["field"]
d("move", (fx0 + fx1) / 2, fy, 0.3)
d("click")
time.sleep(0.1)
for ch in "tablet":
    d("key", hex(ord(ch)))
    time.sleep(0.03)
d("move", fx1 + 26, fy, 0.2)
time.sleep(0.05)
d("click")
t = time.time()
mark("layout_two")
b = boxes(w)
hold(0.6)
# And that one beside the other client instead.
lap = b["other"]
drag(b["selected"], (lap[2] + (lap[2] - lap[0]) / 2, (lap[1] + lap[3]) / 2))
t = time.time()
mark("layout_chain")
hold(0.8)
d("move", w["x"] + L["settings_close"][0], w["y"] + L["settings_close"][1], 0.3)
time.sleep(0.05)
d("click")
wait_window(SETTINGS, present=False)
time.sleep(0.2)
mark("settings_end")
d("move", *L["park"], 0.4)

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
time.sleep(1.5)

# The cursor comes in from the left edge.
srv("enter 0 560")
pos[:] = [0, 560]
mark("enter")
rest(0.3)
tx, ty = e["x"] + L["editor_text"][0], e["y"] + L["editor_text"][1]
mark("enter_flicks")
for x, y in ((980, 560), (380, 650), (1000, 300)):
    human_move(x, y)
    rest(0.35)
mark("sweep")
human_move(tx, ty)
rest(0.25)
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
# Writer: an image copied on the server pastes as a picture.
mark("writer_start")
subprocess.Popen(["libreoffice", "--writer", "--norestore", "--nologo"],
                 stdout=open("/tmp/writer.log", "w"), stderr=subprocess.STDOUT)
o = wait_window(WRITER, timeout=90)
time.sleep(3.0)
o = window(WRITER)
d("movewin", o["title"], *L["editor_at"])
time.sleep(1.0)
o = window(WRITER)
mark("writer", o["x"], o["y"], o["w"], o["h"])
time.sleep(0.8)
wx, wy = o["x"] + L["writer_text"][0], o["y"] + L["writer_text"][1]
human_move(wx, wy)
rest(0.2)
click()
time.sleep(0.4)
srv("offer image/png /assets/floe-256.png")
time.sleep(1.2)
mark("image_offer")
srv("key 29 down", "sleep 40", "tap 47", "sleep 40", "key 29 up")
time.sleep(2.5)
mark("image_pasted")

# Files: copied on the server, pasted into a folder.
mark("files_start")
subprocess.Popen(["nautilus", "--new-window", os.path.expanduser("~/Documents")],
                 stdout=open("/tmp/nautilus.log", "w"), stderr=subprocess.STDOUT)
n = wait_window(FILES, timeout=30)
time.sleep(2.0)
n = window(FILES)
d("movewin", n["title"], *L["files_at"])
time.sleep(1.0)
n = window(FILES)
mark("files", n["x"], n["y"], n["w"], n["h"])
time.sleep(0.8)
fx, fy = n["x"] + L["files_inside"][0], n["y"] + L["files_inside"][1]
human_move(fx, fy)
rest(0.2)
click()
time.sleep(0.4)
srv("files /tmp/share/notes.txt /tmp/share/todo.txt /tmp/share/logo.png")
time.sleep(3.0)                                  # the files cross the file channel
mark("files_offer")
srv("key 29 down", "sleep 40", "tap 47", "sleep 40", "key 29 up")
time.sleep(3.0)
mark("files_pasted")

# Back to the left edge and off.
human_move(300, 640)
rest(0.2)
human_move(0, 560)
time.sleep(0.2)
srv("leave")
time.sleep(1.5)
mark("end")
stop()
