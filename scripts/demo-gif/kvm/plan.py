# The hero scene's input, as one timed event list that the Windows VM's agent
# plays (play.ps1) at the server's mouse and keyboard: the cursor flicks
# around the Windows desktop, a line is typed and copied in Notepad, the
# cursor crosses the right edge into the Ubuntu screen (the client), pastes
# there, types, and flicks back to Windows.
#
# Both screens are 1280x800 and sit side by side in one coordinate system:
# Windows is x 0..1279 and Ubuntu is x 1280..2559. Moves are relative, one
# per millisecond like a 1000 Hz mouse, so the server sees what a real
# mouse would send; the cursor's path is a minimum jerk stroke with a little
# overshoot, a correction and some tremor per move.
import math, random, sys

W = 1280                                         # one screen's width
OFF = 160                                        # how far the Ubuntu screen sits below the Windows one (--align top --offset)
rng = random.Random(11)

# Events: (ms, kind, a, b). kind 0 relative move (a, b), 1 key (vk, down),
# 2 left button (down, 0), 3 set the cursor to (a, b).
VK = {c: ord(c.upper()) for c in "abcdefghijklmnopqrstuvwxyz"}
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

    def mark(self, name):
        self.marks[name] = self.t

    def rest(self, secs):
        self.t += secs * 1000

    def _step(self, nx, ny):
        """One millisecond: moves the cursor to (nx, ny) with the integer delta."""
        self.fx, self.fy = nx, ny
        # the screens' bounds: the edge between them only has a neighbour where
        # they overlap, and the cursor stays on the screen it is on
        rx, ry = round(nx), round(ny)
        if self.x < W:                            # on the Windows screen
            if rx >= W and not (OFF <= ry < 800):
                nx = W - 1
            nx = max(nx, 0)
            ny = min(max(ny, 0), 799)
        else:                                     # on the Ubuntu screen
            if rx < W and not (0 <= ry < 800):
                nx = W
            nx = min(nx, W + 1279)
            ny = min(max(ny, OFF), OFF + 799)
        self.fx, self.fy = nx, ny
        # the edge only has a neighbour where the screens overlap: elsewhere the
        # cursor stops at it
        if self.x < W <= round(nx) and not (OFF <= round(ny) < 800):
            nx = W - 1
        if self.x >= W > round(nx) and not (0 <= round(ny) < 800):
            nx = W
        self.fx, self.fy = nx, ny
        dx, dy = round(nx) - self.x, round(ny) - self.y
        if self.x < W <= self.x + dx:
            self.marks.setdefault("cross", self.t)
        if self.x >= W > self.x + dx and "cross" in self.marks:
            self.marks.setdefault("back", self.t)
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
# title bar showing to click. Ubuntu (x + 1280 in the one coordinate system):
# the text editor at the bottom of the stack, then Writer, then Files on top.
NOTEPAD_TEXT_AT = (260, 230)
PAINT_TITLE = (700, 165)
EXPLORER_TITLE = (1000, 277)
EXPLORER_BLANK = (1050, 560)
EDITOR_TITLE = (W + 500, 70 + OFF)
WRITER_TITLE = (W + 870, 165 + OFF)
FILES_BLANK = (W + 1130, 500 + OFF)
DRAG_SLIVER = (1210, 600)                          # a bit of the second Explorer window that the others leave showing
DRAG_FILE = (853, 625)                             # memo.txt in it

