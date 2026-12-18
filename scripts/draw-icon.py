# Draws the Floe icon: python3 scripts/draw-icon.py assets
#
# A cursor (the synergy-middle pointer outline) hopping from one ice floe to
# another along a few dots, on a purple-to-blue tile over a water band. Few,
# bold shapes so it still reads at 16 px. Drawn four times larger, then
# scaled down, for smooth edges. Needs Pillow.

import sys

from PIL import Image, ImageDraw

OUT = 1024
K = 4  # supersampling factor
S = OUT * K

# The synergy-middle pointer, in its 256-unit box (contrib/synergy-middle.svg).
POINTER = [(56, 12), (56, 216), (108, 163), (129, 208), (154, 196), (134, 152), (196, 152)]

INK = (18, 20, 46, 255)
ICE = (255, 255, 255, 255)
ICE_SIDE = (140, 210, 250, 255)
GOLD = (255, 205, 70, 255)


def s(v):
    return round(v * K)


def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(len(a)))


def draw():
    im = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    tile = Image.new("RGBA", (S, S))
    td = ImageDraw.Draw(tile)
    top, bottom = (92, 62, 230, 255), (40, 120, 235, 255)
    for y in range(S):
        td.line((0, y, S, y), fill=lerp(top, bottom, y / (S - 1)))
    # water band
    td.rectangle((0, s(700), S, S), fill=(22, 52, 140, 255))
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).rounded_rectangle((s(32), s(32), s(992), s(992)), radius=s(220), fill=255)
    im.paste(tile, (0, 0), mask)
    d = ImageDraw.Draw(im)

    def floe(x0, x1, top):
        d.rounded_rectangle((s(x0 + 14), s(top + 30), s(x1 - 14), s(top + 92)), radius=s(22), fill=ICE_SIDE)
        d.rounded_rectangle((s(x0), s(top), s(x1), s(top + 56)), radius=s(28), fill=ICE)

    floe(96, 420, 660)
    floe(600, 928, 690)

    # Four bold dots arcing from the left floe toward the cursor.
    for (x, y, r) in [(250, 560, 26), (290, 420, 32), (380, 305, 37), (500, 240, 42)]:
        d.ellipse((s(x - r), s(y - r), s(x + r), s(y + r)), fill=GOLD)

    # The cursor, large, with a thick dark outline.
    scale, ox, oy = 2.0, 520, 150
    pts = [(s(ox + x * scale), s(oy + y * scale)) for x, y in POINTER]
    width = s(44)
    d.line(pts + [pts[0]], fill=INK, width=width, joint="curve")
    for (x, y) in pts:
        r = width // 2
        d.ellipse((x - r, y - r, x + r, y + r), fill=INK)
    d.polygon(pts, fill=(255, 255, 255, 255))
    return im.resize((OUT, OUT), Image.LANCZOS)


def main(folder):
    big = draw()
    big.save(f"{folder}/floe-1024.png")
    for size in (16, 24, 32, 48, 64, 128, 256):
        big.resize((size, size), Image.LANCZOS).save(f"{folder}/floe-{size}.png")


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else ".")
