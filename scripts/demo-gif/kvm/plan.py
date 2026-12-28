# The hero scene's input, as one timed event list that the Windows VM's agent
# plays (demo_input) at the server's mouse and keyboard.
#
# Scene 1, the server leftmost, then Ubuntu (one monitor), then the Mac: the
# settings window adds the Mac next to Ubuntu and switches a layout profile
# and back; then a line copied in Notepad is pasted on Ubuntu and on the Mac,
# a line is typed on each with the server's keyboard, an image copied in
# Paint is pasted on each, and a file is dragged from File Explorer onto
# each. Scene 2: a second, live settings window is shown while Ubuntu gets a
# second monitor (the Ubuntu side switches it on at mon_add, scene_kvm.py)
# and draws it; the cursor runs across both Ubuntu monitors to the Mac and
# back; then the window splits Ubuntu around the server (its first monitor
# left of Windows, its second right of it), and the four are done again on
# both of Ubuntu's monitors and on the Mac.
#
# All screens are 1920x1080 at 100% and sit side by side in one coordinate
# system, so a move crosses from one to the next 1:1: screen n is x
# n * 1920.. (n + 1) * 1920 - 1. First Windows is screen 0, Ubuntu 1 and the
# Mac 2; with Ubuntu's second monitor, that is 2 and the Mac 3. Once split,
# Ubuntu's first monitor is screen -1, Windows 0, the second monitor 1 and
# the Mac 2. Moves are
# relative, one per millisecond like a 1000 Hz mouse, so the server sees what
# a real mouse would send; the cursor's path is a minimum jerk stroke with a
# little overshoot, a correction and some tremor per move.
import math, random, sys

W, H = 1920, 1080                                # every screen's size (scale 100%)
SCREENS = 3                                      # Windows, Ubuntu, the Mac
rng = random.Random(11)

# Events: (ms, kind, a, b). kind 0 relative move (a, b), 1 key (vk, down),
# 2 a button (1 left down, 0 left up, 3 right down, 2 right up), 3 set the
# cursor to (a, b), 4 show the settings window at (a, b), 5 park it, 6 and 7
# the same for the live settings window.
VK = {c: ord(c.upper()) for c in "abcdefghijklmnopqrstuvwxyz0123456789"}
VK.update({" ": 0x20, "\n": 0x0D})
SHIFT, CTRL = 0x10, 0x11


class Plan:
    def __init__(self, start):
        self.ev = []
        self.t = 0.0
        self.x, self.y = start                    # where the cursor is, whole desktop
        self.fx, self.fy = float(start[0]), float(start[1])
        self.ev.append((0, 3, start[0], start[1]))
        self.marks = {}
        self.back = None                          # when the cursor last came back onto Windows
        self.lo, self.hi = 0, SCREENS * W - 1     # the desktop across, in plan pixels
        self.split = False

    def mark(self, name):
        self.marks[name] = self.t

    def rest(self, secs):
        self.t += secs * 1000

    def _step(self, nx, ny):
        """One millisecond: moves the cursor to (nx, ny) with the integer delta."""
        nx = min(max(nx, self.lo), self.hi)
        ny = min(max(ny, 0), H - 1)
        self.fx, self.fy = nx, ny
        dx, dy = round(nx) - self.x, round(ny) - self.y
        # the first crossing onto Ubuntu and onto the Mac
        a, b = self.x // W, (self.x + dx) // W
        if not self.split and a == 0 and b >= 1:
            self.marks.setdefault("cross", self.t)
        if not self.split and a <= 1 and b == 2:
            self.marks.setdefault("cross2", self.t)
        if a != 0 and b == 0:
            self.back = self.t
        # Where the cursor comes back from a client screen drifts from this
        # plan by up to a few hundred pixels: once it is on Windows again and
        # still moving fast, it is set where the plan has it.
        if self.back is not None and self.t - self.back >= 60 and 0 <= self.x < W:
            self.ev.append((round(self.t), 3, self.x, self.y))
            self.back = None
        if dx or dy:
            self.ev.append((round(self.t), 0, dx, dy))
            self.x += dx
            self.y += dy
        self.t += 1

    def _stroke(self, p1, ms, curve, noise):
        p0 = (self.fx, self.fy)
        dx, dy = p1[0] - p0[0], p1[1] - p0[1]
        dist = math.hypot(dx, dy) or 1.0
        px, py = -dy / dist, dx / dist
        jx = jy = 0.0
        n = max(2, int(ms))
        for i in range(1, n + 1):
            u = i / n
            s = 10 * u ** 3 - 15 * u ** 4 + 6 * u ** 5
            side = curve * dist * math.sin(math.pi * s)
            jx = 0.9 * jx + rng.uniform(-1, 1) * noise
            jy = 0.9 * jy + rng.uniform(-1, 1) * noise
            fade = 1 - u ** 4
            self._step(p0[0] + dx * s + px * side + jx * fade, p0[1] + dy * s + py * side + jy * fade)

    def move(self, tx, ty, overshoot=True):
        p0 = (self.fx, self.fy)
        dist = math.hypot(tx - p0[0], ty - p0[1])
        if dist < 2:
            return
        secs = 0.13 + 0.075 * math.log2(dist / 30 + 1)
        curve = rng.choice((-1, 1)) * rng.uniform(0.03, 0.07)
        if overshoot and dist > 150:
            ux, uy = (tx - p0[0]) / dist, (ty - p0[1]) / dist
            o = rng.uniform(9, 16)
            self._stroke((tx + ux * o, ty + uy * o), secs * 1000, curve, 0.35)
            self._stroke((tx, ty), 140, 0.0, 0.1)
        else:
            self._stroke((tx, ty), secs * 1000, curve, 0.3)

    def click(self, right=False):
        self.ev.append((round(self.t), 2, 3 if right else 1, 0))
        self.t += 70
        self.ev.append((round(self.t), 2, 2 if right else 0, 0))
        self.t += 30

    def key(self, vk, shift=False, ctrl=False, hold=30):
        for m, on in ((SHIFT, shift), (CTRL, ctrl)):
            if on:
                self.ev.append((round(self.t), 1, m, 1))
                self.t += 40
        self.ev.append((round(self.t), 1, vk, 1))
        self.t += hold
        self.ev.append((round(self.t), 1, vk, 0))
        self.t += 10
        for m, on in ((CTRL, ctrl), (SHIFT, shift)):
            if on:
                self.ev.append((round(self.t), 1, m, 0))
                self.t += 12

    def type(self, text, pace=85):
        for ch in text:
            self.key(VK[ch.lower()], shift=ch.isupper())
            self.t += pace - 40


