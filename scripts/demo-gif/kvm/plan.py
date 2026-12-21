# The hero scene's input, as one timed event list that the Windows VM's agent
# plays (demo_input) at the server's mouse and keyboard: the settings window
# chains a Kubuntu screen to the right of the Ubuntu one, the cursor runs
# from Windows across both client screens and back, a line typed and copied
# in Notepad is pasted on Ubuntu, an image copied in Paint is pasted on
# Kubuntu, and files are dragged from Windows across Ubuntu and dropped on
# Kubuntu.
#
# The three screens are 1280x800 and sit side by side in one coordinate system:
# Windows is x 0..1279, the Ubuntu screen (a client) x 1280..2559 and the
# Kubuntu screen (a client next to that one) x 2560..3839. Moves are relative,
# one per millisecond like a 1000 Hz mouse, so the server sees what a real
# mouse would send; the cursor's path is a minimum jerk stroke with a little
# overshoot, a correction and some tremor per move.
import math, random, sys

W = 1280                                         # one screen's width
SCREENS = 3                                      # Windows, then Ubuntu and Kubuntu to its right
rng = random.Random(11)

# Events: (ms, kind, a, b). kind 0 relative move (a, b), 1 key (vk, down),
# 2 left button (down, 0), 3 set the cursor to (a, b), 4 show the settings
# window at (a, b), 5 park it.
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

    def mark(self, name):
        self.marks[name] = self.t

    def rest(self, secs):
        self.t += secs * 1000

    def _step(self, nx, ny):
        """One millisecond: moves the cursor to (nx, ny) with the integer delta."""
        nx = min(max(nx, 0), SCREENS * W - 1)
        ny = min(max(ny, 0), 799)
        self.fx, self.fy = nx, ny
        dx, dy = round(nx) - self.x, round(ny) - self.y
        # the first crossing onto each client screen
        a, b = self.x // W, (self.x + dx) // W
        if a == 0 and b >= 1:
            self.marks.setdefault("cross", self.t)
        if a <= 1 and b == 2:
            self.marks.setdefault("cross2", self.t)
        if a >= 1 and b == 0:
            self.back = self.t
        # Where the cursor comes back from a client screen drifts from this
        # plan by up to a few hundred pixels: once it is on Windows again and
        # still moving fast, it is set where the plan has it.
        if self.back is not None and self.t - self.back >= 60 and self.x < W:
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

    def click(self):
        self.ev.append((round(self.t), 2, 1, 0))
        self.t += 70
        self.ev.append((round(self.t), 2, 0, 0))
        self.t += 30

    def key(self, vk, shift=False, ctrl=False, hold=30):
        for m, on in ((SHIFT, shift), (CTRL, ctrl)):
            if on:
                self.ev.append((round(self.t), 1, m, 1))
                self.t += 12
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


# Where the windows are (see guest.py prep and scene_kvm.py). Windows: Notepad on
# top, Paint under it and File Explorer at the bottom, each with a bit of its
# title bar showing to click. The Ubuntu screen (x + 1280 in the one
# coordinate system) has the text editor; the Kubuntu one (x + 2560) has
# Writer and Dolphin side by side.
NOTEPAD_TEXT_AT = (260, 230)
PAINT_TITLE = (700, 165)
EDITOR_TITLE = (W + 500, 70)
WRITER_TITLE = (2 * W + 340, 136)
FILES_BLANK = (2 * W + 1130, 500)
COPY_HERE = (2 * W + 1200, 518)                    # the first item of Dolphin's drop menu, which opens at the drop
DRAG_SLIVER = (1210, 600)                          # a bit of the File Explorer window that the others leave showing
DRAG_FILE = (966, 640)                             # photo.png in it

# The settings window is shown at SET_AT; the points below are offsets from
# its top left corner, measured on the VM (the layout preview does not move
# with the language, only its text does).
SET_AT = (290, 16)
SET = {
    "thumb": (684, 150), "scroll": 160,           # the scroll bar's thumb, and how far it is dragged down
    "name": (241, 360), "add": (355, 360),        # after the scroll: the field to add a screen, and its button
    "new": (212, 230),                            # where the added screen shows up: left of this computer
    "chained": (615, 233),                        # where it goes: right of the Ubuntu screen
    "profile": (420, 98),                         # the profile list (guest.py prep: two profiles, the first in use)
    "first": (375, 130), "second": (379, 158),    # its items
}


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


