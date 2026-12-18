# Inside the container: the fake server and the client under test, GNOME's
# permission dialog answered through desk.py, then checks of what reached
# GNOME, of the clipboard both ways and of copied files both ways. Writes OUT/results.txt (one PASS/FAIL line per check), the logs and
# screenshots to OUT. Exit code 1 when a check failed.
# usage: scene.py OUT
import base64, hashlib, json, os, re, struct, subprocess, sys, threading, time, zlib
from urllib.parse import quote, unquote, urlparse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import desk

OUT = sys.argv[1]
SECRET = "test-secret-0123456789abcdef"
TYPED = "/tmp/typed.txt"
TOKEN = os.path.expanduser("~/.local/state")
DIALOG = "xdg-desktop-portal-gnome"
PROBE = "org.kvmtest.Editor"
SHIFT, CONTROL = 1, 4
MIME_TEXT = "text/plain;charset=utf-8"
GNOME_FILES = "x-special/gnome-copied-files"
INCOMING = os.path.expanduser("~/.cache/floe/incoming")
results = []


def check(name, ok, detail=""):
    results.append(f"{'PASS' if ok else 'FAIL'} {name}{': ' + detail if detail else ''}")
    print(results[-1], flush=True)
    return ok


def finish():
    with open(f"{OUT}/results.txt", "w") as f:
        f.write("\n".join(results) + "\n")
    sys.exit(0 if all(r.startswith("PASS") for r in results) else 1)


def probe(method, *args):
    r = subprocess.run(["gdbus", "call", "--session", "-d", "org.kvmtest.Probe", "-o", "/org/kvmtest/Probe",
                        "-m", f"org.kvmtest.Probe.{method}", *(f"'{a}'" for a in args)],
                       capture_output=True, text=True, check=True)
    m = re.match(r"\('(.*)',\)", r.stdout.strip(), re.S)
    return m.group(1) if m else ""


def clip_get(mime):
    return base64.b64decode(probe("ClipboardGet", mime))


def clip_set(mime, data):
    probe("ClipboardSet", mime, base64.b64encode(data).decode())


def fnv64(data):
    h = 0xcbf29ce484222325
    for b in data:
        h = ((h ^ b) * 0x100000001b3) & 0xFFFFFFFFFFFFFFFF
    return f"{h:016x}"


def png(w, h):
    """An RGBA PNG of a colour gradient."""
    rows = b"".join(b"\0" + bytes(v for x in range(w) for v in (x * 255 // w, y * 255 // h, 90, 255))
                    for y in range(h))

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))


def write(path, data):
    with open(path, "wb") as f:
        f.write(data)
    return path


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


def offered_from(i, timeout):
    """The next ClipOffer the fake server got from line index i on, as
    {mime: (len, fnv64, text or None)}, and its line index."""
    j, line = fs.wait_line("got ClipOffer", i, timeout)
    if line is None:
        return None, i
    formats = {}
    for part in re.finditer(r'([\w.+/;=-]+) (\d+) fnv64 ([0-9a-f]{16})(?: "((?:[^"\\]|\\.)*)")?',
                            line.split(": ", 1)[1]):
        formats[part.group(1)] = (int(part.group(2)), part.group(3), part.group(4))
    return formats, j + 1


def server_to_gnome(tag, text, html=None, image=None):
    """The fake server offers text (and HTML and a PNG); checks GNOME's
    clipboard holds each, and that nothing comes back."""
    args = [MIME_TEXT, write(f"/tmp/clip-{tag}.txt", text.encode())]
    if html is not None:
        args += ["text/html", write(f"/tmp/clip-{tag}.html", html.encode())]
    if image is not None:
        args += ["image/png", write(f"/tmp/clip-{tag}.png", image)]
    n = len(fs.lines)
    fs.cmd("offer " + " ".join(args), 0.5)
    types = wait(lambda: (t := json.loads(probe("ClipboardTypes") or "[]")) and MIME_TEXT in t and t, 5) or []
    check(f"{tag}: server offer appears on GNOME's clipboard", MIME_TEXT in types, str(types))
    got = clip_get(MIME_TEXT).decode(errors="replace")
    check(f"{tag}: GNOME reads the server's text", got == text, repr(got))
    if html is not None:
        got = clip_get("text/html").decode(errors="replace")
        check(f"{tag}: GNOME reads the server's HTML", got == html, repr(got))
    if image is not None:
        got = clip_get("image/png")
        check(f"{tag}: GNOME reads the server's PNG byte for byte", got == image,
              f"{len(got)} bytes, want {len(image)}")
    time.sleep(1.0)
    echo, _ = offered_from(n, 0.1)
    check(f"{tag}: the server's offer is not sent back", echo is None, str(echo))


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def tree(base, top):
    """{name relative to base: sha256} of every file under each path in top."""
    out = {}
    for t in top:
        if os.path.isdir(t):
            for d, _, names in os.walk(t):
                for n in names:
                    p = os.path.join(d, n)
                    out[os.path.relpath(p, base)] = sha256(p)
        else:
            out[os.path.relpath(t, base)] = sha256(t)
    return out


def make_tree(base):
    """Two files and a folder (with a sub-folder and an empty file) under base.
    No spaces: the fake server's commands split on them."""
    os.makedirs(f"{base}/folder/inner", exist_ok=True)
    write(f"{base}/one-\u2713.txt", "first file \u2713\n".encode())
    write(f"{base}/two.bin", os.urandom(300_000))
    write(f"{base}/folder/inner/three.txt", b"third")
    write(f"{base}/folder/four.bin", os.urandom(70_000))
    write(f"{base}/folder/empty", b"")
    return [f"{base}/one-\u2713.txt", f"{base}/two.bin", f"{base}/folder"]