# Where the windows are (see guest.py prep, scene_kvm.py and mac/scene.py).
# Windows: Notepad on top, Paint under it and File Explorer at the bottom,
# each with a bit of its title bar showing to click. Each Ubuntu monitor has
# the text editor, Writer and Files (scene_kvm.py); the Mac has TextEdit and
# a Finder window side by side.
NOTEPAD_TEXT_AT = (260, 230)
NOTEPAD_TITLE = (160, 75)                          # above Paint, which covers the rest once it was clicked
PAINT_TITLE = (700, 165)
DRAG_SLIVER = (1210, 600)                          # a bit of the File Explorer window that the others leave showing
DRAG_FILE = (966, 640)                             # photo.png in it
DRAG_MEMO = (855, 640)                             # memo.txt, left of it
# the same places on every client screen (scene_kvm.py, mac/scene.py): the
# text editor (TextEdit on the Mac, which takes the picture too), Writer, and
# Files (the Finder)
EDITOR_TEXT = (500, 470)                           # low in it: a click there puts the caret at the end
WRITER_PAGE = (1430, 330)
FILES_BLANK = (1430, 800)
TEXTEDIT_TEXT = EDITOR_TEXT
FINDER_BLANK = FILES_BLANK
DRAG_WAY = (1880, 965)                             # under Ubuntu's windows and above the Mac's Dock
VK_END, VK_DOWN = 0x23, 0x28


def mon(n, pt, split=False):
    """Plan position of `pt` on Ubuntu's monitor n: right of Windows before the
    split (the second right of the first), on each side of it once split."""
    base = (-W if n == 1 else W) if split else n * W
    return (base + pt[0], pt[1])


def mac(pt, screen=2):
    """Plan position of `pt` on the Mac, screen number `screen` (2 next to
    Ubuntu's one monitor or once split, 3 next to its two before the split)."""
    return (screen * W + pt[0], pt[1])


