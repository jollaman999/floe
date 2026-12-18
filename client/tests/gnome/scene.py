# Inside the container: the fake server and the client under test, GNOME's
# permission dialog answered through desk.py, then checks of what reached
# GNOME. Writes OUT/results.txt (one PASS/FAIL line per check), the logs and
# screenshots to OUT. Exit code 1 when a check failed.
# usage: scene.py OUT
import json, os, re, subprocess, sys, threading, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import desk

OUT = sys.argv[1]
SECRET = "test-secret-0123456789abcdef"
TYPED = "/tmp/typed.txt"
TOKEN = os.path.expanduser("~/.local/state")
DIALOG = "xdg-desktop-portal-gnome"
PROBE = "org.kvmtest.Editor"
SHIFT, CONTROL = 1, 4
results = []


def check(name, ok, detail=""):
    results.append(f"{'PASS' if ok else 'FAIL'} {name}{': ' + detail if detail else ''}")
    print(results[-1], flush=True)
    return ok


def finish():
    with open(f"{OUT}/results.txt", "w") as f:
        f.write("\n".join(results) + "\n")
    sys.exit(0 if all(r.startswith("PASS") for r in results) else 1)


def probe(method):
    r = subprocess.run(["gdbus", "call", "--session", "-d", "org.kvmtest.Probe", "-o", "/org/kvmtest/Probe",
                        "-m", f"org.kvmtest.Probe.{method}"], capture_output=True, text=True, check=True)
    return re.match(r"\('(.*)',\)", r.stdout.strip(), re.S).group(1)


def pointer():
    x, y, mods = (int(v) for v in probe("Pointer").split())
    return x, y, mods


def window(wmclass):
    for w in json.loads(probe("Windows")):
        if w["wmclass"] == wmclass:
            return w
    return None


def wait(pred, timeout):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(0.2)
    return None


def d(*args):
    out = desk.send([str(a) for a in args])
    if out.startswith(("fail", "unknown")):
        raise RuntimeError(f"desk {args}: {out}")
    return out


def glide_click(x, y):
    """Moves the desk pointer to (x, y) in steps, so GTK sees it arrive, and clicks."""
    for i in range(11):
        d("move", x - 40 + 4 * i, y - 20 + 2 * i)
        time.sleep(0.05)
    time.sleep(0.3)
    d("click")


class FakeServer:
    def __init__(self):
        self.p = subprocess.Popen(["/opt/fake_server", "--secret", SECRET], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, bufsize=1)
        self.lines = []
        self.cv = threading.Condition()
        self.log = open(f"{OUT}/fake_server.log", "w")
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.p.stdout:
            self.log.write(line)
            self.log.flush()
            with self.cv:
                self.lines.append(line.rstrip("\n"))
                self.cv.notify_all()

    def wait_line(self, prefix, start, timeout):
        """First line from index `start` on that starts with prefix, and its index."""
        end = time.time() + timeout
        with self.cv:
            while True:
                for i in range(start, len(self.lines)):
                    if self.lines[i].startswith(prefix):
                        return i, self.lines[i]
                left = end - time.time()
                if left <= 0:
                    return None, None
                self.cv.wait(left)

    def cmd(self, line, settle=0.3):
        n = len(self.lines)
        self.p.stdin.write(line + "\n")
        self.p.stdin.flush()
        _, reply = self.wait_line("ok", n, 10)
        if reply is None:
            _, err = self.wait_line("error", n, 0.1)
            raise RuntimeError(f"fake server: {line}: {err}")
        time.sleep(settle)


def start_client(n):
    log = open(f"{OUT}/client-{n}.log", "w")
    return subprocess.Popen(["/opt/connect", "--server", "127.0.0.1:24900", "--secret", SECRET],
                            stdout=log, stderr=subprocess.STDOUT)


def screen_size():
    """Bounding box (Mutter puts a second monitor to the right of the first,
    tops aligned), the first monitor's width and the right edge's height."""
    w, h = (int(v) for v in os.environ["SCREEN"].split("x"))
    if os.environ.get("SCREEN2"):
        w2, h2 = (int(v) for v in os.environ["SCREEN2"].split("x"))
        return w + w2, max(h, h2), w, h2
    return w, h, w, h


fs = FakeServer()
fs.wait_line("listening", 0, 10)
subprocess.Popen(["python3", "/v/probe.py", TYPED], stdout=open("/tmp/probe.log", "w"), stderr=subprocess.STDOUT)
# The editor first: a window mapped after the dialog would take the clicks meant for it.
if not check("probe editor window opened", wait(lambda: window(PROBE), 20) is not None):
    finish()
time.sleep(1)
client = start_client(1)

# First run: no restore token, GNOME asks.
dlg = wait(lambda: window(DIALOG), 20)
if not check("permission dialog shown on first run", dlg is not None):
    finish()