def got_files(i, timeout):
    """{name: sha256} of the next copy the fake server received from line i
    on, its top-level count, and the next line index."""
    j, line = fs.wait_line("got files ", i, timeout)
    if line is None:
        return None, 0, i
    out = {}
    for k in range(i, j):
        m = re.match(r"got file (.+) (\d+) sha256 ([0-9a-f]{64})$", fs.lines[k])
        if m:
            out[m.group(1)] = m.group(3)
    return out, int(line.split()[2]), j + 1


def files_from_server(tag):
    """The fake server copies two files and a folder; checks they show up on
    GNOME's clipboard as copied files whose contents match, and that nothing
    comes back."""
    top = make_tree(f"/tmp/send-{tag}")
    want = tree(f"/tmp/send-{tag}", top)
    n = len(fs.lines)
    fs.cmd("files " + " ".join(top), 0.5)
    types = wait(lambda: (t := json.loads(probe("ClipboardTypes") or "[]")) and GNOME_FILES in t and t, 10) or []
    check(f"{tag}: copied files appear on GNOME's clipboard", GNOME_FILES in types, str(types))
    check(f"{tag}: offered as a uri list too", "text/uri-list" in types, str(types))
    raw = clip_get(GNOME_FILES).decode(errors="replace")
    lines = raw.split("\n")
    paths = [unquote(urlparse(u).path) for u in lines[1:] if u]
    check(f"{tag}: GNOME reads a copy of {len(top)} items", lines[0] == "copy" and len(paths) == len(top), repr(raw))
    base = os.path.dirname(paths[0]) if paths else ""
    check(f"{tag}: received under the incoming folder", base.startswith(INCOMING + "/"), base)
    got = tree(base, paths) if paths and all(os.path.exists(p) for p in paths) else {}
    check(f"{tag}: every received file has the sent SHA-256", got == want,
          f"{len(got)} files, want {len(want)}; differ: {sorted(set(got.items()) ^ set(want.items()))[:4]}")
    time.sleep(1.0)
    echo, _ = offered_from(n, 0.1)
    back, _, _ = got_files(n, 0.1)
    check(f"{tag}: the copy is not sent back", echo is None and back is None, f"{echo} {back}")
    return base


def files_from_gnome(tag, mime):
    """Files put on GNOME's clipboard as `mime` reach the fake server whole."""
    top = make_tree(f"/tmp/gnome-{tag}")
    want = tree(f"/tmp/gnome-{tag}", top)
    uris = ["file://" + quote(p) for p in top]
    data = ("copy\n" + "\n".join(uris)) if mime == GNOME_FILES else "".join(u + "\r\n" for u in uris)
    n = len(fs.lines)
    clip_set(mime, data.encode())
    got, count, _ = got_files(n, 20)
    check(f"{tag}: files copied on GNOME as {mime} reach the server", count == len(top), f"{count} items")
    check(f"{tag}: the server's files have GNOME's SHA-256", got == want,
          f"{len(got or {})} files, want {len(want)}")
    echo, _ = offered_from(n, 0.1)
    check(f"{tag}: no ClipOffer is sent for copied files", echo is None, str(echo))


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

# Clipboard, server to GNOME: text, HTML and an image in one offer.
image = png(64, 48)
server_to_gnome("clip", "Floe clipboard \u2713 line 1\nline 2", "<b>Floe</b> clipboard", image)

# Clipboard, GNOME to server: Ctrl+A, Ctrl+C in the editor.
n = len(fs.lines)
fs.cmd("key 29 down", 0.1)
fs.cmd("tap 30 46", 0.1)
fs.cmd("key 29 up", 0.3)
got, n = offered_from(n, 10)
check("text copied in a GNOME app reaches the server", got is not None and got.get(MIME_TEXT, (0, 0, None))[2] == "helloW",
      str(got))

# An image put on GNOME's clipboard reaches the server unchanged.
clip_set("image/png", image)
got, n = offered_from(n, 10)
check("an image copied on GNOME reaches the server unchanged",
      got is not None and got.get("image/png", (0, ""))[:2] == (len(image), fnv64(image)), str(got))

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

# The clipboard is shared again on the new connection.
server_to_gnome("reconnect", "after the reconnect")
n = len(fs.lines)
clip_set(MIME_TEXT, b"copied after the reconnect")
got, n = offered_from(n, 10)
check("a GNOME copy reaches the server after the reconnect",
      got is not None and got.get(MIME_TEXT, (0, 0, None))[2] == "copied after the reconnect", str(got))

# Files, server to GNOME and back; the copy before is removed when the next comes.
first = files_from_server("files")
fs.cmd("sleep 1")
files_from_gnome("gnome-files", GNOME_FILES)
files_from_gnome("gnome-uris", "text/uri-list")
second = files_from_server("files-again")
check("the copy before is removed when the next arrives", not os.path.exists(first) and os.path.exists(second),
      f"{first} {second}")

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
check("second run: clipboard access granted", "clipboard access granted" in open(f"{OUT}/client-2.log").read())
server_to_gnome("second-run", "second run text")
d("shot", f"{OUT}/3-second-run.png")
fs.cmd("bye")
client.terminate()
client.wait(5)
finish()