# The settings window is shown at SET_AT; the points below are offsets from
# its top left corner, measured on the VM (the layout preview does not move
# with the language, only its text does).
SET_AT = (290, 20)
SET = {
    "this": (281, 380), "client": (417, 380),     # the boxes before any change
    "left": (140, 380),                           # where the client goes first: left of this computer
    "top": (417, 314),                            # then above it
    "name": (224, 507), "add": (325, 507),        # the field to add a screen, and its button
    "align": (253, 629), "align_top": (160, 686),  # the alignment list and its second item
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
    """Opens the settings window and moves the Ubuntu screen around the
    Windows one: left, above, a second screen added and set beside it, back to
    the right, and finally set off downwards (the layout the rest of the film
    runs with)."""
    ox, oy = SET_AT
    at = lambda xy: (ox + xy[0], oy + xy[1])
    p.mark("set_start")
    p.ev.append((round(p.t), 4, ox, oy))
    p.rest(0.7)
    drag(p, *at(SET["client"]), *at(SET["left"]))                 # Ubuntu left of Windows
    p.rest(0.5)
    drag(p, *at((281, 380)), *at(SET["top"]))                     # and above it
    p.rest(0.5)
    p.mark("set_mid")
    p.move(*at(SET["name"]), overshoot=False)                     # a second screen
    p.click()
    p.type("tablet", pace=60)
    p.move(*at(SET["add"]), overshoot=False)
    p.click()
    p.rest(0.5)
    drag(p, *at((394, 409)), *at((400, 350)))                     # next to Ubuntu
    p.rest(0.5)
    drag(p, *at((304, 352)), *at((396, 409)))                     # Ubuntu back to the right
    p.rest(0.5)
    p.move(*at(SET["align"]), overshoot=False)                    # aligned at the top...
    p.click()
    p.rest(0.4)
    p.move(*at(SET["align_top"]), overshoot=False)
    p.click()
    p.rest(0.4)
    drag(p, *at((349, 380)), *at((349, 397)), ms=450)              # ...and set 160 px down
    p.rest(0.9)
    p.ev.append((round(p.t), 5, 0, 0))
    p.t += 30
    p.mark("set_end")


def offset_scene(p):
    """The Ubuntu screen sits OFF pixels lower: the cursor stops at the part of
    the Windows edge with no neighbour, and crosses where the screens overlap,
    arriving at the matching height."""
    p.rest(0.3)
    p.mark("off_start")
    p.move(1000, 400)
    p.move(1100, 90)
    p.move(W + 60, 90)                            # above the Ubuntu screen: stops at the edge
    p.rest(0.6)
    p.move(1050, 300)
    p.move(W + 260, 300)                          # near the top of the shared edge
    p.rest(0.45)
    p.move(W + 110, 300)
    p.move(950, 330)                              # back
    p.rest(0.2)
    p.move(1050, 690)
    p.move(W + 260, 690)                          # near the bottom of it
    p.rest(0.45)
    p.move(W + 110, 690)
    p.move(940, 600)
    p.rest(0.3)
    p.mark("off_end")


def build(notepad_text, ubuntu_text):
    rng.seed(11)
    p = Plan((260, 640))
    p.rest(0.7)
    p.mark("start")
    if SET:
        settings_scene(p)
        offset_scene(p)
    p.move(900, 250)                              # a wander across the desktop
    p.rest(0.25)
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
    # the image: Paint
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
    p.move(*WRITER_TITLE)                         # across, onto Writer
    p.rest(0.2)
    p.click()
    p.rest(0.4)
    p.mark("img_paste")
    p.key(VK["v"], ctrl=True)
    p.rest(1.3)
    p.mark("img_leave")
    p.move(W + 150, 520)
    p.move(1000, 560)                             # back on Windows
    # the files: File Explorer
    p.move(*EXPLORER_TITLE)
    p.rest(0.1)
    p.click()
    p.rest(0.4)
    p.move(*EXPLORER_BLANK)
    p.click()
    p.rest(0.2)
    p.key(VK["a"], ctrl=True)
    p.rest(0.25)
    p.key(VK["c"], ctrl=True)
    p.mark("files_copied")
    p.rest(1.4)                                   # the files cross the file channel first
    p.move(1150, 450)
    p.move(*FILES_BLANK)                          # across, into Files
    p.rest(0.3)
    p.click()
    p.rest(0.6)
    p.mark("files_paste")
    p.key(VK["v"], ctrl=True)
    p.rest(1.6)
    p.mark("files_leave")
    p.move(W + 200, 560)
    p.move(980, 560)                              # back on Windows
    # drag and drop: both files of the second Explorer window, dragged across
    p.move(*DRAG_SLIVER)
    p.click()
    p.rest(0.3)
    p.move(*DRAG_FILE, overshoot=False)
    p.click()
    p.rest(0.15)
    p.key(VK["a"], ctrl=True)
    p.rest(0.25)
    p.mark("drag_press")
    p.ev.append((round(p.t), 2, 1, 0))            # the button stays down all the way over
    p.t += 150
    p._stroke(FILES_BLANK, 1700, 0.0, 0.2)
    p.rest(0.5)
    p.ev.append((round(p.t), 2, 0, 0))            # let go: the drop
    p.t += 40
    p.mark("drag_drop")
    p.rest(2.0)                                   # the files arrive
    p.mark("drag_leave")
    p.move(W + 200, 560)
    p.move(900, 560)                              # back on Windows
    p.rest(0.6)
    p.mark("end")
    return p


if __name__ == "__main__":
    p = build("Typed on Windows", "Hello Floe")
    print(len(p.ev), "events", {k: round(v) for k, v in p.marks.items()}, file=sys.stderr)