# The settings window is shown at SET_AT; the points below are offsets from
# its top left corner, measured on the VM. Its tabs are in a row at TAB_Y.
SET_AT = (290, 16)
TAB_Y = 72
# The Screens tab in each language, whose texts move things: its place in the
# row, the profile list, the row of screens in the layout, and the field to
# add a screen with its button; and, from the right click on Ubuntu's box, "Left
# Monitor 1 | right Monitor 2" in the menu, which opens over the click where it
# is too wide to open right of it.
SCREENS_TAB = {
    "en": dict(tab=210, profile=(120, 219), box=425, name=(511, 551), add=(630, 551), split=(0, -159)),
    "ko": dict(tab=170, profile=(343, 186), box=395, name=(511, 521), add=(630, 521), split=(0, -156)),
    "ja": dict(tab=146, profile=(331, 186), box=395, name=(511, 521), add=(630, 521), split=(170, 46)),
    "zh-CN": dict(tab=186, profile=(346, 182), box=386, name=(511, 508), add=(630, 508), split=(170, 46)),
}
ITEMS = {"first": 41, "second": 77}               # the profile list's items, down from it
NOTE_H = 23                                       # the note over the field while a client has not connected yet
NEW_X, CHAINED_X = 201, 640                       # an added screen shows up left of this computer, and goes right of Ubuntu


def drag(p, x0, y0, x1, y1, ms=420):
    """A mouse drag: to the start, press, a slow aimed move, let go."""
    p.move(x0, y0, overshoot=False)
    p.rest(0.1)
    p.ev.append((round(p.t), 2, 1, 0))
    p.t += 80
    p._stroke((x1, y1), ms, 0.02, 0.15)
    p.rest(0.06)
    p.ev.append((round(p.t), 2, 0, 0))
    p.t += 40


def settings_scene(p, lang):
    """Opens the settings window at its Screens tab, adds a second
    client screen (the Mac) and drags it to the right of Ubuntu (the layout the
    rest of the film runs with), then shows another profile's layout and
    comes back."""
    ox, oy = SET_AT
    at = lambda xy: (ox + xy[0], oy + xy[1])
    s = SCREENS_TAB[lang]
    p.mark("set_start")
    p.key(SHIFT)                                  # input from the player first, so Windows lets it bring the window up
    p.ev.append((round(p.t), 4, ox, oy))
    p.rest(1.3)
    p.move(*at((s["tab"], TAB_Y)), overshoot=False)               # the Screens tab
    p.click()
    p.rest(1.2)
    p.mark("set_mid")
    p.move(*at((s["name"][0], s["name"][1] + NOTE_H)), overshoot=False)                     # a second client screen
    p.click()
    p.type("macos", pace=60)
    p.move(*at((s["add"][0], s["add"][1] + NOTE_H)), overshoot=False)
    p.click()
    p.rest(0.7)
    drag(p, *at((NEW_X, s["box"])), *at((CHAINED_X, s["box"])), ms=900)  # right of the first one
    p.rest(1.0)
    for item, mark, picked, hold in (("second", "set_prof", "set_pick", 2.8), ("first", "set_back", None, 2.5)):
        p.mark(mark)                                              # another profile, and back
        p.move(*at(s["profile"]), overshoot=False)
        p.click()
        p.rest(1.5)                                               # the list open, to read
        p.move(*at((s["profile"][0], s["profile"][1] + ITEMS[item])), overshoot=False)
        p.click()
        if picked:
            p.mark(picked)
        p.rest(hold)                                              # the screens in that profile's places
    p.ev.append((round(p.t), 5, 0, 0))
    p.t += 30
    p.mark("set_end")


# The live settings window (guest.py prep: the running server's own settings
# and status, so it draws Ubuntu as its two monitors) is shown at SET_AT too;
# offsets from its top left corner, measured on the VM.
LIVE = {
    "ubuntu": 270,                                # Ubuntu's box (its first monitor) in the row of screens
}


def home(p, x, y, rest=0.4):
    """Back on Windows: a rest, and the cursor set where the plan has it (the
    server may take the cursor back from a client a little later than the plan
    has it cross)."""
    p.rest(rest)
    p.ev.append((round(p.t), 3, x, y))
    p.x, p.y, p.fx, p.fy = x, y, float(x), float(y)
    p.back = None


def notepad_copy(p):
    """Notepad's line, selected and copied (Notepad in front first)."""
    p.move(*NOTEPAD_TITLE)
    p.rest(0.1)
    p.click()
    p.rest(0.2)
    p.move(*NOTEPAD_TEXT_AT, overshoot=False)
    p.rest(0.1)
    p.click()
    p.rest(0.2)
    p.key(VK["a"], ctrl=True)
    p.rest(0.15)
    p.key(VK["c"], ctrl=True)
    p.rest(0.3)


def paint_copy(p):
    """The picture in Paint, selected and copied."""
    p.move(*PAINT_TITLE)
    p.rest(0.1)
    p.click()
    p.rest(0.4)
    p.key(VK["a"], ctrl=True)
    p.rest(0.15)
    p.key(VK["c"], ctrl=True)
    p.rest(0.4)