def settings_scene(p):
    """Opens the settings window, scrolls to the screen layout, adds a second
    client screen (Kubuntu) and drags it to the right of Ubuntu (the layout the
    rest of the film runs with), then shows another profile's layout and
    comes back."""
    ox, oy = SET_AT
    at = lambda xy: (ox + xy[0], oy + xy[1])
    p.mark("set_start")
    p.key(SHIFT)                                  # input from the player first, so Windows lets it bring the window up
    p.ev.append((round(p.t), 4, ox, oy))
    p.rest(1.3)
    tx, ty = at(SET["thumb"])
    drag(p, tx, ty, tx, ty + SET["scroll"], ms=600)               # down to the screen layout
    p.rest(0.6)
    p.mark("set_mid")
    p.move(*at(SET["name"]), overshoot=False)                     # a second client screen
    p.click()
    p.type("kubuntu", pace=60)
    p.move(*at(SET["add"]), overshoot=False)
    p.click()
    p.rest(0.7)
    drag(p, *at(SET["new"]), *at(SET["chained"]), ms=900)         # right of the first one
    p.rest(1.0)
    for item, mark, picked, hold in (("second", "set_prof", "set_pick", 2.8), ("first", "set_back", None, 2.5)):
        p.mark(mark)                                              # another profile, and back
        p.move(*at(SET["profile"]), overshoot=False)
        p.click()
        p.rest(1.5)                                               # the list open, to read
        p.move(*at(SET[item]), overshoot=False)
        p.click()
        if picked:
            p.mark(picked)
        p.rest(hold)                                              # the screens in that profile's places
    p.ev.append((round(p.t), 5, 0, 0))
    p.t += 30
    p.mark("set_end")


def chain_scene(p):
    """The cursor runs from Windows onto the Ubuntu screen, on to the
    second, and back the same way."""
    p.rest(0.3)
    p.mark("chain_start")
    p.move(900, 320)
    p.move(W + 640, 360)                          # the Ubuntu screen
    p.rest(0.35)
    p.move(2 * W + 640, 400)                      # the second
    p.rest(0.3)
    p.move(2 * W + 950, 260)
    p.rest(0.3)
    p.move(W + 600, 440)                          # and back
    p.rest(0.2)
    p.move(700, 420)
    p.rest(0.3)
    p.mark("chain_end")


def build(notepad_text, ubuntu_text):
    rng.seed(11)
    p = Plan((260, 640))
    p.rest(0.7)
    p.mark("start")
    if SET:
        settings_scene(p)
    chain_scene(p)
    p.move(NOTEPAD_TEXT_AT[0] + 40, NOTEPAD_TEXT_AT[1] + 60)
    p.move(*NOTEPAD_TEXT_AT)                      # onto Notepad's text area
    p.rest(0.15)
    p.click()
    p.rest(0.3)
    p.mark("type")
    p.type(notepad_text)
    p.rest(0.2)
    p.key(VK["a"], ctrl=True)
    p.rest(0.2)
    p.key(VK["c"], ctrl=True)
    p.mark("copied")
    p.rest(0.4)
    p.move(1150, 420)
    p.move(*EDITOR_TITLE)                         # across the edge, onto the editor
    p.rest(0.2)
    p.click()
    p.rest(0.25)
    p.mark("paste")
    p.key(VK["v"], ctrl=True)
    p.rest(0.7)
    p.key(VK["\n"])
    p.type(ubuntu_text, pace=70)
    p.rest(0.5)
    p.mark("leave")
    p.move(W + 150, 600)
    p.move(980, 520)                              # back on Windows
    # the image: Paint to Writer on the Kubuntu screen
    p.move(*PAINT_TITLE)
    p.rest(0.1)
    p.click()
    p.rest(0.5)
    p.key(VK["a"], ctrl=True)
    p.rest(0.2)
    p.key(VK["c"], ctrl=True)
    p.mark("img_copied")
    p.rest(0.6)
    p.move(1150, 380)
    p.move(W + 640, 330)                          # across the Ubuntu screen
    p.move(*WRITER_TITLE)                         # onto Writer on the second
    p.rest(0.2)
    p.click()
    p.rest(0.4)
    p.mark("img_paste")
    p.key(VK["v"], ctrl=True)
    p.rest(1.3)
    p.mark("img_leave")
    p.move(2 * W + 150, 520)
    p.move(W + 640, 520)
    p.move(1000, 560)                             # back on Windows
    # drag and drop: both files of the Explorer window, dragged across the
    # Ubuntu screen and dropped in Dolphin on the Kubuntu one
    p.move(*DRAG_SLIVER)
    p.click()
    p.rest(0.3)
    p.move(*DRAG_FILE, overshoot=False)
    p.click()
    p.rest(0.15)
    p.key(VK["a"], ctrl=True)
    p.rest(0.6)                                   # well past the double click time from the click above
    p.mark("drag_press")
    p.ev.append((round(p.t), 2, 1, 0))            # the button stays down all the way over
    p.t += 150
    p._stroke(FILES_BLANK, 2800, 0.0, 0.2)
    p.rest(0.5)
    p.ev.append((round(p.t), 2, 0, 0))            # let go: the drop
    p.t += 40
    p.mark("drag_drop")
    p.rest(0.7)                                   # Dolphin asks what to do with them
    p.move(*COPY_HERE, overshoot=False)
    p.click()
    p.rest(1.6)                                   # the files arrive
    p.mark("drag_leave")
    p.move(2 * W + 200, 560)
    p.move(W + 640, 560)
    p.move(900, 560)                              # back on Windows
    p.rest(0.8)
    p.mark("end")
    return p


if __name__ == "__main__":
    p = build("Typed on Windows", "Hello Floe")
    print(len(p.ev), "events", {k: round(v) for k, v in p.marks.items()}, file=sys.stderr)