time.sleep(2)                                 # the dialog's opening animation
dlg = window(DIALOG)                          # placed by now; it maps at 0, 0 first
d("shot", f"{OUT}/1-dialog.png")
glide_click(dlg["x"] + 575, dlg["y"] + 157)   # Allow Remote Interaction
time.sleep(0.8)
glide_click(dlg["x"] + 616, dlg["y"] + 22)    # Share
i, hello = fs.wait_line("hello", 0, 20)
if not check("client connected and sent Hello", hello is not None):
    d("shot", f"{OUT}/1-no-hello.png")
    finish()
want_w, want_h, first_w, right_h = screen_size()
m = re.search(r"screen_w: (\d+), screen_h: (\d+)", hello)
got = (int(m.group(1)), int(m.group(2)))
check("Hello screen size is the libei region bounds", got == (want_w, want_h), f"got {got}, want {(want_w, want_h)}")
fs.wait_line("motion peer", i, 10)
log1 = open(f"{OUT}/client-1.log").read()
check("clipboard access granted in the same session", "clipboard access granted" in log1)

# Absolute positions.
fs.cmd("enter 100 120")
check("Enter moves the cursor", pointer()[:2] == (100, 120), str(pointer()))
for x, y in [(500, 300), (0, 0), (want_w - 1, right_h - 1)]:
    fs.cmd(f"move {x} {y}")
    check(f"motion to ({x}, {y})", pointer()[:2] == (x, y), str(pointer()))
if right_h < want_h:
    fs.cmd(f"move {want_w - 1} {want_h - 1}")
    check("motion into the gap below the smaller monitor lands on its bottom edge",
          pointer()[:2] == (want_w - 1, right_h - 1), str(pointer()))
fs.cmd(f"move {want_w + 500} -40")
check("motion past the edge is clamped", pointer()[:2] == (want_w - 1, 0), str(pointer()))
if os.environ.get("SCREEN2"):
    fs.cmd(f"move {first_w + 10} 10")
    check("motion onto the second monitor", pointer()[:2] == (first_w + 10, 10), str(pointer()))
fs.cmd("glide 10 10 700 500 500", settle=0.5)
check("500 motions in 0.5 s end where they should", pointer()[:2] == (700, 500), str(pointer()))

# Keys into the probe editor: click it to focus, type "hello" and Shift+W.
pw = window(PROBE)
cx, cy = pw["x"] + pw["w"] // 2, pw["y"] + pw["h"] // 2
fs.cmd(f"move {cx} {cy}")
fs.cmd("button 1 down", 0.1)
fs.cmd("button 1 up")
fs.cmd("tap 35 18 38 38 24")
fs.cmd("key 42 down", 0.1)
fs.cmd("tap 17", 0.1)
fs.cmd("key 42 up", 0.5)
typed = open(TYPED).read() if os.path.exists(TYPED) else ""
check("keys typed into the editor", typed == "helloW", repr(typed))
d("shot", f"{OUT}/2-typed.png")

# Held keys are released on Leave and on disconnect.
fs.cmd("key 42 down", 0.1)
fs.cmd("key 29 down")
check("Shift+Control held", pointer()[2] & (SHIFT | CONTROL) == SHIFT | CONTROL, str(pointer()))
fs.cmd("leave")
check("Leave releases held keys", pointer()[2] & (SHIFT | CONTROL) == 0, str(pointer()))
fs.cmd(f"move {cx} {cy - 50}")
check("motion after Leave is ignored", pointer()[:2] == (cx, cy), str(pointer()))
fs.cmd("enter 300 300")
fs.cmd("key 42 down")
check("Shift held again", pointer()[2] & SHIFT == SHIFT, str(pointer()))
n = len(fs.lines)
fs.cmd("bye", 1.0)
check("disconnect releases held keys", pointer()[2] & SHIFT == 0, str(pointer()))
i, again = fs.wait_line("hello", n, 10)
check("client reconnects after the server hangs up", again is not None)
fs.wait_line("motion peer", i or n, 10)

# Second run: the saved restore token opens the session without asking.
client.terminate()
client.wait(5)
fs.cmd("bye")
n = len(fs.lines)
check("restore token saved", any(os.path.exists(os.path.join(TOKEN, e, "portal-token")) for e in os.listdir(TOKEN)))
client = start_client(2)
_, hello = fs.wait_line("hello", n, 15)
check("second run connects without a dialog", hello is not None and window(DIALOG) is None)
fs.cmd("enter 640 200")
check("second run injects", pointer()[:2] == (640, 200), str(pointer()))
d("shot", f"{OUT}/3-second-run.png")
fs.cmd("bye")
client.terminate()
client.wait(5)
finish()