def to_end(p, on_mac):
    """The caret to the end of the document (Ctrl+End; Command+Down on a Mac,
    whose client swaps Control and Command)."""
    p.key(VK_DOWN if on_mac else VK_END, ctrl=True)
    p.rest(0.1)


def paste_at(p, where, on_mac, settle=0.9):
    p.move(*where)
    p.rest(0.15)
    p.click()
    p.rest(0.25)
    if on_mac:
        to_end(p, on_mac)
    p.key(VK["\n"])
    p.key(VK["v"], ctrl=True)
    p.rest(settle)


def type_at(p, where, on_mac, text):
    p.move(*where)
    p.rest(0.15)
    p.click()
    p.rest(0.25)
    if on_mac:
        to_end(p, on_mac)
    p.key(VK["\n"])
    p.type(text, pace=65)
    p.rest(0.5)


def drop_at(p, pick, way):
    """Drags the file at `pick` in File Explorer along `way` (points, the last
    the drop) and lets go there."""
    p.move(*DRAG_SLIVER)
    p.click()
    p.rest(0.25)
    p.move(*pick, overshoot=False)
    p.click()
    p.rest(0.6)                                   # past the double click time
    p.ev.append((round(p.t), 2, 1, 0))
    p.t += 150
    for i, pt in enumerate(way):
        p._stroke(pt, 1500 if i == 0 else 900, 0.0, 0.2)
    p.rest(0.4)
    fx, fy = way[-1]                              # a little more over the target: macOS and GNOME
    p._stroke((fx + 25, fy + 15), 350, 0.0, 0.1)  # pick the destination of a drag as it moves
    p._stroke((fx, fy), 350, 0.0, 0.1)
    p.rest(0.5)
    p.ev.append((round(p.t), 2, 0, 0))            # the drop
    p.t += 40
    p.rest(1.3)                                   # the file arrives


def scene_one(p):
    """Copy, type, image and file, each on Ubuntu and on the Mac."""
    ed, wr, fi = (mon(1, pt) for pt in (EDITOR_TEXT, WRITER_PAGE, FILES_BLANK))
    te, fb = mac(TEXTEDIT_TEXT), mac(FINDER_BLANK)
    p.mark("txt")
    notepad_copy(p)
    paste_at(p, ed, False)                        # Ubuntu
    paste_at(p, te, True)                         # on past it, to the Mac
    p.move(*mon(1, (640, 790)))
    p.move(900, 500)
    home(p, 900, 500)
    p.mark("typ")
    type_at(p, ed, False, "Hello Ubuntu")
    type_at(p, te, True, "Hello Mac")
    p.move(*mon(1, (640, 790)))
    p.move(900, 500)
    home(p, 900, 500)
    p.mark("img")
    paint_copy(p)
    paste_at(p, wr, False, 1.4)
    paste_at(p, te, True, 2.2)                    # the picture takes a moment to show on the Mac
    p.move(*mon(1, (640, 790)))
    p.move(1000, 560)
    home(p, 1000, 560)
    p.mark("drop")
    drop_at(p, DRAG_FILE, [fi])                   # photo.png into Files on Ubuntu
    p.move(*mon(1, (300, 790)))
    p.move(1000, 600)
    home(p, 1000, 600)
    drop_at(p, DRAG_MEMO, [mon(1, DRAG_WAY), fb])  # memo.txt across Ubuntu into the Finder
    p.move(*mac((300, 1000)))
    p.move(*mon(1, (640, 790)))
    p.move(900, 560)
    home(p, 900, 560)
    p.mark("one_end")


def scene_two(p, lang):
    """The live settings window while Ubuntu gets its second monitor; the
    cursor across both and the Mac and back; the split; the four again on
    both of Ubuntu's monitors and on the Mac."""
    ox, oy = SET_AT
    at = lambda xy: (ox + xy[0], oy + xy[1])
    s = SCREENS_TAB[lang]
    ubuntu = (LIVE["ubuntu"], s["box"])
    p.mark("split_start")
    p.key(SHIFT)
    p.ev.append((round(p.t), 6, ox, oy))
    p.rest(1.3)
    p.move(*at((s["tab"], TAB_Y)), overshoot=False)
    p.click()
    p.rest(1.2)
    p.mark("mon_add")                             # Ubuntu switches its second monitor on (scene_kvm.py)
    p.rest(7.0)                                   # its client tells the server after 5 s; the layout redraws
    p.mark("mon_seen")
    p.hi = 4 * W - 1                              # Ubuntu's two monitors, then the Mac
    p.rest(1.8)
    p.ev.append((round(p.t), 7, 0, 0))
    p.t += 30
    home(p, 640, 420, 0.3)
    p.mark("trip")                                # across both monitors to the Mac, and back
    p.move(*mon(1, (640, 380)))
    p.rest(0.25)
    p.move(*mon(2, (640, 400)))
    p.rest(0.25)
    p.move(*mac((960, 540), 3))
    p.rest(0.35)
    p.move(*mon(2, (600, 420)))
    p.rest(0.2)
    p.move(*mon(1, (600, 420)))
    p.rest(0.2)
    p.move(700, 420)
    home(p, 700, 420)
    p.mark("trip_end")
    p.key(SHIFT)
    p.ev.append((round(p.t), 6, ox, oy))          # the window again, still at the layout
    p.rest(0.8)
    p.move(*at(ubuntu), overshoot=False)
    p.rest(0.2)
    p.mark("split_menu")
    p.click(right=True)
    p.rest(1.2)                                   # the menu, to read
    ux, uy = at(ubuntu)
    p.move(ux + s["split"][0], uy + s["split"][1], overshoot=False)
    p.rest(0.2)
    p.click()
    p.mark("split_on")
    p.rest(7.5)                                   # the server between the two monitors; it takes the
                                                  # split by starting again, and the clients come back
    p.ev.append((round(p.t), 7, 0, 0))
    p.t += 30
    p.mark("split_end")
    p.split = True
    p.lo, p.hi = -W, 3 * W - 1
    home(p, 640, 420)
    l = {k: mon(1, pt, True) for k, pt in (("ed", EDITOR_TEXT), ("wr", WRITER_PAGE), ("fi", FILES_BLANK))}
    r = {k: mon(2, pt, True) for k, pt in (("ed", EDITOR_TEXT), ("wr", WRITER_PAGE), ("fi", FILES_BLANK))}
    te, fb = mac(TEXTEDIT_TEXT), mac(FINDER_BLANK)
    p.mark("sp_txt")
    notepad_copy(p)
    paste_at(p, l["ed"], False)                   # left of the server
    p.move(640, 420)
    home(p, 640, 420)
    paste_at(p, r["ed"], False)                   # right of it
    paste_at(p, te, True)                         # and on to the Mac
    p.move(*mon(2, (640, 790), True))
    p.move(700, 420)
    home(p, 700, 420)
    p.mark("sp_typ")
    type_at(p, l["ed"], False, "Left monitor")
    p.move(640, 420)
    home(p, 640, 420)
    type_at(p, r["ed"], False, "Right monitor")
    type_at(p, te, True, "Split")
    p.move(*mon(2, (640, 790), True))
    p.move(700, 450)
    home(p, 700, 450)
    p.mark("sp_img")
    paint_copy(p)
    paste_at(p, l["wr"], False, 1.4)
    p.move(640, 450)
    home(p, 640, 450)
    paste_at(p, r["wr"], False, 1.4)
    paste_at(p, te, True, 2.2)
    p.move(*mon(2, (640, 790), True))
    p.move(1000, 560)
    home(p, 1000, 560)
    p.mark("sp_drop")
    drop_at(p, DRAG_MEMO, [l["fi"]])              # memo.txt left of the server
    p.move(1000, 600)
    home(p, 1000, 600)
    drop_at(p, DRAG_FILE, [r["fi"]])              # photo.png right of it
    p.move(1000, 600)
    home(p, 1000, 600)
    drop_at(p, DRAG_FILE, [mon(2, DRAG_WAY, True), fb])  # photo.png on to the Mac
    p.move(*mac((300, 1000)))
    p.move(*mon(2, (640, 790), True))
    p.move(900, 560)
    home(p, 900, 560)


def build(notepad_text, parts=("set", "one", "two"), lang="en"):
    """The film; `parts` picks the scenes to play (all for the film, fewer to
    try one): set (the settings window), one, two; `lang` is the settings
    window's language."""
    rng.seed(11)
    p = Plan((260, 640))
    p.rest(0.7)
    p.mark("start")
    if "set" in parts:
        settings_scene(p, lang)
    # Notepad's line, typed on Windows (copied in each paste scene)
    p.move(*NOTEPAD_TEXT_AT)
    p.rest(0.1)
    p.click()
    p.rest(0.2)
    p.mark("notepad")
    p.type(notepad_text, pace=70)
    p.rest(0.3)
    if "one" in parts:
        scene_one(p)
    p.rest(0.3)
    if "two" in parts:
        scene_two(p, lang)
    p.rest(0.8)
    p.mark("end")
    return p


if __name__ == "__main__":
    p = build("Copied on Windows")
    print(len(p.ev), "events", {k: round(v) for k, v in p.marks.items()}, file=sys.stderr)
